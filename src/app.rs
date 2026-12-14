//! `barnraise app`: one local web page that starts a pool, creates invites and keys, joins a
//! pool and runs the agent, all inside this process. It never exposes the pool API or an agent
//! port to the page: every action calls the same Rust functions the CLI uses.
//!
//! Page security: loopback bind, Host and Origin checks, a per-process CSRF token on every
//! state-changing request, JSON-only POST with a small body cap, a strict CSP (scripts and
//! styles only from this origin, no inline code) and no `innerHTML` in the page. Secrets (API
//! keys, invites) are returned once in the response to the request that made them and are
//! never stored by the app or logged.

use crate::agent::{AgentRun, start_agent};
use crate::backend::Backend;
use crate::cli::{self, DEFAULT_PORT, JoinArgs};
use crate::db::NewKey;
use crate::guard::Limits;
use crate::pool::{self, Pool};
use crate::tls::{self, Identity};
use crate::util::*;
use crate::{idle, joincode, serve};
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

pub const DEFAULT_APP_PORT: u16 = 8745;
const MAX_BODY: usize = 16 * 1024;
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
font-src data:; img-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
const HTML: &str = include_str!("app.html");
const CSS: &str = include_str!("app.css");
const JS: &str = include_str!("app.js");

struct PoolRun {
    pool: Arc<Pool>,
    server: serve::Server,
    port: u16,
    mode: String,
    /// The address invites carry.
    base_url: String,
    /// Where this process reaches its own pool.
    local_host: String,
    /// The owner's own key ("app"), held in memory only: the database keeps a hash.
    app_key: String,
}

impl PoolRun {
    /// The pool as the owner's screens show it: the snapshot, its address and mode, the Pod.
    fn owner_view(&self) -> Value {
        let mut s = self.pool.snapshot();
        s["url"] = json!(self.base_url);
        s["mode"] = json!(self.mode);
        s["pod"] = self.pool.pod_view().to_json(&self.base_url, true);
        s
    }
}

#[derive(Default)]
struct Rt {
    pool: Option<PoolRun>,
    agent: Option<AgentRun>,
    pool_error: String,
    agent_error: String,
    /// A member's key for Ask, pasted once, kept in memory only.
    member_key: Option<String>,
    /// The long invite fetched with a short code, kept here so its secret never reaches the page.
    pending: Option<String>,
}

#[derive(Default)]
struct Lan {
    at: Option<std::time::Instant>,
    pools: Vec<crate::discover::Seen>,
    agents: Vec<crate::discover::Seen>,
}

pub struct App {
    port: u16,
    csrf: String,
    rt: Mutex<Rt>,
    lan: std::sync::Mutex<Lan>,
    /// (start of today, tokens) this app received through Ask as a member.
    ask_tally: std::sync::Mutex<(f64, i64)>,
}

type S = State<Arc<App>>;

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(page))
        .route("/app.css", get(css))
        .route("/app.js", get(js_file))
        .route("/api/state", get(state))
        .route("/api/backends", get(backends))
        .route("/api/poolview", get(poolview))
        .route("/api/models", get(ask_models))
        .route("/api/ask", post(ask))
        .route("/favicon.ico", get(|| async { StatusCode::NO_CONTENT }))
        .route("/api/do/{act}", post(act))
        .fallback(|State(a): S, h: HeaderMap| async move {
            match a.guard(&h) {
                Err(r) => r,
                Ok(()) => reply(404, "{\"error\":\"not found\"}", "application/json"),
            }
        })
        .with_state(app)
}

fn reply(status: u16, body: &str, ctype: &str) -> Response {
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::OK))
        .header("content-type", ctype)
        .header("content-security-policy", CSP)
        .header("x-content-type-options", "nosniff")
        .header("referrer-policy", "no-referrer")
        .header("cache-control", "no-store")
        .body(Body::from(body.to_string()))
        .unwrap_or_default()
}

fn js(status: u16, v: &Value) -> Response {
    reply(status, &v.to_string(), "application/json")
}

fn fail(status: u16, msg: &str) -> Response {
    js(status, &json!({"error": msg}))
}

impl App {
    fn allowed(&self, host: &str) -> bool {
        host == format!("127.0.0.1:{}", self.port) || host == format!("localhost:{}", self.port)
    }

    /// Reject a foreign Host (DNS rebinding) or Origin (cross-site request).
    fn guard(&self, h: &HeaderMap) -> Result<(), Response> {
        if !self.allowed(header(h, "host")) {
            return Err(fail(403, "bad Host header"));
        }
        if let Some(o) = h.get("origin") {
            let o = o.to_str().unwrap_or("");
            if !self.allowed(o.strip_prefix("http://").unwrap_or("")) {
                return Err(fail(403, "bad Origin header"));
            }
        }
        Ok(())
    }
}

async fn page(State(a): S, h: HeaderMap) -> Response {
    match a.guard(&h) {
        Err(r) => r,
        Ok(()) => reply(
            200,
            &HTML.replace("{{CSRF}}", &a.csrf),
            "text/html; charset=utf-8",
        ),
    }
}

async fn css(State(a): S, h: HeaderMap) -> Response {
    a.guard(&h)
        .map_or_else(|r| r, |()| reply(200, CSS, "text/css; charset=utf-8"))
}

async fn js_file(State(a): S, h: HeaderMap) -> Response {
    a.guard(&h)
        .map_or_else(|r| r, |()| reply(200, JS, "text/javascript; charset=utf-8"))
}

