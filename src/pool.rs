//! Pool: OpenAI-compatible endpoint that routes whole requests to the best member, with failover.

use crate::db::{Db, Key, Member, Usage};
use crate::discover;
use crate::util::*;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc};
use tokio_stream::wrappers::ReceiverStream;

pub const CHAT: &str = "/v1/chat/completions";
pub const POLL_EVERY: f64 = 3.0;
pub const QUARANTINE: f64 = 5.0;
pub const CONNECT_TIMEOUT: f64 = 3.0;

/// What a member's `/barnraise/info` reports.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Info {
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub loaded: Vec<String>,
    #[serde(default)]
    pub accepting: bool,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub max_concurrent: usize,
    #[serde(default)]
    pub in_flight: usize,
}

/// In-memory, per-member dynamic state. Membership itself lives in SQLite.
#[derive(Debug, Default)]
pub struct MemberState {
    pub info: Info,
    pub healthy: bool,
    pub in_flight: usize,
    /// Pool clock (seconds) until which this member is skipped.
    pub quarantine_until: f64,
    /// Smoothed time to first byte (streaming) or total time (non-streaming), seconds.
    pub latency: Option<f64>,
    pub last_used: f64,
    pub last_error: String,
}

#[derive(Default)]
struct Inner {
    state: HashMap<String, MemberState>,
    key_in_flight: HashMap<i64, i64>,
}

pub struct Pool {
    pub db: Arc<Db>,
    start: Instant,
    poll_every: f64,
    inner: Mutex<Inner>,
    poll_client: reqwest::Client,
    up_client: reqwest::Client,
    stop: Notify,
    pub announcement: Mutex<Option<discover::Announcement>>,
}

// ---- pure routing + quota logic (unit-tested) ---------------------------------
/// Quota check done before routing. `Err` carries the 429 message.
pub fn check_quota(key: &Key, tokens_today: i64, requests_today: i64) -> Result<(), String> {
    if key.daily_requests > 0 && requests_today >= key.daily_requests {
        return Err(format!(
            "daily request quota reached for key {:?}",
            key.name
        ));
    }
    if key.daily_tokens > 0 && tokens_today >= key.daily_tokens {
        return Err(format!("daily token quota reached for key {:?}", key.name));
    }
    Ok(())
}

/// Ranked eligible members (best first, as indexes into `members`), plus whether any
/// healthy member lists the model at all.
///
/// score = load_ratio * 10 + (0 if model loaded else 3) + (2 if clearly slow else 0);
/// ties go to the least recently used. "Clearly slow" = latency above 2x the best eligible
/// member's plus 50 ms, so timing noise never pins all traffic on one machine.
pub fn rank_members(
    model: &str,
    keep_local: bool,
    exclude: &HashSet<String>,
    now: f64,
    members: &[(Member, &MemberState)],
) -> (Vec<usize>, bool) {
    let mut listed = false;
    let mut eligible: Vec<(usize, &MemberState, f64)> = vec![];
    for (i, (m, s)) in members.iter().enumerate() {
        if (keep_local && !m.own) || !s.healthy || !s.info.models.iter().any(|x| x == model) {
            continue;
        }
        listed = true;
        if exclude.contains(&m.name) || now < s.quarantine_until || !s.info.accepting {
            continue;
        }
        let cap = s.info.max_concurrent.max(1);
        let busy = s.in_flight.max(s.info.in_flight);
        if busy >= cap {
            continue;
        }
        eligible.push((i, s, busy as f64 / cap as f64));
    }
    let best = eligible
        .iter()
        .filter_map(|(_, s, _)| s.latency)
        .fold(None, |a: Option<f64>, l| Some(a.map_or(l, |a| a.min(l))));
    let best = best.unwrap_or(0.0);
    let mut ranked: Vec<(f64, f64, usize)> = eligible
        .iter()
        .map(|(i, s, ratio)| {
            let slow = s.latency.is_some_and(|l| l > 2.0 * best + 0.05);
            let warm = s.info.loaded.iter().any(|x| x == model);
            let score = ratio * 10.0 + if warm { 0.0 } else { 3.0 } + if slow { 2.0 } else { 0.0 };
            (score, s.last_used, *i)
        })
        .collect();
    ranked.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    (ranked.into_iter().map(|r| r.2).collect(), listed)
}

