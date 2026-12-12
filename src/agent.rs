//! Member agent: enforces the owner's rules in front of a local Ollama / llama.cpp backend.

use crate::backend::Backend;
use crate::discover;
use crate::idle::{idle_seconds, in_schedule};
use crate::util::*;
use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use bytes::Bytes;
use chrono::NaiveDateTime;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio_stream::wrappers::ReceiverStream;

pub const CHAT: &str = "/v1/chat/completions";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn agent_file() -> PathBuf {
    home().join("agent.json")
}

fn auto() -> String {
    "auto".into()
}
fn one() -> usize {
    1
}

/// `agent.json`: same keys and meaning as the Python implementation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentCfg {
    pub name: String,
    pub backend_url: String,
    #[serde(default = "auto")]
    pub backend_kind: String,
    #[serde(default)]
    pub backend_key: Option<String>,
    pub models: Vec<String>,
    #[serde(default = "one")]
    pub max_concurrent: usize,
    #[serde(default)]
    pub idle_only: u64,
    #[serde(default)]
    pub schedule: Option<String>,
    pub token: String,
    pub control_token: String,
    pub advertise: String,
    #[serde(default)]
    pub pool_urls: Vec<String>,
    #[serde(default)]
    pub pool_name: String,
    #[serde(default)]
    pub invite_secret: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub left: bool,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub registered: bool,
    #[serde(default)]
    pub timeout: Option<f64>,
}

type IdleFn = Box<dyn Fn() -> Option<f64> + Send + Sync>;
type NowFn = Box<dyn Fn() -> NaiveDateTime + Send + Sync>;
type SaveFn = Box<dyn Fn(&AgentCfg) + Send + Sync>;

