//! Test harness: fake Ollama-like backends, real agents and a real pool on ports 8740-8749.
#![allow(dead_code, clippy::await_holding_lock)]

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::response::Response;
use barnraise::agent::{self, Agent, AgentCfg};
use barnraise::db::{Db, NewKey};
use barnraise::guard::Limits;
use barnraise::pool::{self, Pool};
use barnraise::serve::{self, NoGate, Opts};
use barnraise::tls::{self, Identity};
use barnraise::util::new_secret;
use bytes::Bytes;
use chrono::NaiveDateTime;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::ReceiverStream;

static SERIAL: Mutex<()> = Mutex::new(());
/// Agent ports of the running cluster -> (pool identity, agent fingerprint), so `raw` can
/// talk to an agent the way the pool does: mutual TLS with both certificates pinned.
static AGENTS: Mutex<Vec<(u16, Identity, String)>> = Mutex::new(Vec::new());

/// Tests share ports 8740-8749, so anything that binds one runs alone.
pub fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn chat() -> Value {
    json!({"model": "m1", "messages": [{"role": "user", "content": "hi"}]})
}

static PORT_BASE: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(8740);

/// Use the ten ports from `base` on (8740 for the older tests, 8750 for the tuner's).
pub fn use_ports(base: u16) {
    PORT_BASE.store(base, Ordering::SeqCst);
}

/// Bind one of ten ports from 8740 (or the base set with `use_ports`), waiting for a free one.
pub async fn bind_free() -> (tokio::net::TcpListener, u16) {
    let base = PORT_BASE.load(Ordering::SeqCst);
    for _ in 0..250 {
        for p in base..base + 10 {
            if let Ok(l) = std::net::TcpListener::bind(("127.0.0.1", p)) {
                l.set_nonblocking(true).unwrap();
                return (tokio::net::TcpListener::from_std(l).unwrap(), p);
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("no free port in {base}..{}", base + 9);
}

/// A server task that can be stopped for real: listener and idle connections close.
pub struct Served {
    stop: Arc<Notify>,
    task: Option<JoinHandle<()>>,
}

impl Served {
    pub fn start(listener: tokio::net::TcpListener, app: Router) -> Served {
        let stop = Arc::new(Notify::new());
        let s2 = stop.clone();
        let task = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move { s2.notified().await })
            .await;
        });
        Served {
            stop,
            task: Some(task),
        }
    }

    pub async fn stop(&mut self) {
        if let Some(t) = self.task.take() {
            self.stop.notify_one();
            let _ = tokio::time::timeout(Duration::from_secs(3), t).await;
        }
    }
}

// ---- fake backend -----------------------------------------------------------
pub struct Fb {
    pub label: String,
    pub models: Mutex<Vec<String>>,
    pub loaded: Vec<String>,
    pub delay: f64,
    pub mode: String,
    pub ollama: bool,
    pub pad: usize,
    pub serial: bool,
    pub gate: tokio::sync::Mutex<()>,
    pub requests: AtomicUsize,
    /// POST /api/show calls (not counted in `requests`).
    pub shows: AtomicUsize,
    pub size: u64,
    /// POST /api/pull calls.
    pub pulls: AtomicUsize,
    pub pull_steps: u32,
    pub pull_step_ms: u64,
    pub pull_error: bool,
    /// What `/api/ps` answers in full (name, size, size_vram, context_length, expires_at); `None` lists `loaded` by name.
    pub ps: Mutex<Option<Vec<Value>>>,
    /// Every POST the backend got: path and JSON body (tuner tests read what is on the wire).
    pub calls: Mutex<Vec<(String, Value)>>,
    /// Milliseconds every GET (`/api/tags`, `/api/ps`, ...) waits before it answers.
    pub get_delay_ms: std::sync::atomic::AtomicU64,
}