fn estimate_tokens(chars: usize) -> i64 {
    (chars / 4).max(1) as i64
}

/// Running totals for one streamed response.
#[derive(Debug, Default)]
pub struct Acc {
    pub prompt: i64,
    pub completion: i64,
    pub chars: usize,
    pub usage: bool,
    pub done: bool,
}

/// Track usage/content of one SSE line; returns (drop_this_line, skip_next_blank_line).
pub fn scan_sse(
    line: &[u8],
    acc: &mut Acc,
    skip_blank: bool,
    client_wants_usage: bool,
) -> (bool, bool) {
    let text = String::from_utf8_lossy(line);
    let text = text.trim();
    if skip_blank && text.is_empty() {
        return (true, false);
    }
    let Some(payload) = text.strip_prefix("data:") else {
        return (false, skip_blank);
    };
    let payload = payload.trim();
    if payload == "[DONE]" {
        acc.done = true;
        return (false, skip_blank);
    }
    if !payload.starts_with('{') {
        return (false, skip_blank);
    }
    let Ok(chunk) = serde_json::from_str::<Value>(payload) else {
        return (false, skip_blank);
    };
    let mut drop = false;
    if let Some(u) = chunk
        .get("usage")
        .filter(|u| u.as_object().is_some_and(|o| !o.is_empty()))
    {
        acc.usage = true;
        acc.prompt = u["prompt_tokens"].as_i64().unwrap_or(0);
        acc.completion = u["completion_tokens"].as_i64().unwrap_or(0);
        let has_choices = chunk["choices"].as_array().is_some_and(|c| !c.is_empty());
        drop = !client_wants_usage && !has_choices;
    }
    if let Some(choices) = chunk["choices"].as_array() {
        for ch in choices {
            acc.chars += ch["delta"]["content"]
                .as_str()
                .map_or(0, |s| s.chars().count());
        }
    }
    (drop, drop)
}