async fn state(State(a): S, h: HeaderMap) -> Response {
    if let Err(r) = a.guard(&h) {
        return r;
    }
    refresh_lan(&a);
    let rt = a.rt.lock().await;
    let tally = *a.ask_tally.lock().unwrap_or_else(|e| e.into_inner());
    let mut v = view(&rt, tally).await;
    let lan = a.lan.lock().unwrap_or_else(|e| e.into_inner());
    // not already joined here, and not this machine's own pool
    let joined: Vec<String> = rt
        .pool
        .as_ref()
        .map(|p| p.pool.db.members().into_iter().map(|m| m.url).collect())
        .unwrap_or_default();
    let own_port = rt.pool.as_ref().map(|p| p.port);
    v["lan"] = json!({
        "agents": lan.agents.iter().filter(|s| !joined.contains(&format!("https://{}:{}", s.host, s.port))).collect::<Vec<_>>(),
        "pools": lan.pools.iter().filter(|s| Some(s.port) != own_port || rt.pool.is_none()).collect::<Vec<_>>()});
    js(200, &v)
}

/// What the Pool tab shows, by role: the owner's full view, a member's read-only view fetched
/// from the pool, or nothing.
async fn poolview(State(a): S, h: HeaderMap) -> Response {
    if let Err(r) = a.guard(&h) {
        return r;
    }
    let rt = a.rt.lock().await;
    if let Some(p) = &rt.pool {
        return js(200, &json!({"role": "owner", "pool": p.owner_view()}));
    }
    let Some(r) = &rt.agent else {
        return js(200, &json!({"role": "none"}));
    };
    let agent = r.agent.clone();
    drop(rt);
    let cfg = agent.cfg();
    match agent.pool_overview().await {
        Ok(o) => js(
            200,
            &json!({"role": "member", "you": cfg.name, "overview": o}),
        ),
        Err(e) => js(
            200,
            &json!({"role": "member", "pool_name": cfg.pool_name, "you": cfg.name, "error": e}),
        ),
    }
}

/// Models installed on a local Ollama or llama.cpp. Only loopback addresses are probed.
async fn backends(State(a): S, h: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Err(r) = a.guard(&h) {
        return r;
    }
    let urls: Vec<String> = match q.get("url") {
        Some(u) => vec![u.clone()],
        None => vec![
            "http://127.0.0.1:11434".into(),
            "http://127.0.0.1:8080".into(),
        ],
    };
    let mut out = vec![];
    for u in urls {
        if let Err(e) = loopback_http(&u) {
            return fail(400, &e);
        }
        let Ok(b) = Backend::new(&u, "auto", None, http_client(1.0, 3.0)) else {
            continue;
        };
        if let Some(models) = b.models().await {
            out.push(json!({"url": u, "kind": b.kind(), "models": models}));
        }
    }
    js(200, &json!(out))
}

fn loopback_http(u: &str) -> Result<(), String> {
    let (host, _) = split_url(u).map_err(|_| "bad backend address".to_string())?;
    if !u.starts_with("http://") || !matches!(host.as_str(), "127.0.0.1" | "localhost") {
        return Err("the backend must be http://127.0.0.1 or http://localhost".into());
    }
    Ok(())
}

/// The checks every state-changing request passes: Host, Origin (required), JSON content type,
/// CSRF token, body cap, a JSON object body.
async fn gated_json(a: &App, h: &HeaderMap, body: Body, cap: usize) -> Result<Value, Response> {
    a.guard(h)?;
    if h.get("origin").is_none() {
        return Err(fail(403, "Origin header required"));
    }
    let ctype = header(h, "content-type")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if ctype != "application/json" {
        return Err(fail(415, "Content-Type must be application/json"));
    }
    if !same(&a.csrf, header(h, "x-csrf-token")) {
        return Err(fail(403, "bad or missing CSRF token"));
    }
    let raw = match read_body(h, body, cap).await {
        Ok(b) => b,
        Err(e) if e.status == StatusCode::PAYLOAD_TOO_LARGE => {
            return Err(fail(413, "body too large"));
        }
        Err(_) => return Err(fail(400, "bad request")),
    };
    match serde_json::from_slice::<Value>(if raw.is_empty() { b"{}" } else { &raw }) {
        Ok(v) if v.is_object() => Ok(v),
        _ => Err(fail(400, "bad request")),
    }
}

async fn act(State(a): S, Path(name): Path<String>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let v = match gated_json(&a, &parts.headers, body, MAX_BODY).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if name == "tuner-do" {
        // waits on Ollama: take the agent and let go of the lock first
        let agent = a.rt.lock().await.agent.as_ref().map(|r| r.agent.clone());
        return match tuner_do(agent, &v).await {
            Ok(r) => js(200, &r),
            Err(e) => fail(400, &e),
        };
    }
    let mut rt = a.rt.lock().await;
    match dispatch(&mut rt, &name, &v).await {
        Ok(r) => js(200, &r),
        Err(e) => fail(400, &e),
    }
}

async fn tuner_do(agent: Option<Arc<crate::agent::Agent>>, v: &Value) -> Result<Value, String> {
    let a = agent.ok_or("this machine has not joined a pool")?;
    let env = a.tuner_env().await;
    a.tuner_do(text(v, "id"), &env).await?;
    Ok(json!({"ok": true}))
}

