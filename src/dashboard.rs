//! Status dashboard on 127.0.0.1: Host and Origin checks, JSON-only POST, body cap, strict CSP,
//! and the page renders everything with textContent (no innerHTML).

use crate::discover::{self, Seen};
use crate::pool::Pool;
use crate::util::*;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const MAX_BODY: usize = 4096;
pub const CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
connect-src 'self'; font-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
pub const PAGE: &str = include_str!("dashboard.html");

pub struct Dash {
    pool: Arc<Pool>,
    port: u16,
    lan: Mutex<(Option<Instant>, Vec<Seen>)>,
    mdns: bool,
}

type S = State<Arc<Dash>>;

pub fn router(pool: Arc<Pool>, port: u16, mdns: bool) -> Router {
    let d = Arc::new(Dash {
        pool,
        port,
        lan: Mutex::new((None, vec![])),
        mdns,
    });
    Router::new()
        .route("/", get(page))
        .route("/api/state", get(state))
        .route("/api/lan", get(lan))
        .route("/api/members/remove", post(act))
        .route("/api/keys/revoke", post(act))
        .route("/api/shard/{act}", post(shard_admin))
        .fallback(|State(d): S, h: HeaderMap| async move {
            match d.guarded(&h) {
                Err(r) => r,
                Ok(()) => not_found(),
            }
        })
        .with_state(d)
}

fn not_found() -> Response {
    reply(
        404,
        &json!({"error": "not found"}).to_string(),
        "application/json",
    )
}

fn reply(status: u16, body: &str, ctype: &str) -> Response {
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::OK))
        .header("content-type", ctype)
        .header("content-security-policy", CSP)
        .header("x-content-type-options", "nosniff")
        .header("cache-control", "no-store")
        .body(Body::from(body.to_string()))
        .unwrap_or_default()
}

fn js(status: u16, v: &Value) -> Response {
    reply(status, &v.to_string(), "application/json")
}

impl Dash {
    fn allowed(&self, host: &str) -> bool {
        host == format!("127.0.0.1:{}", self.port) || host == format!("localhost:{}", self.port)
    }

    /// Reject a foreign Host or Origin (DNS rebinding and cross-site requests).
    fn guarded(&self, h: &HeaderMap) -> Result<(), Response> {
        if !self.allowed(header(h, "host")) {
            return Err(js(403, &json!({"error": "bad Host header"})));
        }
        if let Some(o) = h.get("origin") {
            let o = o.to_str().unwrap_or("");
            if !self.allowed(o.strip_prefix("http://").unwrap_or(o)) {
                return Err(js(403, &json!({"error": "bad Origin header"})));
            }
        }
        Ok(())
    }
}

async fn page(State(d): S, h: HeaderMap) -> Response {
    match d.guarded(&h) {
        Err(r) => r,
        Ok(()) => reply(200, PAGE, "text/html; charset=utf-8"),
    }
}

async fn state(State(d): S, h: HeaderMap) -> Response {
    match d.guarded(&h) {
        Err(r) => r,
        Ok(()) => js(200, &d.pool.snapshot()),
    }
}

async fn lan(State(d): S, h: HeaderMap) -> Response {
    if let Err(r) = d.guarded(&h) {
        return r;
    }
    let (stale, cached) = {
        let g = d.lan.lock().unwrap_or_else(|e| e.into_inner());
        (g.0.is_none_or(|t| t.elapsed().as_secs() > 30), g.1.clone())
    };
    if stale && d.mdns {
        // browse costs ~2 s; keep it off the request path
        d.lan.lock().unwrap_or_else(|e| e.into_inner()).0 = Some(Instant::now());
        let d2 = d.clone();
        std::thread::spawn(move || {
            let joined: Vec<String> = d2.pool.db.members().into_iter().map(|m| m.url).collect();
            let seen: Vec<Seen> = discover::browse("agent", 2.0)
                .into_iter()
                .filter(|s| !joined.contains(&format!("https://{}:{}", s.host, s.port)))
                .collect();
            *d2.lan.lock().unwrap_or_else(|e| e.into_inner()) = (Some(Instant::now()), seen);
        });
    }
    js(200, &json!(cached))
}

async fn act(State(d): S, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let h = &parts.headers;
    if let Err(r) = d.guarded(h) {
        return r;
    }
    if h.get("origin").is_none() {
        return js(403, &json!({"error": "Origin header required"}));
    }
    let ctype = header(h, "content-type")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if ctype != "application/json" {
        return js(
            415,
            &json!({"error": "Content-Type must be application/json"}),
        );
    }
    let raw = match read_body(h, body, MAX_BODY).await {
        Ok(b) => b,
        Err(e) if e.status == StatusCode::PAYLOAD_TOO_LARGE => {
            return js(413, &json!({"error": "body too large"}));
        }
        Err(_) => return js(400, &json!({"error": "bad request"})),
    };
    let name = serde_json::from_slice::<Value>(if raw.is_empty() { b"{}" } else { &raw })
        .ok()
        .and_then(|v| {
            v.get("name")
                .map(|n| n.as_str().map_or_else(|| n.to_string(), String::from))
        });
    let Some(name) = name else {
        return js(400, &json!({"error": "bad request"}));
    };
    let name: String = name.chars().take(80).collect();
    match parts.uri.path() {
        "/api/members/remove" => js(200, &json!({"ok": d.pool.db.remove_member(&name)})),
        "/api/keys/revoke" => js(200, &json!({"ok": d.pool.db.revoke_key(&name)})),
        _ => not_found(),
    }
}

/// Operator shard control (`barnraise shard ...`). Needs the pool's admin token on top of the
/// loopback-only Host check; browsers never get the token, so a web page cannot start a shard.
async fn shard_admin(
    State(d): S,
    axum::extract::Path(act): axum::extract::Path<String>,
    req: Request,
) -> Response {
    let (parts, body) = req.into_parts();
    let h = &parts.headers;
    if let Err(r) = d.guarded(h) {
        return r;
    }
    let token = d
        .pool
        .admin_token
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if token.is_empty() || !same(&token, &bearer(h)) {
        return js(401, &json!({"error": "unauthorized"}));
    }
    let raw = match read_body(h, body, 16384).await {
        Ok(b) => b,
        Err(_) => return js(400, &json!({"error": "bad request"})),
    };
    match act.as_str() {
        "status" => js(200, &d.pool.shard_status()),
        "stop" => js(200, &d.pool.shard_stop().await),
        "start" => match serde_json::from_slice::<crate::shard::ShardReq>(&raw) {
            Ok(r) => match d.pool.shard_start(r).await {
                Ok(v) => js(200, &v),
                Err(e) => js(409, &json!({"error": e})),
            },
            Err(_) => js(400, &json!({"error": "bad request"})),
        },
        _ => not_found(),
    }
}