// ---- pool ---------------------------------------------------------------
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Pool {
    pub fn new(db: Arc<Db>, read_timeout: f64, poll_every: f64) -> Arc<Pool> {
        let up_client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs_f64(CONNECT_TIMEOUT))
            .read_timeout(Duration::from_secs_f64(read_timeout))
            .pool_idle_timeout(Duration::from_secs(10))
            .build()
            .expect("http client");
        Arc::new(Pool {
            db,
            start: Instant::now(),
            poll_every,
            inner: Mutex::new(Inner::default()),
            poll_client: http_client(CONNECT_TIMEOUT, CONNECT_TIMEOUT),
            up_client,
            stop: Notify::new(),
            announcement: Mutex::new(None),
        })
    }

    fn clock(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    /// Run `f` on a member's state (created on first use).
    pub fn with_state<R>(&self, name: &str, f: impl FnOnce(&mut MemberState) -> R) -> R {
        f(lock(&self.inner).state.entry(name.to_string()).or_default())
    }

    pub fn quarantine_until(&self, name: &str) -> f64 {
        self.with_state(name, |s| s.quarantine_until)
    }

    pub fn set_in_flight(&self, name: &str, n: usize) {
        self.with_state(name, |s| s.in_flight = n);
    }

    // ---- membership + health ----------------------------------------
    pub async fn poll(&self, m: &Member) {
        let res = async {
            let r = self
                .poll_client
                .get(format!("{}/barnraise/info", m.url))
                .bearer_auth(&m.token)
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if r.status() != 200 {
                return Err(format!("info returned {}", r.status().as_u16()));
            }
            r.json::<Info>().await.map_err(|e| e.to_string())
        }
        .await;
        self.with_state(&m.name, |s| match res {
            Ok(info) => (s.info, s.healthy, s.last_error) = (info, true, String::new()),
            Err(e) => (s.healthy, s.last_error) = (false, e.chars().take(120).collect()),
        });
    }

    pub async fn poll_all(&self) {
        let members = self.db.members();
        futures_util::future::join_all(members.iter().map(|m| self.poll(m))).await;
        let names: HashSet<&str> = members.iter().map(|m| m.name.as_str()).collect();
        lock(&self.inner)
            .state
            .retain(|k, _| names.contains(k.as_str()));
    }

    pub fn start(self: &Arc<Self>) {
        let p = self.clone();
        tokio::spawn(async move {
            loop {
                p.poll_all().await;
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs_f64(p.poll_every)) => {}
                    _ = p.stop.notified() => return,
                }
            }
        });
    }

    pub fn stop(&self) {
        self.stop.notify_waiters();
        lock(&self.announcement).take();
    }

    // ---- routing -----------------------------------------------------
    pub fn candidates(
        &self,
        model: &str,
        keep_local: bool,
        exclude: &HashSet<String>,
    ) -> (Vec<Member>, bool) {
        let members = self.db.members();
        let mut inner = lock(&self.inner);
        for m in &members {
            inner.state.entry(m.name.clone()).or_default();
        }
        let pairs: Vec<(Member, &MemberState)> = members
            .iter()
            .map(|m| (m.clone(), &inner.state[&m.name]))
            .collect();
        let (order, listed) = rank_members(model, keep_local, exclude, self.clock(), &pairs);
        (
            order.into_iter().map(|i| members[i].clone()).collect(),
            listed,
        )
    }

    pub fn models(&self, keep_local: bool) -> Vec<String> {
        let members = self.db.members();
        let inner = lock(&self.inner);
        let mut out = std::collections::BTreeSet::new();
        for m in &members {
            if let Some(s) = inner.state.get(&m.name)
                && s.healthy
                && s.info.accepting
                && (m.own || !keep_local)
            {
                out.extend(s.info.models.iter().cloned());
            }
        }
        out.into_iter().collect()
    }

    // ---- dashboard snapshot -----------------------------------------
    pub fn snapshot(&self) -> Value {
        let served = self.db.served_by_member();
        let members = self.db.members();
        let mut inner = lock(&self.inner);
        let rows: Vec<Value> = members
            .iter()
            .map(|m| {
                let s = inner.state.entry(m.name.clone()).or_default();
                let i = &s.info;
                let reason = if s.healthy {
                    i.reason.clone()
                } else if s.last_error.is_empty() {
                    "no answer".into()
                } else {
                    s.last_error.clone()
                };
                json!({"name": m.name, "url": m.url, "own": m.own, "healthy": s.healthy,
                    "accepting": i.accepting && s.healthy, "reason": reason, "models": i.models,
                    "loaded": i.loaded, "in_flight": s.in_flight.max(i.in_flight),
                    "max_concurrent": i.max_concurrent,
                    "latency_ms": s.latency.map(|l| (l * 1000.0).round() as i64),
                    "served": served.get(&m.name).copied().unwrap_or_default()})
            })
            .collect();
        drop(inner);
        json!({"pool": self.db.get_meta("name").unwrap_or_else(|| "pool".into()), "members": rows,
               "keys": self.db.keys_with_usage(), "time": now_ts()})
    }

    fn observe(&self, name: &str, t_req: Instant) {
        let dt = t_req.elapsed().as_secs_f64();
        self.with_state(name, |s| {
            s.latency = Some(s.latency.map_or(dt, |l| 0.7 * l + 0.3 * dt))
        });
    }

    fn fail(&self, name: &str, why: &str) {
        let until = self.clock() + QUARANTINE;
        self.with_state(name, |s| {
            s.quarantine_until = until;
            s.last_error = why.chars().take(120).collect();
        });
    }
}

/// Frees a member's in-flight slot on drop (idempotent through `Option`).
struct MemberSlot {
    pool: Arc<Pool>,
    name: String,
}
impl Drop for MemberSlot {
    fn drop(&mut self) {
        self.pool
            .with_state(&self.name, |s| s.in_flight = s.in_flight.saturating_sub(1));
    }
}

struct KeySlot {
    pool: Arc<Pool>,
    id: i64,
}
impl Drop for KeySlot {
    fn drop(&mut self) {
        if let Some(n) = lock(&self.pool.inner).key_in_flight.get_mut(&self.id) {
            *n -= 1;
        }
    }
}

// ---- HTTP -------------------------------------------------------------
type S = State<Arc<Pool>>;