/// Look for pools and agents on the LAN (mDNS) in the background, at most every 30 s.
fn refresh_lan(a: &Arc<App>) {
    {
        let mut g = a.lan.lock().unwrap_or_else(|e| e.into_inner());
        if g.at.is_some_and(|t| t.elapsed().as_secs() < 30) {
            return;
        }
        g.at = Some(std::time::Instant::now());
    }
    let a = a.clone();
    std::thread::spawn(move || {
        let pools = crate::discover::browse("pool", 2.0);
        let agents = crate::discover::browse("agent", 2.0);
        let mut g = a.lan.lock().unwrap_or_else(|e| e.into_inner());
        g.pools = pools;
        g.agents = agents;
    });
}

// ---- Ask: a chat box that uses the pool like any other client ---------------------------
struct AskTarget {
    url: String,
    fp: String,
    key: String,
    owner: Option<Arc<Pool>>,
}

/// Where Ask sends its request: the owner's own pool with the "app" key, or the pool this
/// machine joined with the key the owner gave.
fn ask_target(rt: &mut Rt) -> Result<AskTarget, (u16, String)> {
    if let Some(p) = &rt.pool {
        // the owner may have revoked the app key by accident: make a fresh one
        if p.pool.db.key_by_secret(&p.app_key).is_none()
            && let Ok(k) = p.pool.db.reset_key("app", NewKey::default())
        {
            let p = rt.pool.as_mut().ok_or((400, "no pool".to_string()))?;
            p.app_key = k;
        }
        let p = rt.pool.as_ref().ok_or((400, "no pool".to_string()))?;
        return Ok(AskTarget {
            url: format!("https://{}:{}", p.local_host, p.port),
            fp: p.pool.identity.fp.clone(),
            key: p.app_key.clone(),
            owner: Some(p.pool.clone()),
        });
    }
    let Some(r) = &rt.agent else {
        return Err((400, "start or join a pool first".into()));
    };
    let cfg = r.agent.cfg();
    let url = cfg
        .pool_urls
        .iter()
        .find(|u| u.starts_with("https://"))
        .cloned()
        .ok_or((400, "this machine has no pool address".to_string()))?;
    let key = rt
        .member_key
        .clone()
        .ok_or((400, "paste the key the pool owner gave you".to_string()))?;
    Ok(AskTarget {
        url,
        fp: cfg.pool_fp,
        key,
        owner: None,
    })
}

async fn ask_models(State(a): S, h: HeaderMap) -> Response {
    if let Err(r) = a.guard(&h) {
        return r;
    }
    let rt = a.rt.lock().await;
    if let Some(p) = &rt.pool {
        return js(200, &json!({"models": p.pool.models(false)}));
    }
    let Some(r) = &rt.agent else {
        return js(200, &json!({"models": []}));
    };
    let agent = r.agent.clone();
    drop(rt);
    match agent.pool_overview().await {
        Ok(o) => js(200, &json!({"models": o["models"]})),
        Err(e) => fail(502, &e),
    }
}

fn last_number(text: &str, key: &str) -> Option<i64> {
    let i = text.rfind(&format!("\"{key}\""))? + key.len() + 2;
    text[i..]
        .trim_start_matches([':', ' '])
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()
}

async fn ask(State(a): S, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let v = match gated_json(&a, &parts.headers, body, 64 * 1024).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let model = text(&v, "model");
    let msgs = v["messages"].as_array();
    let ok_msgs = msgs.is_some_and(|m| {
        (1..=100).contains(&m.len())
            && m.iter().all(|m| {
                matches!(m["role"].as_str(), Some("system" | "user" | "assistant"))
                    && m["content"].is_string()
            })
    });
    if model.is_empty() || model.len() > 200 || !ok_msgs {
        return fail(
            400,
            "need a model and up to 100 messages with a role and text",
        );
    }
    let target = {
        let mut rt = a.rt.lock().await;
        match ask_target(&mut rt) {
            Ok(t) => t,
            Err((s, e)) => return fail(s, &e),
        }
    };
    let client = match tls::pinned_reqwest(&target.fp, 3.0, 600.0) {
        Ok(c) => c,
        Err(e) => return fail(502, &e),
    };
    let t0 = std::time::Instant::now();
    let mut req = client
        .post(format!("{}/v1/chat/completions", target.url))
        .bearer_auth(&target.key);
    if v["priority"] == true {
        req = req.header("x-barnraise-priority", "1");
    }
    let up = req
        .json(&{
            let mut body = json!({"model": model, "messages": v["messages"], "stream": true,
                                      "stream_options": {"include_usage": true}});
            // Reasoning models (e.g. qwen3.5) think for thousands of tokens unless told not to.
            if v["think"] != true {
                body["reasoning_effort"] = json!("none");
            }
            body
        })
        .send()
        .await;
    let up = match up {
        Ok(r) => r,
        Err(e) => return fail(502, &format!("cannot reach the pool: {e}")),
    };
    if up.status() != 200 {
        let st = up.status().as_u16();
        let msg = up
            .json::<Value>()
            .await
            .ok()
            .and_then(|b| {
                b["error"]["message"]
                    .as_str()
                    .or_else(|| b["error"].as_str())
                    .map(String::from)
            })
            .unwrap_or_else(|| format!("the pool answered {st}"));
        return fail(st, &msg);
    }
    let member = up
        .headers()
        .get("x-barnraise-member")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let priority = up
        .headers()
        .get("x-barnraise-priority")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let why = up
        .headers()
        .get("x-barnraise-why")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .take(120)
        .collect::<String>();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(16);
    let app = a.clone();
    tokio::spawn(async move {
        use futures_util::StreamExt;
        let mut stream = up.bytes_stream();
        let mut tail = String::new();
        while let Some(chunk) = stream.next().await {
            let Ok(c) = chunk else { break };
            tail.push_str(&String::from_utf8_lossy(&c));
            if tail.len() > 4096 {
                let cut = tail.len() - 2048;
                tail = tail[tail.ceil_char_boundary(cut)..].to_string();
            }
            if tx.send(Ok(c)).await.is_err() {
                return;
            }
        }
        let prompt = last_number(&tail, "prompt_tokens");
        let completion = last_number(&tail, "completion_tokens");
        if target.owner.is_none() {
            let today = crate::db::day_start(now_ts());
            let mut g = app.ask_tally.lock().unwrap_or_else(|e| e.into_inner());
            if g.0 != today {
                *g = (today, 0);
            }
            g.1 += prompt.unwrap_or(0) + completion.unwrap_or(0);
        }
        let summary = json!({"member": member, "why": why, "prompt_tokens": prompt, "completion_tokens": completion,
                             "ms": t0.elapsed().as_millis() as i64, "priority": priority});
        let _ = tx
            .send(Ok(bytes::Bytes::from(format!(
                "event: barnraise\ndata: {summary}\n\n"
            ))))
            .await;
    });
    Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .header("content-security-policy", CSP)
        .header("x-content-type-options", "nosniff")
        .header("cache-control", "no-store")
        .body(Body::from_stream(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        ))
        .unwrap_or_default()
}

