//! Pool: OpenAI-compatible endpoint that routes whole requests to the best member, with failover.
//!
//! Members are reached over one mutual-TLS HTTP/2 link each: either an outbound tunnel the
//! member opened (no open port on the member) or a connection the pool dials (LAN mode).

use crate::db::{Db, Key, Member, Usage};
use crate::discover;
use crate::guard::{Guard, Limits, Verdict};
use crate::link::{self, ReqBody, Send2};
use crate::queue::{Job, Queue};
use crate::serve::{self, Gate};
use crate::shard::ShardState;
use crate::tls::{self, Identity, allow_one, valid_fp};
use crate::util::*;
use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::{get, post};
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_rustls::server::TlsStream;
use tokio_stream::wrappers::ReceiverStream;

pub const CHAT: &str = "/v1/chat/completions";
pub const POLL_EVERY: f64 = 3.0;
pub const QUARANTINE: f64 = 5.0;
pub const CONNECT_TIMEOUT: f64 = 3.0;

/// One served request, kept in memory only (the last 50). Never holds prompt text.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Activity {
    pub id: u64,
    pub ts: f64,
    pub key: String,
    pub machine: String,
    pub model: String,
    pub tokens: i64,
    pub ms: i64,
}

/// What a member's `/barnraise/info` reports about sharding.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ShardInfo {
    #[serde(default)]
    pub allowed: bool,
    #[serde(default)]
    pub mem_mb: Option<u64>,
    #[serde(default)]
    pub active: bool,
}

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
    #[serde(default)]
    pub shard: ShardInfo,
    /// How long (seconds) this member has been unable to reach the primary pool, if at all.
    #[serde(default)]
    pub primary_down_s: Option<f64>,
}

/// In-memory, per-member dynamic state. Membership itself lives in SQLite.
#[derive(Debug, Default)]
pub struct MemberState {
    pub info: Info,
    pub healthy: bool,
    pub in_flight: usize,
    /// Pool clock (seconds) until which this member is skipped.
    pub quarantine_until: f64,
    /// Smoothed time to first byte, seconds (measured on streamed requests).
    pub ttfb: Option<f64>,
    /// Smoothed generation speed, tokens per second.
    pub tps: Option<f64>,
    pub last_used: f64,
    pub last_error: String,
    /// Pool clock of the last good health check.
    pub last_seen: Option<f64>,
    /// Failed attempts on this member since the pool started.
    pub errors: u64,
    pub hist_ttfb: crate::metrics::Hist,
    pub hist_dur: crate::metrics::Hist,
}

#[derive(Default)]
pub(crate) struct Inner {
    pub state: HashMap<String, MemberState>,
    pub key_in_flight: HashMap<i64, i64>,
    /// Outbound tunnels members opened to us: (id, link).
    pub tunnels: HashMap<String, (u64, Send2)>,
    /// Links we dialled (LAN mode): (pinned fingerprint, link).
    pub links: HashMap<String, (String, Send2)>,
    pub next_id: u64,
}

pub struct Pool {
    pub db: Arc<Db>,
    pub identity: Identity,
    pub guard: Guard,
    pub(crate) inner: Mutex<Inner>,
    pub shard: Mutex<Option<ShardState>>,
    pub(crate) standby: Mutex<Option<crate::standby::StandbyState>>,
    queue: Mutex<Queue<Member>>,
    affinity: Mutex<crate::affinity::Affinity>,
    queue_len: AtomicUsize,
    /// (per-key cap, longest wait). A zero wait turns queueing off.
    queue_cfg: Mutex<(usize, Duration)>,
    pub admin_token: Mutex<String>,
    /// A second, read-only token that can fetch `/metrics` and nothing else.
    pub metrics_token: Mutex<String>,
    activity: Mutex<VecDeque<Activity>>,
    activity_seq: AtomicU64,
    join_codes: Mutex<crate::joincode::Codes>,
    start: Instant,
    poll_every: f64,
    pub(crate) read_timeout: Duration,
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
    sticky: Option<&str>,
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
        .filter_map(|(_, s, _)| s.est_time())
        .fold(None, |a: Option<f64>, e| Some(a.map_or(e, |a| a.min(e))));
    let mut ranked: Vec<(f64, f64, usize)> = eligible
        .iter()
        .map(|(i, s, ratio)| {
            let warm = s.info.loaded.iter().any(|x| x == model);
            let score =
                ratio * 10.0 + if warm { 0.0 } else { 3.0 } + speed_penalty(s.est_time(), best);
            (score, s.last_used, *i)
        })
        .collect();
    ranked.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    let mut order: Vec<usize> = ranked.into_iter().map(|r| r.2).collect();
    // the member that holds this conversation's cache goes first, unless it is getting busy
    if let Some(name) = sticky
        && let Some(pos) = order.iter().position(|i| members[*i].0.name == name)
        && eligible
            .iter()
            .any(|(i, _, ratio)| *i == order[pos] && *ratio < STICKY_MAX_LOAD)
    {
        let i = order.remove(pos);
        order.insert(0, i);
    }
    (order, listed)
}

/// A sticky member is used only while its load stays below this share of its capacity.
pub const STICKY_MAX_LOAD: f64 = 0.5;
/// A reference answer length for comparing members' speed.
const REF_TOKENS: f64 = 100.0;

impl MemberState {
    /// Estimated seconds for a typical answer: time to first byte plus a reference answer at
    /// this member's measured speed. `None` until something was measured.
    pub fn est_time(&self) -> Option<f64> {
        if self.ttfb.is_none() && self.tps.is_none() {
            return None;
        }
        Some(self.ttfb.unwrap_or(0.0) + self.tps.map_or(0.0, |t| REF_TOKENS / t.max(0.1)))
    }
}