/// State + rules. `idle_fn` and `now_fn` are injectable so tests need no real idle source.
pub struct Agent {
    pub cfg: Mutex<AgentCfg>,
    save: SaveFn,
    idle_fn: IdleFn,
    now_fn: NowFn,
    backend: Backend,
    client: reqwest::Client,
    in_flight: Mutex<usize>,
    pub registered: AtomicBool,
    pub register_error: Mutex<String>,
    stop: Notify,
    stopped: AtomicBool,
    pub announcement: Mutex<Option<discover::Announcement>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Agent {
    pub fn new(
        cfg: AgentCfg,
        save: SaveFn,
        idle_fn: IdleFn,
        now_fn: NowFn,
    ) -> Result<Arc<Self>, String> {
        let read = cfg.timeout.unwrap_or(600.0);
        let backend = Backend::new(
            &cfg.backend_url,
            &cfg.backend_kind,
            cfg.backend_key.clone(),
            http_client(5.0, read),
        )?;
        Ok(Arc::new(Agent {
            registered: AtomicBool::new(cfg.registered),
            cfg: Mutex::new(cfg),
            save,
            idle_fn,
            now_fn,
            backend,
            client: http_client(5.0, 5.0),
            in_flight: Mutex::new(0),
            register_error: Mutex::new(String::new()),
            stop: Notify::new(),
            stopped: AtomicBool::new(false),
            announcement: Mutex::new(None),
        }))
    }

    /// Real idle source, wall clock, persists to `agent.json`.
    pub fn standard(cfg: AgentCfg) -> Result<Arc<Self>, String> {
        let path = agent_file();
        Self::new(
            cfg,
            Box::new(move |c| {
                let _ = write_json_file(&path, c);
            }),
            Box::new(idle_seconds),
            Box::new(|| chrono::Local::now().naive_local()),
        )
    }

    pub fn cfg(&self) -> AgentCfg {
        lock(&self.cfg).clone()
    }

    fn persist(&self) {
        (self.save)(&lock(&self.cfg));
    }

    pub fn in_flight(&self) -> usize {
        *lock(&self.in_flight)
    }

    // ---- rules -------------------------------------------------------
    /// (accepting, reason). Idle-only fails closed when idle time is unknown.
    pub fn evaluate(&self) -> (bool, String) {
        let c = lock(&self.cfg);
        let no = |s: &str| (false, s.to_string());
        if c.left {
            return no("left the pool");
        }
        if c.paused {
            return no("paused by owner");
        }
        if let Some(s) = c.schedule.as_deref().filter(|s| !s.is_empty())
            && !in_schedule(s, (self.now_fn)())
        {
            return no("outside schedule");
        }
        if c.idle_only > 0 {
            match (self.idle_fn)() {
                None => return no("idle time unknown (idle-only fails closed)"),
                Some(i) if i < c.idle_only as f64 => return no("owner is using this machine"),
                _ => {}
            }
        }
        (true, "ok".into())
    }

    fn allow(&self, installed: Vec<String>) -> Vec<String> {
        let allow = lock(&self.cfg).models.clone();
        if allow.iter().any(|m| m == "*") {
            installed
        } else {
            installed
                .into_iter()
                .filter(|m| allow.contains(m))
                .collect()
        }
    }

    /// Shared models that are installed (`None` when the backend is down).
    pub async fn allowed_models(&self) -> Option<Vec<String>> {
        Some(self.allow(self.backend.models().await?))
    }

    pub async fn info(&self) -> Value {
        let (mut ok, mut reason) = self.evaluate();
        let installed = self.backend.models().await;
        let (models, loaded) = match installed {
            Some(i) => {
                let names = self.allow(i);
                let loaded = self.backend.loaded(&names).await;
                (names, loaded)
            }
            None => {
                if ok {
                    (ok, reason) = (false, "backend unreachable".into());
                }
                (vec![], vec![])
            }
        };
        let c = lock(&self.cfg);
        json!({"name": c.name, "version": VERSION, "backend": self.backend.kind(), "models": models,
               "loaded": loaded, "in_flight": self.in_flight(), "max_concurrent": c.max_concurrent,
               "accepting": ok, "reason": reason})
    }

    fn acquire(self: &Arc<Self>) -> Result<Slot, ApiError> {
        let max = lock(&self.cfg).max_concurrent;
        let mut n = lock(&self.in_flight);
        if *n >= max {
            return Err(ApiError::new(
                503,
                "busy: member at max concurrent requests",
            ));
        }
        *n += 1;
        Ok(Slot(Some(self.clone())))
    }

    // ---- registration with the pool ---------------------------------
    pub fn pool_urls(&self) -> Vec<String> {
        let c = lock(&self.cfg);
        if !c.pool_urls.is_empty() {
            return c.pool_urls.clone();
        }
        let want = c.pool_name.clone();
        drop(c);
        discover::browse("pool", 3.0)
            .into_iter()
            .filter(|s| want.is_empty() || s.name == want)
            .map(|s| format!("http://{}:{}", s.host, s.port))
            .collect()
    }

    pub async fn register_once(&self) -> bool {
        let c = self.cfg();
        let mut body = json!({"name": c.name, "url": c.advertise, "token": c.token});
        if let Some(inv) = &c.invite_secret {
            body["invite"] = json!(inv);
        }
        let urls = if c.pool_urls.is_empty() {
            tokio::task::spawn_blocking({
                let want = c.pool_name.clone();
                move || {
                    discover::browse("pool", 3.0)
                        .into_iter()
                        .filter(|s| want.is_empty() || s.name == want)
                        .map(|s| format!("http://{}:{}", s.host, s.port))
                        .collect::<Vec<_>>()
                }
            })
            .await
            .unwrap_or_default()
        } else {
            c.pool_urls.clone()
        };
        for url in urls {
            let Ok(r) = self
                .client
                .post(format!("{url}/pool/register"))
                .json(&body)
                .send()
                .await
            else {
                continue;
            };
            let status = r.status().as_u16();
            let data = r.text().await.unwrap_or_default();
            if status == 200 {
                {
                    let mut c = lock(&self.cfg);
                    c.invite_secret = None;
                    c.registered = true;
                }
                self.persist();
                self.registered.store(true, Ordering::SeqCst);
                lock(&self.register_error).clear();
                return true;
            }
            if status == 401 || status == 403 {
                let short: String = data.chars().take(120).collect();
                *lock(&self.register_error) = format!("pool rejected registration: {short}");
                return false;
            }
        }
        false
    }

    pub async fn register_loop(self: Arc<Self>) {
        while !self.stopped.load(Ordering::SeqCst) && !lock(&self.cfg).left {
            if self.register_once().await || !lock(&self.register_error).is_empty() {
                return;
            }
            let _ = tokio::time::timeout(Duration::from_secs(3), self.stop.notified()).await;
        }
    }

    /// Stop serving at once (persisted) and tell the pool, best effort.
    pub async fn leave(&self) {
        lock(&self.cfg).left = true;
        self.persist();
        notify_pool_leave(&self.cfg()).await;
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.stop.notify_waiters();
        lock(&self.announcement).take();
    }
}

/// One in-flight request; the slot is freed on drop (or earlier, when the body ends).
struct Slot(Option<Arc<Agent>>);
impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(a) = self.0.take() {
            let mut n = lock(&a.in_flight);
            *n = n.saturating_sub(1);
        }
    }
}