// ---- state view --------------------------------------------------------------------------
fn ask_info(rt: &Rt, tally: (f64, i64)) -> Value {
    if let Some(p) = &rt.pool {
        let today = p
            .pool
            .db
            .key_by_secret(&p.app_key)
            .map_or(0, |k| p.pool.db.usage_today(k.id).0);
        return json!({"role": "owner", "needs_key": false, "tokens_today": today, "key_name": "app"});
    }
    if rt.agent.is_some() {
        let today = if tally.0 == crate::db::day_start(now_ts()) {
            tally.1
        } else {
            0
        };
        return json!({"role": "member", "needs_key": rt.member_key.is_none(), "tokens_today": today});
    }
    json!({"role": "none"})
}

async fn view(rt: &Rt, tally: (f64, i64)) -> Value {
    let saved_pool: Option<Value> = read_json_file(&home().join("pool.json"));
    let pool = rt.pool.as_ref().map(|p| {
        let mut s = p.owner_view();
        s["port"] = json!(p.port);
        s
    });
    let agent = match &rt.agent {
        Some(r) => Some(agent_view(r).await),
        None => None,
    };
    json!({"pool": pool, "agent": agent, "pool_error": rt.pool_error, "agent_error": rt.agent_error,
           "saved_pool": saved_pool.as_ref().and_then(|c| c["name"].as_str()),
           "hostname": cli::hostname(), "ask": ask_info(rt, tally)})
}

async fn agent_view(r: &AgentRun) -> Value {
    use std::sync::atomic::Ordering::SeqCst;
    let a = &r.agent;
    let info = a.info().await;
    let cfg = a.cfg();
    let registered = a.registered.load(SeqCst);
    let tunnel_up = a.tunnel_up.load(SeqCst);
    let reason = info["reason"].as_str().unwrap_or("").to_string();
    let (status, why) = if cfg.paused {
        ("PAUSED", "paused by you".to_string())
    } else if reason.starts_with("backend unreachable") {
        ("OFFLINE", reason)
    } else if !registered || (cfg.mode == "tunnel" && !tunnel_up) {
        let e = if registered {
            a.tunnel_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        } else {
            a.register_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        };
        (
            "OFFLINE",
            if e.is_empty() {
                "connecting to the pool".into()
            } else {
                e
            },
        )
    } else if info["accepting"].as_bool() != Some(true) {
        ("IDLE-WAITING", reason)
    } else {
        ("SERVING", "ready for requests".into())
    };
    let (req, tok) = a.served_today();
    json!({"name": cfg.name, "status": status, "reason": why, "pool_name": cfg.pool_name,
           "pool_fp": cfg.pool_fp, "fingerprint": a.identity.fp, "mode": cfg.mode,
           "models": cfg.models, "max_concurrent": cfg.max_concurrent, "in_flight": a.in_flight(),
           "idle_only_s": cfg.idle_only, "schedule": cfg.schedule, "allow_shard": cfg.allow_shard,
           "shard_mem": cfg.shard_mem, "served_requests": req, "served_tokens": tok,
           "activity": a.recent_requests(),
           "profile": crate::agent::shared_profile(&cfg), "profile_shared": cfg.share_profile, "share": cfg.share, "allow_pull": cfg.allow_pull,
           "tuner": a.tuner_view(), "on_backup": a.on_backup.load(SeqCst)})
}

// ---- actions -----------------------------------------------------------------------------
fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("").trim()
}

fn num(v: &Value, k: &str, default: i64, max: i64) -> Result<i64, String> {
    match v.get(k) {
        None | Some(Value::Null) => Ok(default),
        Some(n) => n
            .as_i64()
            .filter(|n| (0..=max).contains(n))
            .ok_or_else(|| format!("{k}: a whole number from 0 to {max}")),
    }
}