/// Score added to a member that is clearly slower than the best eligible one, up to 2.5
/// (a quarter of a full load). Differences under 50 ms are timing noise and cost nothing, and
/// a member nobody has measured yet costs nothing, so it gets tried.
pub fn speed_penalty(est: Option<f64>, best: Option<f64>) -> f64 {
    match (est, best) {
        (Some(e), Some(b)) if e - b > 0.05 => ((e / b.max(1e-3)) - 1.0).clamp(0.0, 1.0) * 2.5,
        _ => 0.0,
    }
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
pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A response from a member link or from the local sharded `llama-server`.
pub enum Up {
    Member(link::UpResp),
    Local(reqwest::Response),
}

impl Up {
    pub fn status(&self) -> u16 {
        match self {
            Up::Member(r) => r.status,
            Up::Local(r) => r.status().as_u16(),
        }
    }

    async fn bytes(self) -> Result<Bytes, String> {
        match self {
            Up::Member(r) => r.bytes().await,
            Up::Local(r) => r.bytes().await.map_err(|e| e.to_string()),
        }
    }

    fn stream(self) -> BoxStream<'static, Result<Bytes, String>> {
        match self {
            Up::Member(r) => r.stream().boxed(),
            Up::Local(r) => r
                .bytes_stream()
                .map(|c| c.map_err(|e| e.to_string()))
                .boxed(),
        }
    }
}

impl Pool {
    pub fn new(
        db: Arc<Db>,
        identity: Identity,
        read_timeout: f64,
        poll_every: f64,
        limits: Limits,
    ) -> Arc<Pool> {
        Arc::new(Pool {
            db,
            identity,
            guard: Guard::new(limits),
            inner: Mutex::new(Inner::default()),
            shard: Mutex::new(None),
            standby: Mutex::new(None),
            queue: Mutex::new(Queue::default()),
            affinity: Mutex::new(crate::affinity::Affinity::default()),
            queue_len: AtomicUsize::new(0),
            queue_cfg: Mutex::new((64, Duration::from_secs(60))),
            admin_token: Mutex::new(String::new()),
            metrics_token: Mutex::new(String::new()),
            activity: Mutex::new(VecDeque::new()),
            activity_seq: AtomicU64::new(0),
            join_codes: Mutex::new(Default::default()),
            start: Instant::now(),
            poll_every,
            read_timeout: Duration::from_secs_f64(read_timeout),
            stop: Notify::new(),
            announcement: Mutex::new(None),
        })
    }