pub fn router(pool: Arc<Pool>) -> Router {
    Router::new()
        .route("/v1/models", get(models))
        .route("/pool/register", post(register))
        .route("/pool/leave", post(leave))
        .route(CHAT, post(chat))
        .fallback(|| async { ApiError::new(404, "not found") })
        .with_state(pool)
}

fn key_of(p: &Pool, h: &HeaderMap) -> Result<Key, ApiError> {
    let b = bearer(h);
    (!b.is_empty())
        .then(|| p.db.key_by_secret(&b))
        .flatten()
        .ok_or_else(|| ApiError::new(401, "valid API key required (Authorization: Bearer br-...)"))
}

fn keep_local(key: &Key, h: &HeaderMap) -> bool {
    key.keep_local || header(h, "x-barnraise-keep-local") == "1"
}

async fn models(State(p): S, h: HeaderMap) -> ApiResult {
    let key = key_of(&p, &h)?;
    let data: Vec<Value> = p
        .models(keep_local(&key, &h))
        .into_iter()
        .map(|m| json!({"id": m, "object": "model", "owned_by": "barnraise"}))
        .collect();
    Ok(json_response(200, &json!({"object": "list", "data": data})))
}

async fn register(State(p): S, req: Request) -> ApiResult {
    let (parts, body) = req.into_parts();
    let d = read_json(&parts.headers, body, 16384).await?;
    let (name, url, token) = (
        d.get("name").and_then(Value::as_str),
        d.get("url").and_then(Value::as_str),
        d.get("token").and_then(Value::as_str),
    );
    let (Some(name), Some(url), Some(token)) = (name, url, token) else {
        return Err(ApiError::new(400, "need name, url, token"));
    };
    if !valid_name(name) || !(16..=200).contains(&token.chars().count()) {
        return Err(ApiError::new(400, "need name, url, token"));
    }
    split_url(url).map_err(|_| ApiError::new(400, "bad url"))?;
    let db = &p.db;
    let internal = |e: rusqlite::Error| ApiError::new(500, e.to_string());
    match db.member(name) {
        Some(ex) if same(&ex.token, token) => db
            .upsert_member(name, url, token, ex.own)
            .map_err(internal)?, // address update
        Some(_) => return Err(ApiError::new(403, "name already taken")),
        None => {
            let own = d
                .get("invite")
                .and_then(Value::as_str)
                .and_then(|i| db.consume_invite(i))
                .ok_or_else(|| ApiError::new(403, "invite invalid, expired or used up"))?;
            db.upsert_member(name, url, token, own).map_err(internal)?;
        }
    }
    if let Some(m) = db.member(name) {
        p.poll(&m).await;
    }
    Ok(json_response(
        200,
        &json!({"ok": true, "pool": db.get_meta("name").unwrap_or_else(|| "pool".into())}),
    ))
}

async fn leave(State(p): S, req: Request) -> ApiResult {
    let (parts, body) = req.into_parts();
    let d = read_json(&parts.headers, body, 4096).await?;
    let name = d.get("name").and_then(Value::as_str).unwrap_or("");
    match p.db.member(name) {
        Some(m) if same(&m.token, &bearer(&parts.headers)) => {
            p.db.remove_member(&m.name);
            p.with_state(&m.name, |s| s.healthy = false);
            Ok(json_response(200, &json!({"ok": true})))
        }
        _ => Err(ApiError::new(401, "unknown member or bad token")),
    }
}

async fn chat(State(p): S, req: Request) -> ApiResult {
    let (parts, body) = req.into_parts();
    let key = key_of(&p, &parts.headers)?;
    let raw = read_body(&parts.headers, body, MAX_BODY).await?;
    let bad = || ApiError::new(400, "JSON body with a string model is required");
    let mut req: Value = serde_json::from_slice(&raw).map_err(|_| bad())?;
    let model = req
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(bad)?
        .to_string();
    let stream = req
        .get("stream")
        .is_some_and(|s| !matches!(s, Value::Null | Value::Bool(false)) && s != &json!(0));
    let (tokens, reqs) = p.db.usage_today(key.id);
    check_quota(&key, tokens, reqs).map_err(|m| ApiError::new(429, m))?;
    let kslot = {
        let mut inner = lock(&p.inner);
        let n = inner.key_in_flight.entry(key.id).or_insert(0);
        if *n >= key.max_concurrent {
            return Err(ApiError::new(
                429,
                format!("key {:?} is at its concurrent limit", key.name),
            ));
        }
        *n += 1;
        KeySlot {
            pool: p.clone(),
            id: key.id,
        }
    };
    let keep = keep_local(&key, &parts.headers);
    let client_wants_usage = req["stream_options"]["include_usage"]
        .as_bool()
        .unwrap_or(false);
    let body = if stream {
        // ask the member for real token counts; the extra chunk is hidden again below
        if !req["stream_options"].is_object() {
            req["stream_options"] = json!({});
        }
        req["stream_options"]["include_usage"] = json!(true);
        Bytes::from(req.to_string())
    } else {
        raw
    };
    let ctx = Ctx {
        key,
        model,
        stream,
        client_wants_usage,
        t0: Instant::now(),
        body,
    };
    route(&p, ctx, keep, kslot).await
}