fn flag(v: &Value, k: &str) -> bool {
    v[k].as_bool().unwrap_or(false)
}

fn port_of(v: &Value, k: &str, default: u16) -> Result<u16, String> {
    let p = num(v, k, i64::from(default), 65535)?;
    u16::try_from(p).map_err(|_| format!("{k}: not a port"))
}

/// What the owner is told when the points rules refuse a command.
fn refusal_text(r: crate::points::Refusal) -> String {
    use crate::points::Refusal::*;
    match r {
        UnknownKey => "no such key".into(),
        Guest => "that key holds no points: only a key linked to a member does".into(),
        Off => "points are off".into(),
        Insufficient { have, need } => format!("needs {need} points, has {have}"),
        OverMax => "that is more than the daily limit allows".into(),
        NoLimit => "this key has no daily limit, so there is nothing to raise".into(),
        Store => "the database could not be written".into(),
    }
}

fn person_named(db: &crate::db::Db, name: &str) -> Result<crate::db::PersonId, String> {
    db.people()
        .into_iter()
        .find(|p| p.name == name)
        .map(|p| p.id)
        .ok_or_else(|| format!("no member called {name}"))
}

fn agent_of(rt: &Rt) -> Result<&AgentRun, String> {
    rt.agent
        .as_ref()
        .ok_or_else(|| "this machine has not joined a pool".into())
}

fn need_pool(rt: &Rt) -> Result<&PoolRun, String> {
    rt.pool
        .as_ref()
        .ok_or_else(|| "the pool is not running".to_string())
}