    pub fn clock(&self) -> f64 {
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

    pub fn has_tunnel(&self, name: &str) -> bool {
        lock(&self.inner)
            .tunnels
            .get(name)
            .is_some_and(|t| !t.1.is_closed())
    }

    // ---- links ---------------------------------------------------------
    pub(crate) async fn link(&self, m: &Member) -> Result<Send2, String> {
        if m.url == "tunnel" {
            return lock(&self.inner)
                .tunnels
                .get(&m.name)
                .filter(|t| !t.1.is_closed())
                .map(|t| t.1.clone())
                .ok_or_else(|| "no tunnel (member offline)".to_string());
        }
        if let Some((fp, s)) = lock(&self.inner).links.get(&m.name)
            && *fp == m.fp
            && !s.is_closed()
        {
            return Ok(s.clone());
        }
        if !valid_fp(&m.fp) {
            return Err("no pinned certificate for this member".into());
        }
        let (host, port) = split_url(&m.url)?;
        let cfg = tls::client_config(allow_one(&m.fp), Some(&self.identity), &[b"h2"])?;
        let io = link::dial_tls(
            &host,
            port,
            Arc::new(cfg),
            Duration::from_secs_f64(CONNECT_TIMEOUT),
        )
        .await?;
        let (send, _driver) = link::h2_client(io).await?;
        lock(&self.inner)
            .links
            .insert(m.name.clone(), (m.fp.clone(), send.clone()));
        Ok(send)
    }

    /// One request to a member over its link, with the member's token as second factor.
    pub async fn call(
        &self,
        m: &Member,
        method: hyper::Method,
        path: &str,
        body: ReqBody,
    ) -> Result<Up, String> {
        let mut send = self.link(m).await?;
        match link::call(&mut send, method, path, &m.token, body, self.read_timeout).await {
            Ok(r) => Ok(Up::Member(r)),
            Err(e) => {
                lock(&self.inner).links.remove(&m.name);
                Err(e)
            }
        }
    }

    /// Forget a member's links (it left, was re-pinned, or the connection must be redone).
    pub fn drop_links(&self, name: &str) {
        let mut i = lock(&self.inner);
        i.links.remove(name);
        i.tunnels.remove(name);
    }

    /// A member opened a tunnel: check its preamble and pinned certificate, then keep the link.
    pub async fn accept_tunnel(
        self: Arc<Self>,
        mut io: TlsStream<TcpStream>,
        peer: SocketAddr,
        fp: Option<String>,
    ) {
        // never say why a tunnel was refused: nothing here may help an attacker
        let reject = || self.guard.fail(peer.ip());
        let mut line = Vec::with_capacity(128);
        loop {
            match tokio::time::timeout(Duration::from_secs(5), io.read_u8()).await {
                Ok(Ok(b'\n')) => break,
                Ok(Ok(b)) if line.len() < 300 => line.push(b),
                _ => return reject(),
            }
        }
        let text = String::from_utf8_lossy(&line).to_string();
        let mut parts = text.split(' ');
        let (Some("BARNRAISE-TUNNEL/1"), Some(name), Some(token), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return reject();
        };
        let member = self.db.member(name).filter(|m| {
            m.url == "tunnel"
                && same(&m.token, token)
                && fp.as_deref().is_some_and(|f| same(f, &m.fp))
        });
        let Some(member) = member else {
            return reject();
        };
        let Ok((send, driver)) = link::h2_client(io).await else {
            return;
        };
        let id = {
            let mut i = lock(&self.inner);
            i.next_id += 1;
            let id = i.next_id;
            i.tunnels.insert(member.name.clone(), (id, send));
            id
        };
        self.poll(&member).await; // healthy at once, not on the next tick
        let _ = driver.await; // returns when the member's connection closes
        let mut i = lock(&self.inner);
        if i.tunnels.get(&member.name).is_some_and(|t| t.0 == id) {
            i.tunnels.remove(&member.name);
        }
        drop(i);
        self.with_state(&member.name, |s| {
            s.healthy = false;
            s.last_error = "tunnel closed".into();
        });
    }

    // ---- membership + health ----------------------------------------
    pub async fn poll(&self, m: &Member) {
        let res = async {
            let r = tokio::time::timeout(
                Duration::from_secs_f64(CONNECT_TIMEOUT),
                self.call(m, hyper::Method::GET, "/barnraise/info", link::empty()),
            )
            .await
            .map_err(|_| "no answer".to_string())??;
            if r.status() != 200 {
                return Err(format!("info returned {}", r.status()));
            }
            let b = r.bytes().await?;
            serde_json::from_slice::<Info>(&b).map_err(|e| e.to_string())
        }
        .await;
        let now = self.clock();
        self.with_state(&m.name, |s| match res {
            Ok(info) => {
                (s.info, s.healthy, s.last_error) = (info, true, String::new());
                s.last_seen = Some(now);
            }
            Err(e) => (s.healthy, s.last_error) = (false, e.chars().take(120).collect()),
        });
    }

    pub async fn poll_all(self: &Arc<Self>) {
        let members = self.db.members();
        futures_util::future::join_all(members.iter().map(|m| self.poll(m))).await;
        let names: HashSet<&str> = members.iter().map(|m| m.name.as_str()).collect();
        {
            let mut i = lock(&self.inner);
            i.state.retain(|k, _| names.contains(k.as_str()));
            i.links.retain(|k, _| names.contains(k.as_str()));
            i.tunnels.retain(|k, _| names.contains(k.as_str()));
        }
        self.shard_health().await;
        self.dispatch(); // a member that came back may have room
    }

    pub fn start(self: &Arc<Self>) {
        let t = self.clone();
        tokio::spawn(async move {
            // quarantines end and owners' idle rules change without any event: look regularly
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(200)) => t.dispatch(),
                    _ = t.stop.notified() => return,
                }
            }
        });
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
        // close every member link: tunnels end, and members see the pool go
        let mut i = lock(&self.inner);
        i.tunnels.clear();
        i.links.clear();
        drop(i);
        lock(&self.announcement).take();
        self.shard_kill();
    }

    // ---- routing -----------------------------------------------------
    pub fn candidates(
        &self,
        model: &str,
        keep_local: bool,
        exclude: &HashSet<String>,
        affinity: Option<&str>,
    ) -> (Vec<Member>, bool) {
        let sticky = affinity.and_then(|k| {
            lock(&self.affinity)
                .get(k, Instant::now())
                .map(String::from)
        });
        let members = self.db.members();
        let mut inner = lock(&self.inner);
        for m in &members {
            inner.state.entry(m.name.clone()).or_default();
        }
        let pairs: Vec<(Member, &MemberState)> = members
            .iter()
            .map(|m| (m.clone(), &inner.state[&m.name]))
            .collect();
        let (order, listed) = rank_members(
            model,
            keep_local,
            exclude,
            self.clock(),
            &pairs,
            sticky.as_deref(),
        );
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
        drop(inner);
        if let Some((alias, all_own)) = self.shard_running()
            && (all_own || !keep_local)
        {
            out.insert(alias);
        }
        out.into_iter().collect()
    }

    /// A short join code for `invite` (12 characters, 15 minutes, one use).
    pub fn issue_join_code(&self, invite: String) -> String {
        lock(&self.join_codes).issue(invite)
    }

    pub fn open_join_codes(&self) -> usize {
        lock(&self.join_codes).open_count()
    }

    pub(crate) fn push_activity(&self, mut a: Activity) {
        a.id = self.activity_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let mut q = lock(&self.activity);
        if q.len() >= 50 {
            q.pop_front();
        }
        q.push_back(a);
    }

    /// The last 50 served requests, newest first.
    pub fn recent_activity(&self) -> Vec<Activity> {
        lock(&self.activity).iter().rev().cloned().collect()
    }

    /// What a member may see of the pool: machines, models, today's totals, its own share and the
    /// activity feed. No key names, no per-key usage, no prompt text.
    pub fn overview_for(&self, member: &str) -> Value {
        let snap = self.snapshot();
        let machines: Vec<Value> = snap["members"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| {
                json!({"name": m["name"], "accepting": m["accepting"], "reason": m["reason"],
                       "in_flight": m["in_flight"], "max_concurrent": m["max_concurrent"],
                       "models": m["models"], "loaded": m["loaded"]})
            })
            .collect();
        let (mut requests, mut tokens) = (0i64, 0i64);
        for k in self.db.keys_with_usage() {
            requests += k.requests_today;
            tokens += k.tokens_today;
        }
        let mine = self
            .db
            .served_today_by_member()
            .get(member)
            .copied()
            .unwrap_or_default();
        let feed: Vec<Value> = self
            .recent_activity()
            .into_iter()
            .map(|a| json!({"id": a.id, "ts": a.ts, "machine": a.machine, "tokens": a.tokens, "ms": a.ms}))
            .collect();
        json!({"pool": snap["pool"], "machines": machines, "models": self.models(false),
               "today": {"requests": requests, "tokens": tokens},
               "mine": {"requests": mine.requests, "tokens": mine.tokens}, "activity": feed})
    }

    // ---- dashboard snapshot -----------------------------------------
    pub fn snapshot(&self) -> Value {
        let served = self.db.served_by_member();
        let members = self.db.members();
        let mut inner = lock(&self.inner);
        let tunnels: HashSet<String> = inner
            .tunnels
            .iter()
            .filter(|t| !t.1.1.is_closed())
            .map(|t| t.0.clone())
            .collect();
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
                    "max_concurrent": i.max_concurrent, "via": if m.url == "tunnel" { "tunnel" } else { "dial" },
                    "tunnel_up": tunnels.contains(&m.name),
                    "latency_ms": s.ttfb.map(|l| (l * 1000.0).round() as i64),
                    "tokens_per_s": s.tps.map(|t| (t * 10.0).round() / 10.0),
                    "served": served.get(&m.name).copied().unwrap_or_default()})
            })
            .collect();
        drop(inner);
        let (depths, total) = self.queue_view();
        let mut keys = serde_json::to_value(self.db.keys_with_usage()).unwrap_or(json!([]));
        for k in keys.as_array_mut().into_iter().flatten() {
            let d = depths.iter().find(|d| Some(d.key) == k["id"].as_i64());
            k["queued"] = json!(d.map_or(0, |d| d.depth));
            k["oldest_wait_ms"] = json!(d.map_or(0, |d| d.oldest.as_millis() as i64));
        }
        let (cap, wait) = *lock(&self.queue_cfg);
        json!({"pool": self.db.get_meta("name").unwrap_or_else(|| "pool".into()), "members": rows,
               "keys": keys, "time": now_ts(), "fingerprint": self.identity.fp,
               "shard": self.shard_status(), "standby": self.standby_view(),
               "activity": self.recent_activity(), "stats": crate::metrics::view(self),
               "queue": {"depth": total, "cap_per_key": cap, "max_wait_s": wait.as_secs(),
                         "today": self.db.queue_counts_today()}})
    }

    /// Time to first byte of a streamed answer.
    pub(crate) async fn stop_notified(&self) {
        self.stop.notified().await
    }

    pub(crate) fn observe_ttfb(&self, name: &str, t_req: Instant) {
        let dt = t_req.elapsed().as_secs_f64();
        self.with_state(name, |s| {
            s.ttfb = Some(s.ttfb.map_or(dt, |l| 0.7 * l + 0.3 * dt));
            s.hist_ttfb.observe(dt);
        });
    }

    /// Generation speed: `tokens` produced in `secs`. Short answers are too noisy to count.
    pub(crate) fn observe_tps(&self, name: &str, tokens: i64, secs: f64) {
        if tokens >= 8 && secs > 0.05 {
            let t = tokens as f64 / secs;
            self.with_state(name, |s| {
                s.tps = Some(s.tps.map_or(t, |p| 0.7 * p + 0.3 * t))
            });
        }
    }

    /// Remember which member served this conversation.
    pub(crate) fn remember(&self, affinity: Option<&str>, member: &str) {
        if let Some(k) = affinity {
            lock(&self.affinity).put(k, member, Instant::now());
        }
    }

    fn fail(&self, name: &str, why: &str) {
        let until = self.clock() + QUARANTINE;
        self.with_state(name, |s| {
            s.quarantine_until = until;
            s.errors += 1;
            s.last_error = why.chars().take(120).collect();
        });
    }
}