#[derive(Clone)]
pub struct BackendOpts {
    pub has: Vec<&'static str>,
    pub loaded: Vec<&'static str>,
    pub delay: f64,
    pub mode: &'static str,
    pub ollama: bool,
    /// Extra words in every answer (so it has enough tokens for speed to be measured).
    pub pad: usize,
    /// Answer one request at a time, like a single GPU: the others queue inside the backend.
    pub serial: bool,
    /// File size every listed model reports in `/api/tags`, bytes.
    pub size: u64,
    /// `/api/pull` streams this many progress lines per layer (two layers: 4000 and 6000 bytes).
    pub pull_steps: u32,
    pub pull_step_ms: u64,
    /// `/api/pull` answers with an error line instead of downloading.
    pub pull_error: bool,
    pub ps: Option<Vec<Value>>,
}

impl Default for BackendOpts {
    fn default() -> Self {
        Self {
            has: vec!["m1"],
            loaded: vec![],
            delay: 0.0,
            mode: "ok",
            ollama: true,
            pad: 0,
            serial: false,
            size: 1_000_000,
            pull_steps: 2,
            pull_step_ms: 0,
            pull_error: false,
            ps: None,
        }
    }
}

pub struct FakeBackend {
    pub fb: Arc<Fb>,
    pub port: u16,
    served: Served,
}

fn json_resp(status: u16, v: &Value) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(v.to_string()))
        .unwrap()
}