struct Ctx {
    key: Key,
    model: String,
    stream: bool,
    client_wants_usage: bool,
    t0: Instant,
    body: Bytes,
}

async fn route(p: &Arc<Pool>, ctx: Ctx, keep_local: bool, kslot: KeySlot) -> ApiResult {
    let model = ctx.model.clone();
    let mut kslot = Some(kslot);
    let mut tried: HashSet<String> = HashSet::new();
    loop {
        let (cands, listed) = p.candidates(&model, keep_local, &tried);
        let Some(m) = cands.into_iter().next() else {
            return Err(if !tried.is_empty() {
                ApiError::new(503, format!("all members for {model:?} failed or are busy"))
            } else if !listed {
                let w = if keep_local {
                    " among your own machines"
                } else {
                    ""
                };
                ApiError::new(404, format!("no member shares model {model:?}{w}"))
            } else {
                ApiError::new(503, format!("no member available for {model:?} right now"))
            });
        };
        tried.insert(m.name.clone());
        if let Some(resp) = attempt(p, &m, &ctx, tried.len(), &mut kslot).await {
            return Ok(resp);
        }
    }
}

fn respond(
    status: u16,
    ctype: &str,
    hdr: &[(&str, String)],
    body: Body,
    len: Option<usize>,
) -> Response {
    let mut b = Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY))
        .header("content-type", ctype);
    if let Some(n) = len {
        b = b.header("content-length", n);
    }
    for (k, v) in hdr {
        b = b.header(*k, v.as_str());
    }
    b.body(body).unwrap_or_default()
}

fn ledger(
    p: &Pool,
    ctx: &Ctx,
    member: &str,
    prompt: i64,
    completion: i64,
    status: i64,
    estimated: bool,
) {
    p.db.record_usage(&Usage {
        key_id: ctx.key.id,
        member,
        model: &ctx.model,
        prompt,
        completion,
        ms: ctx.t0.elapsed().as_millis() as i64,
        status,
        estimated,
    });
}