// ---- the queue ------------------------------------------------------------
/// A job waiting in the queue. Dropping it (the client went away) takes the job out again.
struct Waiting {
    pool: Arc<Pool>,
    id: u64,
    key: i64,
    kind: &'static str,
    since: Instant,
    rx: Option<oneshot::Receiver<Member>>,
    done: bool,
}

impl Waiting {
    fn finish(&mut self, outcome: &str) {
        self.done = true;
        self.pool.db.record_queue(
            self.key,
            self.kind,
            outcome,
            self.since.elapsed().as_millis() as i64,
        );
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        // the client disconnected while the job was queued
        if !self.pool.queue_remove(self.id)
            && let Some(Ok(m)) = self.rx.as_mut().map(|rx| rx.try_recv())
        {
            self.pool.release_reservation(&m.name); // a place had just been given to it
            self.pool.dispatch();
        }
        self.finish("cancelled");
    }
}

impl Pool {
    /// `cap` jobs may wait per key, each for at most `wait`. A zero `wait` turns queueing off.
    pub fn set_queue(&self, cap: usize, wait: Duration) {
        *lock(&self.queue_cfg) = (cap, wait);
    }

    fn queue_enabled(&self) -> bool {
        !lock(&self.queue_cfg).1.is_zero()
    }

    /// Pick the best member for a job and take a place on it, in one step.
    fn reserve(
        &self,
        model: &str,
        keep_local: bool,
        exclude: &HashSet<String>,
        affinity: Option<&str>,
    ) -> (Option<Member>, bool) {
        let (cands, listed) = self.candidates(model, keep_local, exclude, affinity);
        let found = cands.into_iter().next();
        if let Some(m) = &found {
            let now = self.clock();
            self.with_state(&m.name, |s| {
                s.in_flight += 1;
                s.last_used = now;
            });
        }
        (found, listed)
    }

    fn release_reservation(&self, name: &str) {
        self.with_state(name, |s| s.in_flight = s.in_flight.saturating_sub(1));
    }

    fn queue_remove(&self, id: u64) -> bool {
        let mut q = lock(&self.queue);
        let was = q.remove(id).is_some();
        self.queue_len.store(q.len(), Ordering::SeqCst);
        was
    }

    /// Place waiting jobs on members that have room: keys take turns, oldest job first.
    pub fn dispatch(&self) {
        if self.queue_len.load(Ordering::SeqCst) == 0 {
            return;
        }
        let none = HashSet::new();
        let mut q = lock(&self.queue);
        while let Some((w, m)) = q.grant_next(|job| match job {
            Job::Chat {
                model,
                keep_local,
                affinity,
            } => {
                self.reserve(model, *keep_local, &none, affinity.as_deref())
                    .0
            }
        }) {
            if let Err(m) = w.tx.send(m) {
                self.release_reservation(&m.name); // the waiter just gave up
            }
        }
        self.queue_len.store(q.len(), Ordering::SeqCst);
    }