async fn dispatch(rt: &mut Rt, name: &str, v: &Value) -> Result<Value, String> {
    match name {
        "pool-create" => pool_create(rt, v).await,
        "pool-stop" => {
            let mut p = rt.pool.take().ok_or("the pool is not running")?;
            p.pool.stop();
            p.server.stop().await;
            Ok(json!({"ok": true}))
        }
        "invite" => {
            let p = need_pool(rt)?;
            let uses = num(v, "uses", 1, 1000)?.max(1);
            let minutes = num(v, "minutes", 60, 60 * 24 * 30)?.max(1);
            let code = cli::make_invite(
                flag(v, "own"),
                uses,
                minutes as f64 / 60.0,
                std::slice::from_ref(&p.base_url),
                &names(v, "want"),
                Some(text(v, "person")).filter(|n| !n.is_empty()),
            )?;
            Ok(
                json!({"code": code, "link": format!("barnraise://join?invite={code}"),
                      "qr": qr(&code)?, "url": p.base_url, "uses": uses,
                      "minutes": minutes, "own": flag(v, "own")}),
            )
        }
        "key-create" => {
            let p = need_pool(rt)?;
            let n = text(v, "name");
            if !valid_name(n) {
                return Err("key name: letters, digits, . _ - (max 40)".into());
            }
            let k = NewKey {
                daily_tokens: num(v, "daily_tokens", 0, i64::MAX / 2)?,
                daily_requests: num(v, "daily_requests", 0, i64::MAX / 2)?,
                max_concurrent: num(v, "max_concurrent", 4, 1000)?.max(1),
                keep_local: flag(v, "keep_local"),
            };
            let key = p
                .pool
                .db
                .create_key(n, k)
                .map_err(|e| format!("cannot create key: {e}"))?;
            Ok(json!({"key": key, "name": n, "url": format!("{}/v1", p.base_url)}))
        }
        "pod-load" => {
            let p = need_pool(rt)?;
            p.pool
                .pod_load(text(v, "id"))
                .await
                .map_err(|e| e.message())?;
            Ok(json!({"ok": true}))
        }
        "pod-hide" => {
            need_pool(rt)?
                .pool
                .pod_hide(text(v, "id"))
                .map_err(|e| e.message())?;
            Ok(json!({"ok": true}))
        }
        "pod-stop" => {
            need_pool(rt)?
                .pool
                .pod_stop(text(v, "machine"))
                .await
                .map_err(|e| e.message())?;
            Ok(json!({"ok": true}))
        }
        "key-link" => {
            let db = &need_pool(rt)?.pool.db;
            let person = person_named(db, text(v, "person"))?;
            db.link_key(num(v, "key_id", -1, i64::MAX)?, person)
                .map_err(|e| e.to_string())?;
            Ok(json!({"ok": true}))
        }
        "key-create-for" => {
            let p = need_pool(rt)?;
            let db = &p.pool.db;
            let who = text(v, "person");
            let person = person_named(db, who)?;
            let name = format!("{who}-key");
            if db.person_has_key(person) {
                return Err(format!("{who} already has a key"));
            }
            let key = db
                .create_key(&name, NewKey::default())
                .map_err(|e| match e {
                    rusqlite::Error::SqliteFailure(f, _)
                        if f.code == rusqlite::ErrorCode::ConstraintViolation =>
                    {
                        format!("a key named {name:?} already exists")
                    }
                    e => format!("cannot create key: {e}"),
                })?;
            if let Err(e) = db
                .key_by_secret(&key)
                .ok_or("key lost".to_string())
                .and_then(|k| db.link_key(k.id, person).map_err(|e| e.to_string()))
            {
                db.revoke_key(&name);
                return Err(e);
            }
            Ok(json!({"key": key, "name": name, "url": format!("{}/v1", p.base_url)}))
        }
        "key-unlink" => {
            need_pool(rt)?
                .pool
                .db
                .unlink_key(num(v, "key_id", -1, i64::MAX)?)
                .map_err(|e| e.to_string())?;
            Ok(json!({"ok": true}))
        }
        "person-merge" => {
            let db = &need_pool(rt)?.pool.db;
            let (from, to) = (
                person_named(db, text(v, "from"))?,
                person_named(db, text(v, "to"))?,
            );
            db.merge_people(from, to).map_err(|e| e.to_string())?;
            Ok(json!({"ok": true}))
        }
        "ask-limit" => {
            let t = ask_target(rt).map_err(|(_, e)| e)?;
            if t.owner.is_some() {
                return Err("the owner's key has no daily limit".into());
            }
            let tokens = num(v, "tokens", 0, i64::from(u32::MAX))?;
            let client = tls::pinned_reqwest(&t.fp, 3.0, 30.0)?;
            let r = client
                .post(format!("{}/v1/barnraise/points/limit", t.url))
                .bearer_auth(&t.key)
                .json(&json!({ "tokens": tokens }))
                .send()
                .await
                .map_err(|e| format!("cannot reach the pool: {e}"))?;
            let ok = r.status().is_success();
            let body: Value = r.json().await.unwrap_or(Value::Null);
            if !ok {
                return Err(body["error"]["message"]
                    .as_str()
                    .or_else(|| body["error"].as_str())
                    .unwrap_or("the pool refused")
                    .to_string());
            }
            Ok(json!({"ok": true, "bought": body["bought"], "points": body["points"]}))
        }
        "points-grant" => {
            let p = need_pool(rt)?;
            let points = v["points"]
                .as_i64()
                .filter(|n| n.abs() <= 1_000_000_000)
                .ok_or("points: a whole number, positive to give or negative to take back")?;
            let note = text(v, "note").chars().take(200).collect::<String>();
            let key = num(v, "key_id", -1, i64::MAX)?;
            p.pool
                .points()
                .apply(
                    crate::points::Cmd::Grant { key, points, note },
                    crate::util::now_ts(),
                )
                .map_err(refusal_text)?;
            Ok(json!({"ok": true}))
        }
        "points-set" => {
            let on = v["enabled"].as_bool().ok_or("enabled: true or false")?;
            need_pool(rt)?
                .pool
                .points()
                .apply(crate::points::Cmd::SetEnabled(on), crate::util::now_ts())
                .map_err(refusal_text)?;
            Ok(json!({"ok": true}))
        }
        "key-revoke" => Ok(json!({"ok": need_pool(rt)?.pool.db.revoke_key(text(v, "name"))})),
        "member-remove" => Ok(json!({"ok": need_pool(rt)?.pool.db.remove_member(text(v, "name"))})),
        "join-code-create" => {
            let p = need_pool(rt)?;
            let invite = cli::make_invite(
                flag(v, "own"),
                1,
                joincode::lifetime().as_secs_f64() / 3600.0,
                std::slice::from_ref(&p.base_url),
                &names(v, "want"),
                None,
            )?;
            let code = p.pool.issue_join_code(invite);
            Ok(json!({"code": code, "url": p.base_url,
                      "link": format!("barnraise://join?code={code}&addr={}", p.base_url),
                      "qr": qr(&format!("barnraise://join?code={code}&addr={}", p.base_url))?,
                      "minutes": joincode::lifetime().as_secs().div_ceil(60),
                      "words": fp_words(&p.pool.identity.fp), "own": flag(v, "own")}))
        }
        "join-lookup" => {
            let invite = joincode::fetch(text(v, "url"), text(v, "code")).await?;
            let r = inspect(&invite)?;
            rt.pending = Some(invite);
            Ok(r)
        }
        "join-inspect" => {
            let r = inspect(invite_code(text(v, "invite")))?;
            rt.pending = None;
            Ok(r)
        }
        "ask-key" => {
            let k = text(v, "key");
            if rt.pool.is_some() || rt.agent.is_none() {
                return Err(
                    "a key is only needed on a machine that joined someone else's pool".into(),
                );
            }
            if !k.starts_with("br-") || !(8..=200).contains(&k.len()) {
                return Err("that does not look like a key (it starts with br-)".into());
            }
            rt.member_key = Some(k.to_string());
            Ok(json!({"ok": true}))
        }
        "join" => join(rt, v).await,
        "pause" | "resume" => {
            let r = rt
                .agent
                .as_ref()
                .ok_or("this machine has not joined a pool")?;
            r.agent.set_paused(name == "pause");
            Ok(json!({"ok": true}))
        }
        "sharing" => {
            let r = rt
                .agent
                .as_ref()
                .ok_or("this machine has not joined a pool")?;
            r.agent.update_cfg(|c| {
                if let Some(b) = v["share_profile"].as_bool() {
                    c.share_profile = b;
                }
                if let Some(b) = v["allow_pull"].as_bool() {
                    c.allow_pull = b;
                }
                // only the switches that were sent change
                let mut share = serde_json::to_value(c.share).unwrap_or_default();
                if let (Some(now), Some(sent)) = (share.as_object_mut(), v["share"].as_object()) {
                    for (k, b) in sent {
                        if now.contains_key(k)
                            && let Some(b) = b.as_bool()
                        {
                            now.insert(k.clone(), b.into());
                        }
                    }
                }
                c.share = serde_json::from_value(share).unwrap_or(c.share);
            });
            Ok(json!({"ok": true}))
        }
        "tuner-mode" => {
            let mode = match text(v, "mode") {
                "off" => crate::tune::Mode::Off,
                "suggest" => crate::tune::Mode::Suggest,
                "auto" => crate::tune::Mode::Auto,
                _ => return Err("mode: off, suggest or auto".into()),
            };
            agent_of(rt)?.agent.tuner_set_mode(mode);
            Ok(json!({"ok": true}))
        }
        "tuner-hide" => {
            agent_of(rt)?
                .agent
                .tuner_hide(text(v, "id"), crate::util::now_ts());
            Ok(json!({"ok": true}))
        }
        "leave" => {
            if !flag(v, "confirm") {
                return Err("leaving needs confirmation".into());
            }
            let r = rt
                .agent
                .take()
                .ok_or("this machine has not joined a pool")?;
            r.agent.leave().await;
            r.stop().await;
            rt.member_key = None;
            Ok(json!({"ok": true}))
        }
        _ => Err("unknown action".into()),
    }
}