async fn fb_handler(State(fb): State<Arc<Fb>>, req: Request) -> Response {
    let path = req.uri().path().to_string();
    if req.method() == axum::http::Method::GET {
        let wait = fb.get_delay_ms.load(Ordering::SeqCst);
        if wait > 0 {
            tokio::time::sleep(Duration::from_millis(wait)).await;
        }
        let names = |v: &[String]| json!(v.iter().map(|m| json!({"name": m})).collect::<Vec<_>>());
        let tagged = |v: &[String]| {
            json!(
                v.iter()
                    .map(|m| json!({"name": m, "size": fb.size, "digest": format!("sha256:{m}")}))
                    .collect::<Vec<_>>()
            )
        };
        let models = fb.models.lock().unwrap().clone();
        return match path.as_str() {
            "/api/tags" if fb.ollama => json_resp(200, &json!({"models": tagged(&models)})),
            "/api/ps" if fb.ollama => {
                let full = fb.ps.lock().unwrap().clone();
                json_resp(
                    200,
                    &json!({"models": full.unwrap_or_else(|| names(&fb.loaded).as_array().unwrap().clone())}),
                )
            }
            "/v1/models" => json_resp(
                200,
                &json!({"data": models.iter().map(|m| json!({"id": m})).collect::<Vec<_>>()}),
            ),
            _ => json_resp(404, &json!({})),
        };
    }
    let body = axum::body::to_bytes(req.into_body(), usize::MAX)
        .await
        .unwrap();
    let r: Value = serde_json::from_slice(&body).unwrap();
    fb.calls.lock().unwrap().push((path.clone(), r.clone()));
    if path == "/api/pull" && fb.ollama {
        return fb_pull(&fb, r["model"].as_str().unwrap_or("").to_string());
    }
    if path == "/api/show" && fb.ollama {
        fb.shows.fetch_add(1, Ordering::SeqCst);
        // model "kl" states its head size; every other model leaves it to embedding / heads
        let mut info = json!({"general.architecture": "llama", "llama.block_count": 32,
            "llama.attention.head_count": 32, "llama.attention.head_count_kv": 8,
            "llama.embedding_length": 4096});
        if r["model"] == "kl" {
            info["llama.attention.key_length"] = json!(64);
        }
        return json_resp(200, &json!({"model_info": info}));
    }
    fb.fb_count();
    {
        let _one_at_a_time = if fb.serial {
            Some(fb.gate.lock().await)
        } else {
            None
        };
        tokio::time::sleep(Duration::from_secs_f64(fb.delay)).await;
    }
    if fb.mode == "500" {
        return json_resp(500, &json!({"error": "boom"}));
    }
    let mut words: Vec<String> = format!("{} says hello world", fb.label)
        .split(' ')
        .map(String::from)
        .collect();
    words.extend((0..fb.pad).map(|i| format!("w{i}")));
    if !r["stream"].as_bool().unwrap_or(false) {
        return json_resp(
            200,
            &json!({"choices": [{"message": {"role": "assistant", "content": words.join(" ")}}],
                    "usage": {"prompt_tokens": 7, "completion_tokens": words.len()}}),
        );
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(16);
    let wants_usage = r["stream_options"]["include_usage"]
        .as_bool()
        .unwrap_or(false);
    let die = fb.mode == "die_mid_stream";
    tokio::spawn(async move {
        for (i, w) in words.iter().enumerate() {
            let c = json!({"choices": [{"delta": {"content": format!("{w} ")}}]});
            let _ = tx.send(Ok(Bytes::from(format!("data: {c}\n\n")))).await;
            if die && i == 1 {
                tokio::time::sleep(Duration::from_millis(100)).await; // let the partial output reach the pool
                let _ = tx.send(Err(std::io::Error::other("died"))).await; // connection drops, no [DONE]
                return;
            }
        }
        if wants_usage {
            let u = json!({"choices": [], "usage": {"prompt_tokens": 7, "completion_tokens": words.len()}});
            let _ = tx.send(Ok(Bytes::from(format!("data: {u}\n\n")))).await;
        }
        let _ = tx.send(Ok(Bytes::from("data: [DONE]\n\n"))).await;
    });
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .unwrap()
}

/// Ollama's pull stream: NDJSON, one layer (digest) after the other, then `success`.
fn fb_pull(fb: &Arc<Fb>, model: String) -> Response {
    fb.pulls.fetch_add(1, Ordering::SeqCst);
    let fb = fb.clone();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(16);
    tokio::spawn(async move {
        let line = |v: Value| Ok(Bytes::from(format!("{v}\n")));
        if tx
            .send(line(json!({"status": "pulling manifest"})))
            .await
            .is_err()
        {
            return;
        }
        if fb.pull_error {
            let _ = tx.send(line(json!({"error": "boom"}))).await;
            return;
        }
        for (digest, total) in [("sha256:aaa", 4000u64), ("sha256:bbb", 6000)] {
            for i in 1..=fb.pull_steps {
                tokio::time::sleep(Duration::from_millis(fb.pull_step_ms)).await;
                let done = total * u64::from(i) / u64::from(fb.pull_steps);
                let l = json!({"status": format!("pulling {digest}"), "digest": digest, "total": total, "completed": done});
                if tx.send(line(l)).await.is_err() {
                    return; // the agent closed the connection: partial layers stay, nothing is listed
                }
            }
        }
        fb.models.lock().unwrap().push(model);
        let _ = tx.send(line(json!({"status": "success"}))).await;
    });
    Response::builder()
        .header("content-type", "application/x-ndjson")
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .unwrap()
}

impl Fb {
    fn fb_count(&self) {
        self.requests.fetch_add(1, Ordering::SeqCst);
    }
}

impl FakeBackend {
    pub async fn new(label: &str, o: BackendOpts) -> FakeBackend {
        let fb = Arc::new(Fb {
            label: label.into(),
            models: Mutex::new(o.has.iter().map(|s| s.to_string()).collect()),
            loaded: o.loaded.iter().map(|s| s.to_string()).collect(),
            delay: o.delay,
            mode: o.mode.into(),
            ollama: o.ollama,
            pad: o.pad,
            serial: o.serial,
            gate: tokio::sync::Mutex::new(()),
            requests: AtomicUsize::new(0),
            shows: AtomicUsize::new(0),
            size: o.size,
            pulls: AtomicUsize::new(0),
            pull_steps: o.pull_steps,
            pull_step_ms: o.pull_step_ms,
            pull_error: o.pull_error,
            ps: Mutex::new(o.ps.clone()),
            calls: Mutex::default(),
            get_delay_ms: Default::default(),
        });
        let (l, port) = bind_free().await;
        let app = Router::new().fallback(fb_handler).with_state(fb.clone());
        FakeBackend {
            fb,
            port,
            served: Served::start(l, app),
        }
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn requests(&self) -> usize {
        self.fb.requests.load(Ordering::SeqCst)
    }

    pub fn pulls(&self) -> usize {
        self.fb.pulls.load(Ordering::SeqCst)
    }

    pub fn shows(&self) -> usize {
        self.fb.shows.load(Ordering::SeqCst)
    }

    pub async fn close(&mut self) {
        self.served.stop().await;
    }
}

// ---- cluster ----------------------------------------------------------------
pub struct Member {
    pub agent: Arc<Agent>,
    pub port: u16,
    pub backend: FakeBackend,
    pub identity: Identity,
    served: serve::Server,
}

impl Member {
    pub fn token(&self) -> String {
        self.agent.cfg().token
    }

    pub fn control_token(&self) -> String {
        self.agent.cfg().control_token
    }

    pub fn bearer(&self) -> (String, String) {
        ("Authorization".into(), format!("Bearer {}", self.token()))
    }

    /// Simulate the machine dying: the agent's listener and connections close.
    pub async fn kill(&mut self) {
        self.served.stop().await;
    }
}

pub struct AddOpts {
    pub own: bool,
    pub models: Vec<&'static str>,
    pub max_concurrent: usize,
    pub idle_only: u64,
    pub schedule: Option<&'static str>,
    pub idle: Arc<Mutex<Option<f64>>>,
    pub now: Arc<Mutex<NaiveDateTime>>,
    pub backend: BackendOpts,
    pub share: barnraise::agent::Share,
    pub allow_pull: bool,
    /// Use this backend instead of the fake one (the fake still starts, unused).
    pub backend_url: Option<String>,
    /// The member this machine belongs to (the invite names them).
    pub person: Option<&'static str>,
}

impl Default for AddOpts {
    fn default() -> Self {
        Self {
            own: false,
            models: vec!["*"],
            max_concurrent: 2,
            idle_only: 0,
            schedule: None,
            idle: Arc::new(Mutex::new(Some(9999.0))),
            now: Arc::new(Mutex::new(chrono::Local::now().naive_local())),
            backend: BackendOpts::default(),
            share: Default::default(),
            allow_pull: true,
            backend_url: None,
            person: None,
        }
    }
}

/// The secrets of the four kinds of key a points test needs.
pub struct PointsKeys {
    pub guest: String,
    pub owner: String,
    pub ann: String,
    pub bob: String,
}

pub struct Cluster {
    pub db: Arc<Db>,
    pub pool: Arc<Pool>,
    pub port: u16,
    pub key: String,
    pub members: HashMap<String, Member>,
    pub dir: tempfile::TempDir,
    pub http: reqwest::Client,
    pub identity: Identity,
    served: serve::Server,
    _serial: MutexGuard<'static, ()>,
}

pub type Resp = (u16, HashMap<String, String>, Vec<u8>);

impl Cluster {
    pub async fn new() -> Cluster {
        let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        tls::init();
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(&dir.path().join("pool.db")).unwrap());
        db.set_meta("name", "testpool").unwrap();
        let identity = Identity::generate(&tls::default_sans()).unwrap();
        let limits = Limits {
            rate_per_sec: 0,
            ..Limits::default()
        };
        let pool = Pool::new(db.clone(), identity.clone(), 5.0, 60.0, limits);
        let (l, port) = bind_free().await;
        pool.set_queue(64, Duration::ZERO); // most tests want an immediate 503; queue tests turn it on
        // client -> pool is plain HTTP on loopback (`--plain-http-loopback`); every
        // pool -> member hop in these tests is mutual TLS
        let served = pool::serve_api(&pool, l, true, Opts::default()).unwrap();
        let key = db.create_key("tester", NewKey::default()).unwrap();
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap();
        Cluster {
            db,
            pool,
            port,
            key,
            members: HashMap::new(),
            dir,
            http,
            identity,
            served,
            _serial: guard,
        }
    }

    pub async fn add(&mut self, name: &str) -> &mut Member {
        self.add_with(name, AddOpts::default()).await
    }

    pub async fn add_with(&mut self, name: &str, o: AddOpts) -> &mut Member {
        self.add_inner(name, o, true).await
    }

    pub async fn add_unregistered(&mut self, name: &str) -> &mut Member {
        self.add_inner(name, AddOpts::default(), false).await
    }

    async fn add_inner(&mut self, name: &str, o: AddOpts, register: bool) -> &mut Member {
        let backend = FakeBackend::new(name, o.backend.clone()).await;
        let (l, port) = bind_free().await;
        let identity = Identity::generate(&tls::default_sans()).unwrap();
        let cfg = AgentCfg {
            name: name.into(),
            backend_url: o.backend_url.clone().unwrap_or_else(|| backend.url()),
            backend_kind: "auto".into(),
            backend_key: None,
            models: o.models.iter().map(|s| s.to_string()).collect(),
            max_concurrent: o.max_concurrent,
            idle_only: o.idle_only,
            schedule: o.schedule.map(String::from),
            token: new_secret("bra_"),
            control_token: new_secret("brc_"),
            advertise: format!("https://127.0.0.1:{port}"),
            pool_urls: vec![format!("http://127.0.0.1:{}", self.port)],
            pool_name: String::new(),
            invite_secret: register
                .then(|| self.db.create_invite(1, 1.0, o.own, o.person).unwrap()),
            host: None,
            port: None,
            left: false,
            paused: false,
            registered: false,
            timeout: None,
            pool_fp: self.identity.fp.clone(),
            mode: "listen".into(),
            allow_shard: false,
            shard_mem: None,
            rpc_bin: None,
            rpc_port: None,
            backup_urls: vec![],
            backup_fp: String::new(),
            failover_after: 15,
            share_profile: true,
            share: o.share,
            allow_pull: o.allow_pull,
            tuner_mode: Default::default(),
            tuner_hidden: Default::default(),
        };
        let (idle, now) = (o.idle.clone(), o.now.clone());
        let agent = Agent::new(
            cfg,
            identity.clone(),
            Box::new(|_| {}),
            Box::new(move || *idle.lock().unwrap()),
            Box::new(move || *now.lock().unwrap()),
        )
        .unwrap();
        let tls_cfg = agent::listener_tls(&self.identity.fp, &identity).unwrap();
        let served = serve::serve(
            l,
            Some(tls_cfg),
            agent::router(agent.clone()),
            Arc::new(NoGate),
            Opts::default(),
        );
        AGENTS
            .lock()
            .unwrap()
            .push((port, self.identity.clone(), identity.fp.clone()));
        if register {
            assert!(agent.register_once().await);
        }
        self.members.insert(
            name.into(),
            Member {
                agent,
                port,
                backend,
                identity,
                served,
            },
        );
        self.members.get_mut(name).unwrap()
    }

    /// A pool with points on and three machines: ann's (model m1), bob's (m2) and the
    /// owner's own (m3). Keys: ann's and bob's are linked to them, the owner's is the
    /// `app` key, and `guest` is linked to nobody.
    pub async fn with_points() -> (Cluster, PointsKeys) {
        use barnraise::points::PointsStore;
        let mut c = Cluster::new().await;
        c.db.set_enabled(true).unwrap();
        for (name, model, own) in [
            ("ann", "m1", false),
            ("bob", "m2", false),
            ("studio", "m3", true),
        ] {
            c.add_with(
                name,
                AddOpts {
                    own,
                    backend: BackendOpts {
                        has: vec![model],
                        ..BackendOpts::default()
                    },
                    ..AddOpts::default()
                },
            )
            .await;
        }
        let person = |db: &Db, n: &str| db.people().into_iter().find(|p| p.name == n).unwrap().id;
        let mut keys = PointsKeys {
            guest: c.key.clone(),
            owner: c.db.reset_key("app", NewKey::default()).unwrap(),
            ann: c.db.create_key("ann-key", NewKey::default()).unwrap(),
            bob: c.db.create_key("bob-key", NewKey::default()).unwrap(),
        };
        for (secret, who) in [(&mut keys.ann, "ann"), (&mut keys.bob, "bob")] {
            let id = c.db.key_by_secret(secret).unwrap().id;
            c.db.link_key(id, person(&c.db, who)).unwrap();
        }
        c.refresh().await;
        (c, keys)
    }

    /// One chat for `model` with `key`; the status.
    pub async fn ask(&self, model: &str, key: &str) -> u16 {
        let mut body = chat();
        body["model"] = json!(model);
        self.request(&body, Some(key), &[]).await.0
    }

    /// The points balance of the key whose secret is `key`.
    pub fn points_of(&self, key: &str) -> u64 {
        let id = self.db.key_by_secret(key).unwrap().id;
        self.pool
            .points()
            .view(id, barnraise::util::now_ts())
            .balance
    }

    pub async fn refresh(&self) {
        self.pool.poll_all().await;
    }

    /// POST /v1/chat/completions; returns (status, lower-cased headers, raw bytes).
    pub async fn request(&self, body: &Value, key: Option<&str>, headers: &[(&str, &str)]) -> Resp {
        let mut r = self
            .http
            .post(format!(
                "http://127.0.0.1:{}/v1/chat/completions",
                self.port
            ))
            .bearer_auth(key.unwrap_or(&self.key))
            .json(body);
        for (k, v) in headers {
            r = r.header(*k, *v);
        }
        collect(r.send().await.unwrap()).await
    }

    pub async fn chat(&self) -> Resp {
        self.request(&chat(), None, &[]).await
    }

    pub async fn get(&self, path: &str, headers: &[(&str, &str)]) -> (u16, Value) {
        let mut r = self
            .http
            .get(format!("http://127.0.0.1:{}{path}", self.port))
            .bearer_auth(&self.key);
        for (k, v) in headers {
            r = r.header(*k, *v);
        }
        let resp = r.send().await.unwrap();
        (
            resp.status().as_u16(),
            resp.json().await.unwrap_or(Value::Null),
        )
    }

    pub async fn close(&mut self) {
        self.pool.stop();
        for m in self.members.values_mut() {
            m.kill().await;
            m.backend.close().await;
        }
        self.served.stop().await;
        AGENTS.lock().unwrap().clear();
    }
}

pub async fn collect(r: reqwest::Response) -> Resp {
    let status = r.status().as_u16();
    let h = r
        .headers()
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_lowercase(),
                v.to_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    (
        status,
        h,
        r.bytes().await.map(|b| b.to_vec()).unwrap_or_default(),
    )
}

/// Plain HTTP call with arbitrary headers (no auth added). Body may be absent.
pub async fn raw(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&Value>,
    headers: &[(&str, String)],
) -> (u16, Vec<u8>) {
    tls::init();
    let agent = AGENTS
        .lock()
        .unwrap()
        .iter()
        .find(|a| a.0 == port)
        .map(|a| (a.1.clone(), a.2.clone()));
    let (c, scheme) = match agent {
        Some((pool_id, fp)) => (
            tls::pinned_reqwest_mtls(&fp, &pool_id, 5.0, 30.0).unwrap(),
            "https",
        ),
        None => (
            reqwest::Client::builder().no_proxy().build().unwrap(),
            "http",
        ),
    };
    let mut r = c
        .request(
            method.parse().unwrap(),
            format!("{scheme}://127.0.0.1:{port}{path}"),
        )
        .header("content-type", "application/json");
    for (k, v) in headers {
        r = r.header(*k, v.as_str());
    }
    if let Some(b) = body {
        r = r.body(b.to_string());
    }
    let resp = r.send().await.unwrap();
    (resp.status().as_u16(), resp.bytes().await.unwrap().to_vec())
}

pub fn auth(token: &str) -> Vec<(&'static str, String)> {
    vec![("authorization", format!("Bearer {token}"))]
}

/// Hand-written HTTP/1.1 request so tests control Host, Origin and Content-Length exactly.
pub async fn tcp(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, String)],
    body: &[u8],
) -> (u16, HashMap<String, String>, Vec<u8>) {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let mut head = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes()).await.unwrap();
    s.write_all(body).await.unwrap();
    let mut buf = vec![];
    let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut buf)).await;
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("http response");
    let text = String::from_utf8_lossy(&buf[..split]).to_string();
    let mut lines = text.lines();
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let h = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| (k.to_lowercase(), v.to_string()))
        .collect();
    (status, h, buf[split + 4..].to_vec())
}

pub fn db_bytes(dir: &std::path::Path) -> Vec<u8> {
    let mut out = vec![];
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        if e.file_name().to_string_lossy().starts_with("pool.db") {
            out.extend(std::fs::read(e.path()).unwrap());
        }
    }
    out
}

pub fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}