    /// Wait for a member to take `job`: up to the configured wait, then give up with a 503.
    async fn wait_in_queue(self: &Arc<Self>, key: &Key, job: Job) -> Result<Member, ApiError> {
        let (cap, wait) = *lock(&self.queue_cfg);
        let (kind, model) = (job.kind(), job.model().to_string());
        let since = Instant::now();
        let (id, rx) = {
            let mut q = lock(&self.queue);
            let r = q.push(key.id, job, since, cap);
            self.queue_len.store(q.len(), Ordering::SeqCst);
            r.map_err(|_| {
                ApiError::new(
                    429,
                    format!("too many queued requests for key {:?}", key.name),
                )
                .retry_after(5)
            })?
        };
        let mut w = Waiting {
            pool: self.clone(),
            id,
            key: key.id,
            kind,
            since,
            rx: Some(rx),
            done: false,
        };
        self.dispatch(); // a place may have freed up while we were queueing
        let Some(rx) = w.rx.as_mut() else {
            return Err(ApiError::new(500, "queue error"));
        };
        let deadline = tokio::time::Instant::now() + wait;
        tokio::select! {
            r = &mut *rx => {
                if let Ok(m) = r {
                    w.finish("served");
                    return Ok(m);
                }
            }
            _ = tokio::time::sleep_until(deadline) => {}
        }
        // out of time: leave the queue, unless a place was handed over in the meantime
        if !self.queue_remove(id)
            && let Some(Ok(m)) = w.rx.as_mut().map(|rx| rx.try_recv())
        {
            w.finish("served");
            return Ok(m);
        }
        w.finish("expired");
        Err(ApiError::new(
            503,
            format!(
                "no member became free for {model:?} within {}s",
                wait.as_secs()
            ),
        )
        .retry_after(5))
    }

    /// Per-key queue depth and oldest wait, for the dashboard.
    pub fn queue_depth(&self) -> usize {
        self.queue_len.load(Ordering::Relaxed)
    }

    fn queue_view(&self) -> (Vec<crate::queue::KeyDepth>, usize) {
        let q = lock(&self.queue);
        (q.snapshot(Instant::now()), q.len())
    }
}

/// Server hooks: refuse locked-out addresses early, count TLS failures, take over tunnels.
pub struct PoolGate(pub Arc<Pool>);

impl Gate for PoolGate {
    fn locked(&self, ip: std::net::IpAddr) -> bool {
        self.0.guard.is_locked(ip)
    }
    fn tls_failed(&self, ip: std::net::IpAddr) {
        self.0.guard.fail(ip);
    }
    fn tunnel(&self, io: TlsStream<TcpStream>, peer: SocketAddr, peer_fp: Option<String>) {
        tokio::spawn(self.0.clone().accept_tunnel(io, peer, peer_fp));
    }
}

/// TLS for the pool's API port. A client certificate is optional (ordinary API clients have
/// none) but, if offered, must belong to a registered member. Members use it to open tunnels.
pub fn api_tls(pool: &Arc<Pool>) -> Result<Arc<rustls::ServerConfig>, String> {
    let db = pool.db.clone();
    let allow: tls::Allow = Arc::new(move |fp| db.has_member_fp(fp) || db.is_standby(fp));
    Ok(Arc::new(tls::server_config(
        &pool.identity,
        tls::ClientAuth::Optional(allow),
        &[b"h2", b"http/1.1", tls::TUNNEL_ALPN],
    )?))
}