/// Accept a bare invite code or a `barnraise://join?invite=...` link.
fn names(v: &Value, k: &str) -> Vec<String> {
    v[k].as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| m.as_str().filter(|m| m.len() < 100).map(String::from))
                .take(20)
                .collect()
        })
        .unwrap_or_default()
}

fn inspect(invite: &str) -> Result<Value, String> {
    let inv = decode_invite(invite)?;
    if !tls::valid_fp(&inv.fp) {
        return Err("this invite has no certificate fingerprint: ask for a new one".into());
    }
    Ok(
        json!({"pool_name": inv.name, "fingerprint": inv.fp, "words": fp_words(&inv.fp),
              "urls": inv.urls, "want": inv.want, "has_backup": inv.backup.is_some()}),
    )
}

fn invite_code(s: &str) -> &str {
    s.find("br1_").map_or(s, |i| {
        let rest = &s[i..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '='))
            .unwrap_or(rest.len());
        &rest[..end]
    })
}

/// The invite as QR modules: a side length and one SVG path of the dark squares.
fn qr(data: &str) -> Result<Value, String> {
    use qrcode::{Color, QrCode};
    let c = QrCode::new(data.as_bytes()).map_err(|e| format!("QR: {e}"))?;
    let w = c.width();
    let mut d = String::new();
    for (i, m) in c.to_colors().iter().enumerate() {
        if *m == Color::Dark {
            d.push_str(&format!("M{} {}h1v1h-1z", i % w, i / w));
        }
    }
    Ok(json!({"size": w, "path": d}))
}

async fn start_pool(rt: &mut Rt) -> Result<(), String> {
    let cfg: Value = read_json_file(&home().join("pool.json")).ok_or("no pool here")?;
    let db = cli::open_pool_db()?;
    let id = Identity::load_or_create(&home(), "pool", &tls::default_sans())?;
    let spec = cfg["bind"].as_str().unwrap_or("loopback").to_string();
    let port = cfg["port"].as_u64().unwrap_or(u64::from(DEFAULT_PORT)) as u16;
    let host = resolve_bind(&spec, "127.0.0.1");
    let mode = cfg["app_mode"]
        .as_str()
        .unwrap_or(if spec == "loopback" { "local" } else { "lan" })
        .to_string();
    let base_url = cfg["public_url"]
        .as_str()
        .map_or_else(|| format!("https://{host}:{port}"), String::from);
    let listener = tokio::net::TcpListener::bind((host.as_str(), port))
        .await
        .map_err(|e| format!("cannot bind {host}:{port}: {e}"))?;
    let p = Pool::new(db, id, 600.0, pool::POLL_EVERY, Limits::default());
    p.set_queue(64, Duration::from_secs(60));
    p.set_address(&base_url);
    *p.metrics_token.lock().unwrap_or_else(|e| e.into_inner()) = cli::metrics_token();
    p.start();
    if mode == "lan" {
        pool::announce_pool(&p, &host, port);
    }
    let server = pool::serve_api(&p, listener, false, serve::Opts::default())?;
    let app_key =
        p.db.reset_key("app", NewKey::default())
            .map_err(|e| format!("cannot create the app key: {e}"))?;
    let local_host = if host == "0.0.0.0" {
        "127.0.0.1".into()
    } else {
        host
    };
    rt.pool = Some(PoolRun {
        pool: p,
        server,
        port,
        mode,
        base_url,
        local_host,
        app_key,
    });
    Ok(())
}