/// Try one member. `Some` when the client got a response (success or relayed client error).
async fn attempt(
    p: &Arc<Pool>,
    m: &Member,
    ctx: &Ctx,
    attempt: usize,
    kslot: &mut Option<KeySlot>,
) -> Option<Response> {
    let now = p.clock();
    p.with_state(&m.name, |s| {
        s.in_flight += 1;
        s.last_used = now;
    });
    let mut slot = Some(MemberSlot {
        pool: p.clone(),
        name: m.name.clone(),
    });
    let t_req = Instant::now();
    let fail = |why: String| {
        p.fail(&m.name, &why);
        None
    };
    let hdr = [
        ("x-barnraise-member", m.name.clone()),
        ("x-barnraise-attempts", attempt.to_string()),
    ];
    let r = match p
        .up_client
        .post(format!("{}{CHAT}", m.url))
        .bearer_auth(&m.token)
        .header("content-type", "application/json")
        .body(ctx.body.clone())
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return fail(e.to_string()),
    };
    let status = r.status().as_u16();
    if matches!(status, 401 | 403 | 429) || status >= 500 {
        return fail(format!("member answered {status}"));
    }
    if !ctx.stream || status != 200 {
        let data = match r.bytes().await {
            Ok(d) => d,
            Err(e) => return fail(e.to_string()),
        };
        let parsed = if status == 200 {
            match serde_json::from_slice::<Value>(&data) {
                Ok(v) => Some(v), // truncated or garbage output means failover
                Err(e) => return fail(e.to_string()),
            }
        } else {
            None
        };
        slot.take();
        if let Some(v) = parsed {
            let u = v
                .get("usage")
                .filter(|u| u.as_object().is_some_and(|o| !o.is_empty()));
            let get = |k: &str| u.and_then(|u| u[k].as_i64()).unwrap_or(0);
            ledger(
                p,
                ctx,
                &m.name,
                get("prompt_tokens"),
                get("completion_tokens"),
                200,
                u.is_none(),
            );
            p.observe(&m.name, t_req);
        }
        let len = data.len();
        return Some(respond(
            status,
            "application/json",
            &hdr,
            Body::from(data),
            Some(len),
        ));
    }
    // streaming: read the first line before committing, so failover is invisible until then
    let mut lines = Lines::new(r.bytes_stream());
    match lines.next().await {
        Some(Ok(first)) => {
            p.observe(&m.name, t_req);
            let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
            let (p, m, ctx_key, model, t0) = (
                p.clone(),
                m.clone(),
                ctx.key.clone(),
                ctx.model.clone(),
                ctx.t0,
            );
            let wants = ctx.client_wants_usage;
            let kslot = kslot.take();
            tokio::spawn(async move {
                relay(
                    &p,
                    &m,
                    (ctx_key, model, t0, wants),
                    first,
                    lines,
                    tx,
                    t_req,
                    slot,
                    kslot,
                )
                .await;
            });
            Some(respond(
                200,
                "text/event-stream",
                &[
                    hdr[0].clone(),
                    hdr[1].clone(),
                    ("cache-control", "no-cache".into()),
                ],
                Body::from_stream(ReceiverStream::new(rx)),
                None,
            ))
        }
        Some(Err(e)) => fail(e.to_string()),
        None => fail("empty stream".into()),
    }
}

/// Relay the rest of an SSE stream to the client, line by line, and write the ledger row.
#[allow(clippy::too_many_arguments)]
async fn relay(
    p: &Arc<Pool>,
    m: &Member,
    (key, model, t0, wants_usage): (Key, String, Instant, bool),
    first: Bytes,
    mut lines: Lines,
    tx: mpsc::Sender<Result<Bytes, std::io::Error>>,
    _t_req: Instant,
    mut slot: Option<MemberSlot>,
    _kslot: Option<KeySlot>,
) {
    let ctx = Ctx {
        key,
        model,
        stream: true,
        client_wants_usage: wants_usage,
        t0,
        body: Bytes::new(),
    };
    let mut acc = Acc::default();
    let (mut skip_blank, mut client_gone) = (false, false);
    let mut line = Some(Ok(first));
    while let Some(Ok(l)) = line {
        let (drop, skip) = scan_sse(&l, &mut acc, skip_blank, wants_usage);
        skip_blank = skip;
        if acc.done {
            slot.take(); // the member is free as soon as it said [DONE]
        }
        if !drop && tx.send(Ok(l)).await.is_err() {
            client_gone = true;
            break;
        }
        line = lines.next().await;
    }
    let tokens = if acc.completion > 0 {
        acc.completion
    } else {
        estimate_tokens(acc.chars)
    };
    if client_gone {
        ledger(p, &ctx, &m.name, acc.prompt, tokens, 499, !acc.usage);
        return;
    }
    if !acc.done {
        // member died mid-stream: nothing sane to resume, so say so honestly
        p.fail(&m.name, "stream ended without [DONE]");
        let err = json!({"error": {"message": format!("member {} failed mid-stream", m.name), "type": "member_failed"}});
        let _ = tx.send(Ok(Bytes::from(format!("data: {err}\n\n")))).await;
        ledger(p, &ctx, &m.name, acc.prompt, tokens, 502, !acc.usage);
        return;
    }
    ledger(p, &ctx, &m.name, acc.prompt, tokens, 200, !acc.usage);
}

/// Splits an upstream byte stream into lines (each keeps its trailing newline).
struct Lines {
    up: std::pin::Pin<Box<dyn futures_util::Stream<Item = reqwest::Result<Bytes>> + Send>>,
    buf: BytesMut,
    ended: bool,
}