/// Frees a member's in-flight slot on drop (`None` = the pool's own shard).
struct MemberSlot {
    pool: Arc<Pool>,
    name: Option<String>,
}
impl Drop for MemberSlot {
    fn drop(&mut self) {
        match &self.name {
            Some(n) => self.pool.with_state(n, |s| {
                s.in_flight = s.in_flight.saturating_sub(1);
                // The member's last report still counts this request until the next poll (up to
                // 3 s). Dropping it here keeps a finished request from making the member look
                // half-busy, which would turn sticky routing off for a conversation's next turn.
                s.info.in_flight = s.info.in_flight.saturating_sub(1);
            }),
            None => self.pool.shard_release(),
        }
        self.pool.dispatch(); // a place just freed up: let the next waiting job have it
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
        .route("/pool/replicate", get(replicate))
        .route("/pool/overview", get(overview))
        .route("/pool/join-code", post(join_code))
        .route("/metrics", get(metrics))
        .route(CHAT, post(chat))
        .fallback(|| async { ApiError::new(404, "not found") })
        .layer(axum::middleware::from_fn_with_state(pool.clone(), guard_mw))
        .with_state(pool)
}

/// Per-address rate limit and lockout. Failed authentications (401, refused registrations)
/// count towards the lockout.
async fn guard_mw(
    State(p): S,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let ip = addr.ip();
    if p.guard.check(ip) != Verdict::Ok {
        return Response::builder()
            .status(429)
            .header("content-type", "application/json")
            .header("retry-after", "60")
            .body(Body::from(
                json!({"error": {"message": "too many requests"}}).to_string(),
            ))
            .unwrap_or_default();
    }
    let register = req.uri().path().starts_with("/pool/");
    let resp = next.run(req).await;
    let st = resp.status().as_u16();
    if st == 401 || (register && st == 403) {
        p.guard.fail(ip);
    }
    resp
}

fn unauthorized() -> ApiError {
    ApiError::new(401, "unauthorized")
}

fn key_of(p: &Pool, h: &HeaderMap) -> Result<Key, ApiError> {
    let b = bearer(h);
    (!b.is_empty())
        .then(|| p.db.key_by_secret(&b))
        .flatten()
        .ok_or_else(unauthorized)
}

fn keep_local(key: &Key, h: &HeaderMap) -> bool {
    key.keep_local || header(h, "x-barnraise-keep-local") == "1"
}

async fn models(State(p): S, h: HeaderMap) -> ApiResult {
    p.standby_gate()?;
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
    let get = |k: &str| d.get(k).and_then(Value::as_str);
    let (Some(name), Some(url), Some(token), Some(fp)) =
        (get("name"), get("url"), get("token"), get("fp"))
    else {
        return Err(ApiError::new(400, "need name, url, token, fp"));
    };
    if !valid_name(name) || !(16..=200).contains(&token.chars().count()) || !valid_fp(fp) {
        return Err(ApiError::new(400, "need name, url, token, fp"));
    }
    if url != "tunnel" && (!url.starts_with("https://") || split_url(url).is_err()) {
        return Err(ApiError::new(400, "url must be https (or \"tunnel\")"));
    }
    let db = &p.db;
    let refuse = || ApiError::new(403, "registration refused");
    let invite = get("invite");
    let own = match db.member(name) {
        // same machine again: a new address is fine, a new certificate needs a fresh invite
        Some(ex) if same(&ex.token, token) => {
            if ex.fp != fp {
                invite
                    .and_then(|i| db.consume_invite(i))
                    .ok_or_else(refuse)?;
                p.drop_links(name);
            }
            ex.own
        }
        Some(_) => return Err(refuse()),
        None => invite
            .and_then(|i| db.consume_invite(i))
            .ok_or_else(refuse)?,
    };
    let m = Member {
        name: name.into(),
        url: url.into(),
        token: token.into(),
        own,
        fp: fp.into(),
    };
    db.upsert_member(&m)
        .map_err(|e| ApiError::new(500, e.to_string()))?;
    if url != "tunnel" {
        p.poll(&m).await;
    }
    Ok(json_response(
        200,
        &json!({"ok": true, "pool": db.get_meta("name").unwrap_or_else(|| "pool".into())}),
    ))
}

/// What an approved standby fetches: members and pins, hashed keys and quotas, ledger tail.
async fn replicate(
    State(p): S,
    axum::Extension(serve::PeerFp(fp)): axum::Extension<serve::PeerFp>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> ApiResult {
    if !fp.as_deref().is_some_and(|f| p.db.is_standby(f)) {
        return Err(ApiError::new(403, "registration refused"));
    }
    let after = q.get("after").and_then(|a| a.parse().ok()).unwrap_or(0);
    let rep = p.db.export_replica(after, 5000);
    Ok(json_response(
        200,
        &serde_json::to_value(rep).unwrap_or_default(),
    ))
}

/// Short-code join: the member proves it knows an open code (bound to this pool's certificate)
/// and gets the long invite back with a tag only the code's holder can make.
/// Prometheus text for the operator. Needs the admin token or the read-only metrics token.
async fn metrics(State(p): S, h: HeaderMap) -> ApiResult {
    let b = bearer(&h);
    let ok = |t: &Mutex<String>| {
        let t = lock(t);
        !t.is_empty() && same(&t, &b)
    };
    if b.is_empty() || !(ok(&p.admin_token) || ok(&p.metrics_token)) {
        return Err(unauthorized());
    }
    Ok(Response::builder()
        .status(200)
        .header("content-type", "text/plain; version=0.0.4; charset=utf-8")
        .header("cache-control", "no-store")
        .body(Body::from(crate::metrics::render(&p)))
        .unwrap_or_default())
}

async fn join_code(State(p): S, req: Request) -> ApiResult {
    let (parts, body) = req.into_parts();
    let d = read_json(&parts.headers, body, 1024).await?;
    let (nonce, mac) = (
        d["nonce"].as_str().unwrap_or(""),
        d["mac"].as_str().unwrap_or(""),
    );
    if nonce.len() > 100 || mac.len() != 64 {
        return Err(ApiError::new(400, "bad request"));
    }
    let r = lock(&p.join_codes).redeem(nonce, mac, &p.identity.fp);
    match r {
        Some(r) => Ok(json_response(
            200,
            &json!({"nonce": r.nonce, "invite": r.invite, "tag": r.tag}),
        )),
        None => Err(ApiError::new(403, "registration refused")),
    }
}

/// A member's read-only view of the pool. Needs the member's pinned certificate *and* its token.
async fn overview(
    State(p): S,
    axum::Extension(serve::PeerFp(fp)): axum::Extension<serve::PeerFp>,
    h: HeaderMap,
) -> ApiResult {
    let name = header(&h, "x-barnraise-member");
    let ok = p.db.member(name).is_some_and(|m| {
        same(&m.token, &bearer(&h))
            && fp
                .as_deref()
                .is_some_and(|f| !m.fp.is_empty() && same(f, &m.fp))
    });
    if !ok {
        return Err(ApiError::new(403, "registration refused"));
    }
    Ok(json_response(200, &p.overview_for(name)))
}

async fn leave(State(p): S, req: Request) -> ApiResult {
    let (parts, body) = req.into_parts();
    let d = read_json(&parts.headers, body, 4096).await?;
    let name = d.get("name").and_then(Value::as_str).unwrap_or("");
    match p.db.member(name) {
        Some(m) if same(&m.token, &bearer(&parts.headers)) => {
            p.db.remove_member(&m.name);
            p.drop_links(&m.name);
            p.with_state(&m.name, |s| s.healthy = false);
            Ok(json_response(200, &json!({"ok": true})))
        }
        _ => Err(unauthorized()),
    }
}

async fn chat(State(p): S, req: Request) -> ApiResult {
    p.standby_gate()?;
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
    let session: String = header(&parts.headers, "x-barnraise-session")
        .chars()
        .take(200)
        .collect();
    let affinity = crate::affinity::key(&model, &req, Some(&session));
    let ctx = Ctx {
        affinity,
        key,
        model,
        stream,
        client_wants_usage,
        t0: Instant::now(),
        body,
    };
    route(&p, ctx, keep, kslot).await
}

pub(crate) struct Ctx {
    pub affinity: Option<String>,
    pub key: Key,
    pub model: String,
    pub stream: bool,
    pub client_wants_usage: bool,
    pub t0: Instant,
    pub body: Bytes,
}

/// Where one attempt goes.
pub(crate) enum Target {
    Member(Member),
    /// The pool's own `llama-server` for a sharded model, on this loopback port.
    Shard {
        alias: String,
        port: u16,
    },
}

impl Target {
    fn name(&self) -> String {
        match self {
            Target::Member(m) => m.name.clone(),
            Target::Shard { alias, .. } => format!("shard:{alias}"),
        }
    }
}

async fn route(p: &Arc<Pool>, ctx: Ctx, keep_local: bool, kslot: KeySlot) -> ApiResult {
    let model = ctx.model.clone();
    let mut kslot = Some(kslot);
    // a sharded model is served by its shard or not at all: no silent fallback
    if let Some(res) = p.shard_target(&model, keep_local) {
        let (alias, port) = res.map_err(|e| ApiError::new(503, e))?;
        return match attempt(p, Target::Shard { alias, port }, None, &ctx, 1, &mut kslot).await {
            Some(r) => Ok(r),
            None => Err(
                ApiError::new(503, format!("the shard for {model:?} failed to answer"))
                    .retry_after(5),
            ),
        };
    }
    let mut tried: HashSet<String> = HashSet::new();
    loop {
        let (found, listed) = p.reserve(&model, keep_local, &tried, ctx.affinity.as_deref());
        let m = match found {
            Some(m) => m,
            // everyone who could serve this is busy: the job waits for a place instead of failing
            None if tried.is_empty() && listed && p.queue_enabled() => {
                p.wait_in_queue(
                    &ctx.key,
                    Job::Chat {
                        model: model.clone(),
                        keep_local,
                        affinity: ctx.affinity.clone(),
                    },
                )
                .await?
            }
            None => {
                return Err(if !tried.is_empty() {
                    ApiError::new(503, format!("all members for {model:?} failed or are busy"))
                        .retry_after(5)
                } else if !listed {
                    let w = if keep_local {
                        " among your own machines"
                    } else {
                        ""
                    };
                    ApiError::new(404, format!("no member shares model {model:?}{w}"))
                } else {
                    ApiError::new(503, format!("no member available for {model:?} right now"))
                        .retry_after(5)
                });
            }
        };
        let slot = MemberSlot {
            pool: p.clone(),
            name: Some(m.name.clone()),
        };
        tried.insert(m.name.clone());
        if let Some(resp) = attempt(
            p,
            Target::Member(m),
            Some(slot),
            &ctx,
            tried.len(),
            &mut kslot,
        )
        .await
        {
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
    if status == 200 {
        let secs = ctx.t0.elapsed().as_secs_f64();
        p.with_state(member, |s| s.hist_dur.observe(secs));
        p.push_activity(Activity {
            id: 0,
            ts: now_ts(),
            key: ctx.key.name.clone(),
            machine: member.to_string(),
            model: ctx.model.clone(),
            tokens: prompt + completion,
            ms: ctx.t0.elapsed().as_millis() as i64,
        });
    }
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

/// Try one target. `Some` when the client got a response (success or relayed client error).
async fn attempt(
    p: &Arc<Pool>,
    target: Target,
    member_slot: Option<MemberSlot>,
    ctx: &Ctx,
    attempt: usize,
    kslot: &mut Option<KeySlot>,
) -> Option<Response> {
    let name = target.name();
    let mut slot = match &target {
        Target::Member(_) => member_slot,
        Target::Shard { .. } => {
            if !p.shard_acquire() {
                return None;
            }
            Some(MemberSlot {
                pool: p.clone(),
                name: None,
            })
        }
    };
    let t_req = Instant::now();
    let fail = |why: String| {
        if matches!(target, Target::Member(_)) {
            p.fail(&name, &why);
        }
        None
    };
    let hdr = [
        ("x-barnraise-member", name.clone()),
        ("x-barnraise-attempts", attempt.to_string()),
    ];
    let sent = match &target {
        Target::Member(m) => {
            p.call(m, hyper::Method::POST, CHAT, link::full(ctx.body.clone()))
                .await
        }
        Target::Shard { port, .. } => {
            let c = http_client(CONNECT_TIMEOUT, p.read_timeout.as_secs_f64());
            c.post(format!("http://127.0.0.1:{port}{CHAT}"))
                .header("content-type", "application/json")
                .body(ctx.body.clone())
                .send()
                .await
                .map(Up::Local)
                .map_err(|e| e.to_string())
        }
    };
    let r = match sent {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    let status = r.status();
    if matches!(status, 401 | 403 | 429) || status >= 500 {
        return fail(format!("member answered {status}"));
    }
    if !ctx.stream || status != 200 {
        let data = match r.bytes().await {
            Ok(d) => d,
            Err(e) => return fail(e),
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
                &name,
                get("prompt_tokens"),
                get("completion_tokens"),
                200,
                u.is_none(),
            );
            if matches!(target, Target::Member(_)) {
                p.observe_tps(
                    &name,
                    get("completion_tokens"),
                    t_req.elapsed().as_secs_f64(),
                );
                p.remember(ctx.affinity.as_deref(), &name);
            }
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
    let mut lines = Lines::new(r.stream());
    match lines.next().await {
        Some(Ok(first)) => {
            if matches!(target, Target::Member(_)) {
                p.observe_ttfb(&name, t_req);
                p.remember(ctx.affinity.as_deref(), &name);
            }
            let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
            let relay_ctx = Ctx {
                affinity: None,
                key: ctx.key.clone(),
                model: ctx.model.clone(),
                stream: true,
                client_wants_usage: ctx.client_wants_usage,
                t0: ctx.t0,
                body: Bytes::new(),
            };
            let (p, kslot) = (p.clone(), kslot.take());
            let relay_name = name.clone();
            let member = matches!(target, Target::Member(_));
            tokio::spawn(async move {
                relay(
                    &p,
                    &relay_name,
                    member,
                    relay_ctx,
                    first,
                    lines,
                    tx,
                    slot,
                    kslot,
                )
                .await;
            });
            let h = [
                hdr[0].clone(),
                hdr[1].clone(),
                ("cache-control", "no-cache".into()),
            ];
            Some(respond(
                200,
                "text/event-stream",
                &h,
                Body::from_stream(ReceiverStream::new(rx)),
                None,
            ))
        }
        Some(Err(e)) => fail(e),
        None => fail("empty stream".into()),
    }
}

/// Relay the rest of an SSE stream to the client, line by line, and write the ledger row.
#[allow(clippy::too_many_arguments)]
async fn relay(
    p: &Arc<Pool>,
    name: &str,
    is_member: bool,
    ctx: Ctx,
    first: Bytes,
    mut lines: Lines,
    tx: mpsc::Sender<Result<Bytes, std::io::Error>>,
    mut slot: Option<MemberSlot>,
    _kslot: Option<KeySlot>,
) {
    let mut acc = Acc::default();
    let t_first = Instant::now();
    let (mut skip_blank, mut client_gone) = (false, false);
    let mut line = Some(Ok(first));
    while let Some(Ok(l)) = line {
        let (drop, skip) = scan_sse(&l, &mut acc, skip_blank, ctx.client_wants_usage);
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
        ledger(p, &ctx, name, acc.prompt, tokens, 499, !acc.usage);
        return;
    }
    if !acc.done {
        // member died mid-stream: nothing sane to resume, so say so honestly
        if is_member {
            p.fail(name, "stream ended without [DONE]");
        }
        let err = json!({"error": {"message": format!("member {name} failed mid-stream"), "type": "member_failed"}});
        let _ = tx.send(Ok(Bytes::from(format!("data: {err}\n\n")))).await;
        ledger(p, &ctx, name, acc.prompt, tokens, 502, !acc.usage);
        return;
    }
    if is_member {
        p.observe_tps(name, tokens, t_first.elapsed().as_secs_f64());
    }
    ledger(p, &ctx, name, acc.prompt, tokens, 200, !acc.usage);
}

/// Splits an upstream byte stream into lines (each keeps its trailing newline).
struct Lines {
    up: BoxStream<'static, Result<Bytes, String>>,
    buf: BytesMut,
    ended: bool,
}

impl Lines {
    fn new(up: BoxStream<'static, Result<Bytes, String>>) -> Self {
        Lines {
            up,
            buf: BytesMut::new(),
            ended: false,
        }
    }

    async fn next(&mut self) -> Option<Result<Bytes, String>> {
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

/// Start the pool's API server. `plain` serves HTTP (loopback only, checked by the caller).
pub fn serve_api(
    pool: &Arc<Pool>,
    listener: tokio::net::TcpListener,
    plain: bool,
    opts: serve::Opts,
) -> Result<serve::Server, String> {
    let tls = if plain { None } else { Some(api_tls(pool)?) };
    Ok(serve::serve(
        listener,
        tls,
        router(pool.clone()),
        Arc::new(PoolGate(pool.clone())),
        opts,
    ))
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
            fp: String::new(),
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
        rank_sticky(members, keep, exclude, None)
    }

    fn rank_sticky(
        members: &[(Member, MemberState)],
        keep: bool,
        exclude: &[&str],
        sticky: Option<&str>,
    ) -> (Vec<String>, bool) {
        let refs: Vec<(Member, &MemberState)> =
            members.iter().map(|(m, s)| (m.clone(), s)).collect();
        let ex: HashSet<String> = exclude.iter().map(|s| s.to_string()).collect();
        let (o, l) = rank_members("m1", keep, &ex, 100.0, &refs, sticky);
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
        slow.ttfb = Some(1.0);
        slow.last_used = 0.0;
        let mut fast = st(&["m1"], &["m1"], 2, 0);
        fast.ttfb = Some(0.1);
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
        a.ttfb = Some(0.030);
        let mut b = st(&["m1"], &["m1"], 2, 0);
        b.ttfb = Some(0.010);
        b.last_used = 9.0;
        assert_eq!(
            rank(&[(m("a", false), a), (m("b", false), b)], false, &[]).0,
            ["a", "b"],
            "3x but only 20 ms apart is noise"
        );
    }

    #[test]
    fn the_conversations_member_goes_first_unless_it_is_getting_busy() {
        let mut a = st(&["m1"], &["m1"], 4, 0);
        a.last_used = 9.0; // least preferred by the plain rule
        let b = st(&["m1"], &["m1"], 4, 0);
        let ms = [(m("a", false), a), (m("b", false), b)];
        assert_eq!(rank(&ms, false, &[]).0, ["b", "a"]);
        assert_eq!(
            rank_sticky(&ms, false, &[], Some("a")).0,
            ["a", "b"],
            "same conversation, same machine"
        );
        // at half its capacity the sticky member stops being preferred
        let mut busy = st(&["m1"], &["m1"], 4, 2);
        busy.last_used = 9.0;
        let ms = [
            (m("a", false), busy),
            (m("b", false), st(&["m1"], &["m1"], 4, 0)),
        ];
        assert_eq!(rank_sticky(&ms, false, &[], Some("a")).0, ["b", "a"]);
        // a sticky member that cannot serve (down, excluded, wrong model) is simply skipped
        let ms = [
            (m("a", false), st(&["m1"], &[], 4, 0)),
            (m("b", false), st(&["m1"], &[], 4, 0)),
        ];
        assert_eq!(rank_sticky(&ms, false, &["a"], Some("a")).0, ["b"]);
        assert_eq!(rank_sticky(&ms, false, &[], Some("gone")).0.len(), 2);
    }

    #[test]
    fn a_faster_member_wins_when_loads_are_equal() {
        let mut slow = st(&["m1"], &["m1"], 2, 0);
        (slow.ttfb, slow.tps) = (Some(0.2), Some(8.0));
        slow.last_used = 0.0; // would win the tie on its own
        let mut fast = st(&["m1"], &["m1"], 2, 0);
        (fast.ttfb, fast.tps) = (Some(0.2), Some(60.0));
        fast.last_used = 9.0;
        let ms = [(m("slow", false), slow), (m("fast", false), fast)];
        assert_eq!(rank(&ms, false, &[]).0, ["fast", "slow"]);
        // load still comes first: a busy fast member loses to an idle slow one
        let mut busy_fast = st(&["m1"], &["m1"], 2, 1);
        (busy_fast.ttfb, busy_fast.tps) = (Some(0.2), Some(60.0));
        let mut idle_slow = st(&["m1"], &["m1"], 2, 0);
        (idle_slow.ttfb, idle_slow.tps) = (Some(0.2), Some(8.0));
        let ms = [(m("fast", false), busy_fast), (m("slow", false), idle_slow)];
        assert_eq!(rank(&ms, false, &[]).0, ["slow", "fast"]);
    }

    #[test]
    fn speed_penalty_ignores_noise_and_unmeasured_members() {
        assert_eq!(speed_penalty(None, Some(1.0)), 0.0);
        assert_eq!(speed_penalty(Some(1.0), None), 0.0);
        assert_eq!(speed_penalty(Some(0.04), Some(0.01)), 0.0);
        assert_eq!(speed_penalty(Some(10.0), Some(1.0)), 2.5, "capped");
        assert!((speed_penalty(Some(1.5), Some(1.0)) - 1.25).abs() < 1e-9);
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