async fn pool_create(rt: &mut Rt, v: &Value) -> Result<Value, String> {
    if rt.pool.is_some() {
        return Err("a pool is already running here".into());
    }
    let name = text(v, "name");
    let mode = text(v, "mode");
    let port = port_of(v, "port", DEFAULT_PORT)?;
    let (bind, public) = match mode {
        "local" => ("loopback", None),
        "lan" => {
            if lan_ip().is_none() {
                return Err("no LAN address found on this machine".into());
            }
            ("lan", None)
        }
        "internet" => {
            let u = text(v, "public_url");
            let (host, _) = split_url(u)?;
            if !u.starts_with("https://") || host.is_empty() {
                return Err("internet mode needs the public address as https://host:port".into());
            }
            ("0.0.0.0", Some(u.trim_end_matches('/').to_string()))
        }
        _ => return Err("mode: local, lan or internet".into()),
    };
    cli::init_pool(Some(name.to_string()).filter(|n| !n.is_empty()), true)?;
    let mut cfg: Value = read_json_file(&home().join("pool.json")).ok_or("no pool here")?;
    cfg["bind"] = json!(bind);
    cfg["port"] = json!(port);
    cfg["app_mode"] = json!(mode);
    cfg["public_url"] = json!(public);
    write_json_file(&home().join("pool.json"), &cfg).map_err(|e| e.to_string())?;
    rt.pool_error.clear();
    start_pool(rt).await?;
    let p = rt.pool.as_ref().ok_or("pool did not start")?;
    Ok(
        json!({"url": p.base_url, "fingerprint": p.pool.identity.fp, "words": fp_words(&p.pool.identity.fp), "mode": p.mode,
              "name": cfg["name"]}),
    )
}

async fn join(rt: &mut Rt, v: &Value) -> Result<Value, String> {
    if rt.agent.is_some() {
        return Err("this machine already shares with a pool: leave it first".into());
    }
    let backend = text(v, "backend");
    loopback_http(backend)?;
    let models: Vec<String> = v["models"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| m.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let all = flag(v, "all_models");
    if models.is_empty() && !all {
        return Err("choose at least one model to share".into());
    }
    let schedule = Some(text(v, "schedule").to_string()).filter(|s| !s.is_empty());
    if let Some(s) = &schedule {
        idle::parse_schedule(s)?;
    }
    let idle_only = match num(v, "idle_minutes", 0, 24 * 60)? {
        0 => None,
        m => Some(m as u64 * 60),
    };
    let lan = text(v, "connection") == "lan";
    let shard_mem = match num(v, "shard_mem", 0, 10_000_000)? {
        0 => None,
        m => Some(m as u64),
    };
    let args = JoinArgs {
        tuner: "suggest".into(),
        code: match rt.pending.take() {
            Some(p) if text(v, "invite").is_empty() => p,
            _ => invite_code(text(v, "invite")).to_string(),
        },
        name: Some(text(v, "name").to_string()).filter(|n| !n.is_empty()),
        models: Some(models.join(",")),
        all_models: all,
        backend: backend.to_string(),
        kind: "auto".into(),
        max_concurrent: num(v, "max_concurrent", 1, 256)?.max(1) as usize,
        idle_only,
        schedule,
        listen: lan,
        allow_shard: flag(v, "allow_shard"),
        shard_mem,
        rpc_bin: None,
        rpc_port: None,
        host: if lan { "lan" } else { "127.0.0.1" }.into(),
        port: port_of(v, "port", 0)?,
        advertise: None,
        force: true,
        share_profile: v["share_profile"].as_bool().unwrap_or(true),
        share: serde_json::from_value(v["share"].clone()).unwrap_or_default(),
        allow_pull: v["allow_pull"].as_bool().unwrap_or(true),
    };
    let (cfg, _) = cli::do_join(args)?;
    let host = cfg.host.clone().unwrap_or_else(|| "127.0.0.1".into());
    let run = start_agent(&host, cfg.port.unwrap_or(0), lan).await?;
    rt.agent_error.clear();
    rt.agent = Some(run);
    Ok(json!({"ok": true, "pool_name": cfg.pool_name}))
}

/// Start whatever this home already holds: the pool, and the agent unless it has left.
async fn resume(rt: &mut Rt) {
    if home().join("pool.json").exists()
        && let Err(e) = start_pool(rt).await
    {
        rt.pool_error = e;
    }
    if let Some(cfg) = read_json_file::<crate::agent::AgentCfg>(&crate::agent::agent_file())
        && !cfg.left
    {
        let host = cfg.host.clone().unwrap_or_else(|| "127.0.0.1".into());
        match start_agent(&host, cfg.port.unwrap_or(0), cfg.mode == "listen").await {
            Ok(r) => rt.agent = Some(r),
            Err(e) => rt.agent_error = e,
        }
    }
}

fn open_browser(url: &str) {
    let (cmd, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else if cfg!(target_os = "windows") {
        ("cmd", vec!["/c", "start", "", url])
    } else {
        ("xdg-open", vec![url])
    };
    let _ = std::process::Command::new(cmd)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Run the app until Ctrl-C.
pub async fn run(port: u16, open: bool) -> Result<(), String> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|e| format!("cannot bind 127.0.0.1:{port}: {e}"))?;
    let app = Arc::new(App {
        port,
        csrf: new_secret("csrf_"),
        rt: Mutex::new(Rt::default()),
        lan: Default::default(),
        ask_tally: Default::default(),
    });
    resume(&mut *app.rt.lock().await).await;
    let url = format!("http://127.0.0.1:{port}/");
    let served = app.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router(served)).await;
    });
    println!("barnraise app: {url}");
    println!("Members can read every prompt they serve. Use a pool only with people you trust.");
    if open {
        open_browser(&url);
    }
    let _ = tokio::signal::ctrl_c().await;
    server.abort();
    let mut rt = app.rt.lock().await;
    if let Some(mut p) = rt.pool.take() {
        p.pool.stop();
        p.server.stop().await;
    }
    if let Some(r) = rt.agent.take() {
        r.stop().await;
    }
    Ok(())
}