pub async fn notify_pool_leave(cfg: &AgentCfg) -> bool {
    let client = http_client(3.0, 3.0);
    for url in &cfg.pool_urls {
        let r = client
            .post(format!("{url}/pool/leave"))
            .bearer_auth(&cfg.token)
            .json(&json!({"name": cfg.name}))
            .send()
            .await;
        if matches!(r, Ok(r) if r.status() == 200) {
            return true;
        }
    }
    false
}

// ---- HTTP ---------------------------------------------------------------
type S = State<Arc<Agent>>;

pub fn router(agent: Arc<Agent>) -> Router {
    Router::new()
        .route("/barnraise/info", get(info))
        .route("/barnraise/control/status", get(control_status))
        .route("/barnraise/control/{act}", post(control))
        .route(CHAT, post(chat))
        .fallback(|| async { ApiError::new(404, "not found") })
        .with_state(agent)
}

fn authed(a: &Agent, h: &HeaderMap) -> bool {
    same(&bearer(h), &lock(&a.cfg).token)
}

fn control_guard(a: &Agent, addr: &SocketAddr, h: &HeaderMap) -> Result<(), ApiError> {
    if !is_loopback(addr) {
        return Err(ApiError::new(403, "control endpoints are loopback only"));
    }
    if !same(&bearer(h), &lock(&a.cfg).control_token) {
        return Err(ApiError::new(401, "bad control token"));
    }
    Ok(())
}

async fn info(State(a): S, h: HeaderMap) -> ApiResult {
    if !authed(&a, &h) {
        return Err(ApiError::new(401, "agent token required"));
    }
    Ok(json_response(200, &a.info().await))
}

async fn control_status(
    State(a): S,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    h: HeaderMap,
) -> ApiResult {
    control_guard(&a, &addr, &h)?;
    let mut v = a.info().await;
    v["registered"] = json!(a.registered.load(Ordering::SeqCst));
    v["register_error"] = json!(lock(&a.register_error).clone());
    Ok(json_response(200, &v))
}

async fn control(
    State(a): S,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(act): Path<String>,
    req: Request,
) -> ApiResult {
    let (parts, body) = req.into_parts();
    control_guard(&a, &addr, &parts.headers)?;
    read_json(&parts.headers, body, 4096).await?;
    match act.as_str() {
        "leave" => a.leave().await,
        "pause" | "resume" => {
            lock(&a.cfg).paused = act == "pause";
            a.persist();
        }
        _ => return Err(ApiError::new(404, "unknown action")),
    }
    let mut v = a.info().await;
    v["ok"] = json!(true);
    Ok(json_response(200, &v))
}