impl Lines {
    fn new(s: impl futures_util::Stream<Item = reqwest::Result<Bytes>> + Send + 'static) -> Self {
        Lines {
            up: Box::pin(s),
            buf: BytesMut::new(),
            ended: false,
        }
    }

    async fn next(&mut self) -> Option<Result<Bytes, reqwest::Error>> {
        loop {
            if let Some(i) = self.buf.iter().position(|b| *b == b'\n') {
                return Some(Ok(self.buf.split_to(i + 1).freeze()));
            }
            if self.ended {
                return (!self.buf.is_empty()).then(|| Ok(self.buf.split().freeze()));
            }
            match self.up.next().await {
                Some(Ok(c)) => self.buf.extend_from_slice(&c),
                Some(Err(e)) => {
                    self.ended = true;
                    self.buf.clear();
                    return Some(Err(e));
                }
                None => self.ended = true,
            }
        }
    }
}

pub fn announce_pool(pool: &Pool, host: &str, port: u16) {
    let name = pool.db.get_meta("name").unwrap_or_else(|| "pool".into());
    *lock(&pool.announcement) = discover::announce("pool", &name, host, port, &[]);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(name: &str, own: bool) -> Member {
        Member {
            name: name.into(),
            url: String::new(),
            token: String::new(),
            own,
        }
    }

    fn st(models: &[&str], loaded: &[&str], max: usize, in_flight: usize) -> MemberState {
        MemberState {
            healthy: true,
            info: Info {
                models: models.iter().map(|s| s.to_string()).collect(),
                loaded: loaded.iter().map(|s| s.to_string()).collect(),
                accepting: true,
                max_concurrent: max,
                ..Default::default()
            },
            in_flight,
            ..Default::default()
        }
    }

    fn rank(
        members: &[(Member, MemberState)],
        keep: bool,
        exclude: &[&str],
    ) -> (Vec<String>, bool) {
        let refs: Vec<(Member, &MemberState)> =
            members.iter().map(|(m, s)| (m.clone(), s)).collect();
        let ex: HashSet<String> = exclude.iter().map(|s| s.to_string()).collect();
        let (o, l) = rank_members("m1", keep, &ex, 100.0, &refs);
        (
            o.into_iter().map(|i| members[i].0.name.clone()).collect(),
            l,
        )
    }

    #[test]
    fn warm_member_beats_cold() {
        let ms = [
            (m("cold", false), st(&["m1"], &[], 2, 0)),
            (m("warm", false), st(&["m1"], &["m1"], 2, 0)),
        ];
        assert_eq!(rank(&ms, false, &[]).0, ["warm", "cold"]);
    }

    #[test]
    fn less_loaded_member_wins() {
        let ms = [
            (m("busy", false), st(&["m1"], &["m1"], 2, 1)),
            (m("idle", false), st(&["m1"], &["m1"], 2, 0)),
        ];
        assert_eq!(rank(&ms, false, &[]).0, ["idle", "busy"]);
    }

    #[test]
    fn ties_go_to_least_recently_used() {
        let mut a = st(&["m1"], &["m1"], 1, 0);
        a.last_used = 5.0;
        let ms = [
            (m("a", false), a),
            (m("b", false), st(&["m1"], &["m1"], 1, 0)),
        ];
        assert_eq!(rank(&ms, false, &[]).0, ["b", "a"]);
    }

    #[test]
    fn full_quarantined_excluded_and_missing_model_are_skipped() {
        let mut q = st(&["m1"], &[], 2, 0);
        q.quarantine_until = 200.0;
        let mut down = st(&["m1"], &[], 2, 0);
        down.healthy = false;
        let mut paused = st(&["m1"], &[], 2, 0);
        paused.info.accepting = false;
        let ms = [
            (m("full", false), st(&["m1"], &[], 1, 1)),
            (m("quar", false), q),
            (m("down", false), down),
            (m("paused", false), paused),
            (m("other", false), st(&["m2"], &[], 2, 0)),
            (m("tried", false), st(&["m1"], &[], 2, 0)),
        ];
        let (order, listed) = rank(&ms, false, &["tried"]);
        assert!(order.is_empty());
        assert!(
            listed,
            "members list the model even though none can serve it now"
        );
        assert!(!rank(&[(m("other", false), st(&["m2"], &[], 2, 0))], false, &[]).1);
    }

    #[test]
    fn agent_reported_load_counts_too() {
        let mut s = st(&["m1"], &[], 1, 0);
        s.info.in_flight = 1; // pool thinks idle, agent says busy
        assert!(rank(&[(m("a", false), s)], false, &[]).0.is_empty());
    }

    #[test]
    fn keep_local_only_considers_own_machines_and_never_falls_back() {
        let ms = [
            (m("friend", false), st(&["m1"], &["m1"], 2, 0)),
            (m("mine", true), st(&["m1"], &[], 2, 0)),
        ];
        assert_eq!(rank(&ms, true, &[]).0, ["mine"]);
        let only_friend = [(m("friend", false), st(&["m1"], &["m1"], 2, 0))];
        let (order, listed) = rank(&only_friend, true, &[]);
        assert!(order.is_empty() && !listed);
    }

    #[test]
    fn clearly_slow_members_are_penalised_but_noise_is_not() {
        let mut slow = st(&["m1"], &["m1"], 2, 0);
        slow.latency = Some(1.0);
        slow.last_used = 0.0;
        let mut fast = st(&["m1"], &["m1"], 2, 0);
        fast.latency = Some(0.1);
        fast.last_used = 9.0;
        assert_eq!(
            rank(
                &[(m("slow", false), slow), (m("fast", false), fast)],
                false,
                &[]
            )
            .0,
            ["fast", "slow"]
        );
        let mut a = st(&["m1"], &["m1"], 2, 0);
        a.latency = Some(0.030);
        let mut b = st(&["m1"], &["m1"], 2, 0);
        b.latency = Some(0.010);
        b.last_used = 9.0;
        assert_eq!(
            rank(&[(m("a", false), a), (m("b", false), b)], false, &[]).0,
            ["a", "b"],
            "3x but only 20 ms apart is noise"
        );
    }

    fn key(dt: i64, dr: i64) -> Key {
        Key {
            id: 1,
            name: "k".into(),
            daily_tokens: dt,
            daily_requests: dr,
            max_concurrent: 4,
            keep_local: false,
        }
    }

    #[test]
    fn quota_limits() {
        assert!(
            check_quota(&key(0, 0), 1_000_000, 1_000_000).is_ok(),
            "0 means unlimited"
        );
        assert!(check_quota(&key(0, 2), 0, 1).is_ok());
        assert!(
            check_quota(&key(0, 2), 0, 2)
                .unwrap_err()
                .contains("request quota")
        );
        assert!(check_quota(&key(15, 0), 11, 1).is_ok());
        assert!(
            check_quota(&key(15, 0), 22, 2)
                .unwrap_err()
                .contains("token quota")
        );
    }

    #[test]
    fn sse_usage_chunk_hidden_unless_client_asked() {
        let mut acc = Acc::default();
        let content = br#"data: {"choices":[{"delta":{"content":"hello "}}]}"#;
        assert_eq!(scan_sse(content, &mut acc, false, false), (false, false));
        assert_eq!(acc.chars, 6);
        let usage = br#"data: {"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":4}}"#;
        assert_eq!(
            scan_sse(usage, &mut acc, false, false),
            (true, true),
            "dropped, and so is its blank line"
        );
        assert_eq!((acc.prompt, acc.completion, acc.usage), (7, 4, true));
        assert_eq!(scan_sse(b"\n", &mut acc, true, false), (true, false));
        assert!(
            !scan_sse(usage, &mut Acc::default(), false, true).0,
            "client asked for usage"
        );
        scan_sse(b"data: [DONE]\n", &mut acc, false, false);
        assert!(acc.done);
    }

    #[test]
    fn sse_ignores_noise_and_estimates_tokens() {
        let mut acc = Acc::default();
        for l in [
            &b": keepalive\n"[..],
            b"data: not json\n",
            b"data: {broken\n",
            b"event: x\n",
        ] {
            assert_eq!(scan_sse(l, &mut acc, false, false), (false, false));
        }
        assert_eq!(estimate_tokens(0), 1);
        assert_eq!(estimate_tokens(40), 10);
    }
}