async fn chat(State(a): S, req: Request) -> ApiResult {
    let (parts, body) = req.into_parts();
    if !authed(&a, &parts.headers) {
        return Err(ApiError::new(401, "agent token required"));
    }
    let raw = read_body(&parts.headers, body, MAX_BODY).await?;
    let model = serde_json::from_slice::<Value>(&raw)
        .ok()
        .and_then(|v| v.get("model").and_then(|m| m.as_str().map(String::from)))
        .ok_or_else(|| ApiError::new(400, "JSON body with a model is required"))?;
    let (ok, reason) = a.evaluate();
    if !ok {
        return Err(ApiError::new(503, format!("not accepting: {reason}")));
    }
    let models = a.allowed_models().await.unwrap_or_default();
    if !models.contains(&model) {
        return Err(ApiError::new(
            404,
            format!("model {model:?} is not shared by this member"),
        ));
    }
    let slot = a.acquire()?;
    proxy(&a, raw, slot).await
}

async fn proxy(a: &Arc<Agent>, body: Bytes, slot: Slot) -> ApiResult {
    let r = a
        .backend
        .request(reqwest::Method::POST, CHAT)
        .body(body)
        .send()
        .await
        .map_err(|e| ApiError::new(502, format!("backend error: {e}")))?;
    let mut resp = Response::builder()
        .status(StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY));
    resp = resp.header(
        "content-type",
        r.headers()
            .get("content-type")
            .map_or(&b"application/json"[..], |v| v.as_bytes()),
    );
    if let Some(cl) = r.headers().get("content-length") {
        resp = resp.header("content-length", cl.as_bytes());
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(16);
    tokio::spawn(async move {
        let mut up = r.bytes_stream();
        while let Some(chunk) = up.next().await {
            match chunk {
                Ok(c) => {
                    if tx.send(Ok(c)).await.is_err() {
                        return; // client gone: slot freed by drop
                    }
                }
                Err(e) => {
                    // backend died mid-body: abort the connection so the pool sees truncation
                    let _ = tx.send(Err(std::io::Error::other(e))).await;
                    return;
                }
            }
        }
        drop(slot); // free the slot before the last bytes reach the pool
    });
    resp.body(Body::from_stream(ReceiverStream::new(rx)))
        .map_err(|e| ApiError::new(500, e.to_string()))
}

/// Run an agent until Ctrl-C.
pub async fn run_agent(host: &str, port: u16, mdns: bool) -> Result<(), String> {
    let cfg: AgentCfg = read_json_file(&agent_file())
        .ok_or("no agent config: run `barnraise join <invite>` first")?;
    if cfg.left {
        return Err(
            "this machine has left the pool; run `barnraise join` with a new invite".into(),
        );
    }
    let agent = Agent::standard(cfg.clone())?;
    let listener = tokio::net::TcpListener::bind((host, port))
        .await
        .map_err(|e| format!("cannot bind {host}:{port}: {e}"))?;
    tokio::spawn(agent.clone().register_loop());
    if mdns {
        let (name, host) = (cfg.name.clone(), host.to_string());
        let ann = tokio::task::spawn_blocking(move || {
            discover::announce("agent", &name, &host, port, &[("v", VERSION)])
        })
        .await
        .ok()
        .flatten();
        *lock(&agent.announcement) = ann;
    }
    let shares = if cfg.models.iter().any(|m| m == "*") {
        "all installed models".to_string()
    } else {
        cfg.models.join(", ")
    };
    println!(
        "agent {:?} on http://{host}:{port}  backend {}",
        cfg.name, cfg.backend_url
    );
    println!(
        "sharing: {shares}; max concurrent {}; idle-only {}; schedule {}",
        cfg.max_concurrent,
        if cfg.idle_only > 0 {
            cfg.idle_only.to_string()
        } else {
            "off".into()
        },
        cfg.schedule
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("off")
    );
    println!("Reminder: the pool can read every prompt this machine serves.");
    let app = router(agent.clone()).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .map_err(|e| e.to_string())?;
    agent.stop();
    Ok(())
}
