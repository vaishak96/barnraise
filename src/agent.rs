//! Member agent: enforces the owner's rules in front of a local Ollama / llama.cpp backend.
//!
//! Two ways to be reachable: `tunnel` (default) dials OUT to the pool and keeps one mutual-TLS
//! HTTP/2 connection open, so the machine needs no open port; `listen` serves mutual TLS on a
//! LAN address and the pool dials in. Either way only the pool's pinned certificate gets in.

use crate::backend::Backend;
use crate::discover;
use crate::idle::{idle_seconds, in_schedule};
use crate::shard::AgentShard;
use crate::tls::{self, Identity, TUNNEL_ALPN, allow_one};
use crate::tune::{self, Mode};
use crate::tuner::{Env, OllamaPs, Tuner};
use crate::util::*;
use crate::{link, serve};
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
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;
use tokio_stream::wrappers::ReceiverStream;

/// State of the model download the pool asked for (`GET /barnraise/pull`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PullStatus {
    pub model: String,
    /// "idle", "pulling", "done" or "failed"
    pub state: String,
    pub completed: u64,
    pub total: u64,
    pub error: Option<String>,
}

impl Default for PullStatus {
    fn default() -> Self {
        Self {
            model: String::new(),
            state: "idle".into(),
            completed: 0,
            total: 0,
            error: None,
        }
    }
}

/// Model names the agent will hand to the backend: `[A-Za-z0-9._:/-]{1,128}`.
pub fn valid_model_name(n: &str) -> bool {
    (1..=128).contains(&n.len())
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
}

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
fn yes() -> bool {
    true
}
fn default_failover() -> u64 {
    15
}
fn default_mode() -> String {
    "listen".into()
}

/// `agent.json`: same keys and meaning as the Python implementation, plus the TLS and shard fields.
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
    /// SHA-256 of the pool's certificate, from the invite: the only certificate this agent
    /// will talk to, as a server or as a tunnel peer.
    #[serde(default)]
    pub pool_fp: String,
    /// "tunnel": dial out to the pool, no open port. "listen": the pool dials this agent.
    #[serde(default = "default_mode")]
    pub mode: String,
    /// The owner opted in to take part in a sharded model (`--allow-shard`).
    #[serde(default)]
    pub allow_shard: bool,
    /// Most memory (MB) this machine offers to a shard (`--shard-mem`).
    #[serde(default)]
    pub shard_mem: Option<u64>,
    /// Path of llama.cpp's `rpc-server` (default: found on PATH).
    #[serde(default)]
    pub rpc_bin: Option<String>,
    /// Use an `rpc-server` the owner already runs on this loopback port instead of starting one.
    #[serde(default)]
    pub rpc_port: Option<u16>,
    /// A warm standby pool (from the invite): addresses and certificate fingerprint.
    #[serde(default)]
    pub backup_urls: Vec<String>,
    #[serde(default)]
    pub backup_fp: String,
    /// Seconds the primary pool must stay unreachable before this machine moves to the standby.
    #[serde(default = "default_failover")]
    pub failover_after: u64,
    /// Tell the pool this machine's cores, memory, graphics and power state (best effort).
    #[serde(default = "yes")]
    pub share_profile: bool,
    /// The owner lets the pool download models here. Off when the config predates the setting.
    #[serde(default)]
    pub allow_pull: bool,
    /// Which hardware facts are told to the pool; `share_profile = false` overrides all of them.
    #[serde(default)]
    pub share: Share,
    /// The machine tuner (spec 16): Off, Suggest or Auto. Configs that predate it read as Suggest.
    #[serde(default)]
    pub tuner_mode: Mode,
    /// Advice the owner hid with "Not now": id -> when it may show again (seconds since the epoch).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub tuner_hidden: HashMap<String, f64>,
}

/// One switch per shared hardware fact; all on unless the owner turns one off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Share {
    pub cores: bool,
    pub chip: bool,
    pub memory: bool,
    pub free_memory: bool,
    pub gpu: bool,
    pub power: bool,
    pub disk: bool,
}

impl Default for Share {
    fn default() -> Self {
        Self {
            cores: true,
            chip: true,
            memory: true,
            free_memory: true,
            gpu: true,
            power: true,
            disk: true,
        }
    }
}

/// Exactly what this machine tells the pool about its hardware (`None` when the owner said no).
pub fn shared_profile(cfg: &AgentCfg) -> Option<crate::profile::Profile> {
    cfg.share_profile
        .then(|| shared_profile_of(cfg, crate::profile::current()))
        .flatten()
}

/// The one place a fact is masked: every fact whose switch is off becomes `None`.
pub fn shared_profile_of(
    cfg: &AgentCfg,
    mut p: crate::profile::Profile,
) -> Option<crate::profile::Profile> {
    if !cfg.share_profile {
        return None;
    }
    let sh = cfg.share;
    if !sh.cores {
        p.cpu_cores = None;
    }
    if !sh.chip {
        p.chip = None;
    }
    if !sh.memory {
        p.ram_gb = None;
    }
    if !sh.free_memory {
        p.free_gb = None;
    }
    if !sh.gpu {
        (p.gpu, p.vram_gb, p.unified_memory) = (None, None, None);
    }
    if !sh.power {
        (p.on_ac, p.battery_pct) = (None, None);
    }
    if !sh.disk {
        p.free_disk_gb = None;
    }
    Some(p)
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
    pub backend: Arc<Backend>,
    pub identity: Identity,
    /// The machine tuner: what it learned from this machine's requests and what it did.
    pub tuner: Tuner<OllamaPs>,
    /// What the pool would like: kept by (model, kind), each valid for at most a minute.
    hints: Mutex<Vec<tune::Hint>>,
    in_flight: Mutex<usize>,
    pub registered: AtomicBool,
    pub tunnel_up: AtomicBool,
    pub tunnel_error: Mutex<String>,
    /// Since when the primary pool has been unreachable (our own probe), if it is.
    pub primary_down: Mutex<Option<Instant>>,
    pub on_backup: AtomicBool,
    move_back: Notify,
    pub register_error: Mutex<String>,
    stop: Notify,
    stopped: AtomicBool,
    pub announcement: Mutex<Option<discover::Announcement>>,
    pub shard: AgentShard,
    /// (start of today, requests, tokens) served by this machine; tokens only when the backend reports them.
    served: Mutex<(f64, u64, u64)>,
    /// The last 50 requests this machine served: (id, time, tokens, ms). Never any text.
    recent: Mutex<std::collections::VecDeque<(u64, f64, u64, u64)>>,
    /// The one download this machine may run at a time, and the means to stop it.
    pull: Mutex<(PullStatus, Option<tokio::task::AbortHandle>)>,
}

struct Catalogue {
    names: Vec<String>,
    sizes: HashMap<String, u64>,
    shapes: HashMap<String, crate::fit::KvShape>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Agent {
    pub fn new(
        cfg: AgentCfg,
        identity: Identity,
        save: SaveFn,
        idle_fn: IdleFn,
        now_fn: NowFn,
    ) -> Result<Arc<Self>, String> {
        let read = cfg.timeout.unwrap_or(600.0);
        let backend = Arc::new(Backend::new(
            &cfg.backend_url,
            &cfg.backend_kind,
            cfg.backend_key.clone(),
            http_client(5.0, read),
        )?);
        Ok(Arc::new(Agent {
            registered: AtomicBool::new(cfg.registered),
            cfg: Mutex::new(cfg),
            save,
            idle_fn,
            now_fn,
            tuner: Tuner::new(OllamaPs(backend.clone())),
            hints: Mutex::default(),
            backend,
            identity,
            in_flight: Mutex::new(0),
            tunnel_up: AtomicBool::new(false),
            tunnel_error: Mutex::new(String::new()),
            primary_down: Mutex::new(None),
            on_backup: AtomicBool::new(false),
            move_back: Notify::new(),
            register_error: Mutex::new(String::new()),
            stop: Notify::new(),
            stopped: AtomicBool::new(false),
            announcement: Mutex::new(None),
            shard: AgentShard::default(),
            served: Mutex::new((0.0, 0, 0)),
            recent: Mutex::new(std::collections::VecDeque::new()),
            pull: Mutex::default(),
        }))
    }

    /// Real idle source, wall clock, persists to `agent.json`.
    pub fn standard(cfg: AgentCfg, identity: Identity) -> Result<Arc<Self>, String> {
        let path = agent_file();
        Self::new(
            cfg,
            identity,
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

    /// (requests, tokens) this machine served today.
    pub fn served_today(&self) -> (u64, u64) {
        let g = lock(&self.served);
        if g.0 == crate::db::day_start(now_ts()) {
            (g.1, g.2)
        } else {
            (0, 0)
        }
    }

    /// Newest first: `{id, ts, tokens, ms}`.
    pub fn recent_requests(&self) -> Vec<Value> {
        lock(&self.recent)
            .iter()
            .rev()
            .map(|(id, ts, tokens, ms)| json!({"id": id, "ts": ts, "tokens": tokens, "ms": ms}))
            .collect()
    }

    fn count_served(&self, tokens: u64, ms: u64) {
        {
            let mut q = lock(&self.recent);
            let id = q.back().map_or(1, |r| r.0 + 1);
            if q.len() >= 50 {
                q.pop_front();
            }
            q.push_back((id, now_ts(), tokens, ms));
        }
        let today = crate::db::day_start(now_ts());
        let mut g = lock(&self.served);
        if g.0 != today {
            *g = (today, 0, 0);
        }
        g.1 += 1;
        g.2 += tokens;
    }

    /// The parallel limit in force: the tuner's in Auto, never above the owner ceiling; else the ceiling.
    pub fn limit(&self) -> usize {
        let ceiling = lock(&self.cfg).max_concurrent;
        match self.tuner_mode() {
            Mode::Auto => self.tuner.limit(ceiling),
            _ => ceiling,
        }
    }

    pub fn in_flight(&self) -> usize {
        *lock(&self.in_flight)
    }

    // ---- rules -------------------------------------------------------
    /// (accepting, reason). Idle-only fails closed when idle time is unknown.
    pub fn evaluate(&self) -> (bool, String) {
        match self.blocked() {
            None => (true, "ok".into()),
            Some(b) => (false, b.reason().into()),
        }
    }

    /// The first owner rule that stops this machine from taking requests.
    fn blocked(&self) -> Option<Block> {
        let c = lock(&self.cfg);
        if c.left {
            return Some(Block::Left);
        }
        if c.paused {
            return Some(Block::Paused);
        }
        if let Some(s) = c.schedule.as_deref().filter(|s| !s.is_empty())
            && !in_schedule(s, (self.now_fn)())
        {
            return Some(Block::Schedule);
        }
        if c.idle_only > 0 {
            match (self.idle_fn)() {
                None => return Some(Block::IdleUnknown),
                Some(i) if i < c.idle_only as f64 => return Some(Block::InUse),
                _ => {}
            }
        }
        None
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

    /// The shared models that are installed, with their sizes and cache shapes (`None` when the backend is down).
    async fn catalogue(&self) -> Option<Catalogue> {
        let i = self.backend.listing().await?;
        let sizes: HashMap<String, u64> = i
            .iter()
            .filter_map(|m| Some((m.name.clone(), m.size?)))
            .collect();
        let digests: HashMap<String, String> = i
            .iter()
            .filter_map(|m| Some((m.name.clone(), m.digest.clone()?)))
            .collect();
        let names = self.allow(i.into_iter().map(|m| m.name).collect());
        let mut shapes = HashMap::new();
        if self.backend.kind() == "ollama" {
            for n in &names {
                if let Some(d) = digests.get(n)
                    && let Some(s) = self.backend.shape(n, d).await
                {
                    shapes.insert(n.clone(), s);
                }
            }
        }
        let sizes = names
            .iter()
            .filter_map(|n| Some((n.clone(), *sizes.get(n)?)))
            .collect();
        Some(Catalogue {
            names,
            sizes,
            shapes,
        })
    }

    pub async fn info(&self) -> Value {
        let (mut ok, mut reason) = self.evaluate();
        let (models, loaded, sizes, shapes, detail) = match self.catalogue().await {
            Some(c) => {
                // what Ollama has loaded in detail is for the tuner; Off shares none of it
                let (loaded, detail) = if self.backend.kind() != "ollama" {
                    (c.names.clone(), vec![])
                } else if self.tuner_mode() == Mode::Off {
                    (self.backend.loaded(&c.names).await, vec![])
                } else {
                    let mut d = self.backend.loaded_detail().await;
                    for m in &mut d {
                        m.in_flight = self.tuner.in_flight_of(&m.name);
                    }
                    (d.iter().map(|m| m.name.clone()).collect(), d)
                };
                (c.names, loaded, c.sizes, c.shapes, detail)
            }
            None => {
                if ok {
                    (ok, reason) = (false, "backend unreachable".into());
                }
                (
                    vec![],
                    vec![],
                    Default::default(),
                    Default::default(),
                    vec![],
                )
            }
        };
        if !ok {
            self.shard.stop(); // a machine that is paused, busy or outside its schedule leaves any shard
        }
        let (limit, tuner_mode) = (self.limit(), self.tuner_mode());
        let tuner_stats =
            (tuner_mode != Mode::Off).then(|| self.tuner.stats(self.cfg().max_concurrent.max(1)));
        let c = lock(&self.cfg);
        json!({"name": c.name, "version": VERSION, "backend": self.backend.kind(), "models": models,
               "loaded": loaded, "loaded_detail": detail, "tuner_mode": tuner_mode, "tuner_stats": tuner_stats, "model_bytes": sizes, "model_shapes": shapes, "allow_pull": c.allow_pull, "pull": self.pull_status(), "in_flight": self.in_flight(), "max_concurrent": c.max_concurrent, "limit": limit,
               "accepting": ok, "reason": reason, "profile": shared_profile(&c),
               "primary_down_s": lock(&self.primary_down).map(|t| t.elapsed().as_secs_f64()),
               "shard": {"allowed": c.allow_shard, "mem_mb": c.shard_mem, "active": self.shard.active()}})
    }

    pub fn pull_status(&self) -> PullStatus {
        lock(&self.pull).0.clone()
    }

    /// Stop the running download, if any; partial files stay with the backend.
    pub fn stop_pull(&self) {
        let mut p = lock(&self.pull);
        if let Some(t) = p.1.take() {
            t.abort();
        }
        p.0 = PullStatus::default();
    }

    /// Start downloading `model` (`bytes` is its size, for the disk check) if the owner allows it.
    pub async fn start_pull(self: &Arc<Self>, model: &str, bytes: u64) -> Result<(), ApiError> {
        if !lock(&self.cfg).allow_pull {
            return Err(ApiError::new(
                403,
                "the owner has not allowed downloads on this machine",
            ));
        }
        if self.backend.detect().await != "ollama" {
            return Err(ApiError::new(
                422,
                "only an Ollama backend can download models",
            ));
        }
        if !valid_model_name(model) {
            return Err(ApiError::new(422, "bad model name"));
        }
        // free disk, read here and not from what is shared: hiding it must not switch the check off
        let need_gb = (bytes as f64 * 1.1 + 1_073_741_824.0) / 1_073_741_824.0;
        if crate::profile::current()
            .free_disk_gb
            .is_some_and(|free| free < need_gb)
        {
            return Err(ApiError::new(507, "not enough free disk space"));
        }
        let mut p = lock(&self.pull);
        if p.0.state == "pulling" {
            return Err(ApiError::new(409, "a download is already running"));
        }
        p.0 = PullStatus {
            model: model.into(),
            state: "pulling".into(),
            ..Default::default()
        };
        // allow_pull is the owner's consent: a machine with a list of its own shares what it downloads
        let added = {
            let mut c = lock(&self.cfg);
            let new = !c.models.iter().any(|m| m == "*" || m == model);
            if new {
                c.models.push(model.into());
            }
            new
        };
        if added {
            self.persist();
        }
        let (a, model) = (self.clone(), model.to_string());
        let task = tokio::spawn(async move {
            let res = a
                .backend
                .pull(&model, |completed, total| {
                    let mut p = lock(&a.pull);
                    (p.0.completed, p.0.total) = (completed, total);
                })
                .await;
            let mut p = lock(&a.pull);
            match res {
                Ok(()) => {
                    p.0.state = "done".into();
                    p.0.completed = p.0.total;
                }
                Err(e) => (p.0.state, p.0.error) = ("failed".into(), Some(e)),
            }
        });
        p.1 = Some(task.abort_handle());
        Ok(())
    }

    fn acquire(self: &Arc<Self>, model: &str) -> Result<Slot, ApiError> {
        let max = self.limit();
        let mut n = lock(&self.in_flight);
        if *n >= max {
            return Err(ApiError::new(
                503,
                "busy: member at max concurrent requests",
            ));
        }
        *n += 1;
        self.tuner.begin(model, now_ts());
        Ok(Slot {
            agent: Some(self.clone()),
            model: model.into(),
            running: *n as u32,
        })
    }

    // ---- pool links ----------------------------------------------------
    /// Pool addresses from the invite, or found by mDNS when the invite carried none.
    async fn pool_urls(&self) -> Vec<String> {
        let c = self.cfg();
        if !c.pool_urls.is_empty() {
            return c.pool_urls;
        }
        tokio::task::spawn_blocking(move || {
            discover::browse("pool", 3.0)
                .into_iter()
                .filter(|s| c.pool_name.is_empty() || s.name == c.pool_name)
                .map(|s| format!("https://{}:{}", s.host, s.port))
                .collect()
        })
        .await
        .unwrap_or_default()
    }

    /// The pool's read-only view for members (machines, models, today's totals, activity), over
    /// mutual TLS with this machine's pinned certificate and its token.
    pub async fn pool_overview(&self) -> Result<Value, String> {
        let c = self.cfg();
        let mut targets: Vec<(String, String)> = self
            .pool_urls()
            .await
            .into_iter()
            .map(|u| (u, c.pool_fp.clone()))
            .collect();
        targets.extend(
            c.backup_urls
                .iter()
                .map(|u| (u.clone(), c.backup_fp.clone())),
        );
        let mut last = "no pool address to ask".to_string();
        for (url, fp) in targets {
            if !url.starts_with("https://") || !tls::valid_fp(&fp) {
                continue;
            }
            let client = tls::pinned_reqwest_mtls(&fp, &self.identity, 3.0, 5.0)?;
            let r = client
                .get(format!("{url}/pool/overview"))
                .bearer_auth(&c.token)
                .header("x-barnraise-member", &c.name)
                .send()
                .await;
            match r {
                Ok(r) if r.status() == 200 => return r.json().await.map_err(|e| e.to_string()),
                Ok(r) => last = format!("the pool answered {}", r.status()),
                Err(e) => last = format!("cannot reach the pool: {e}"),
            }
        }
        Err(last)
    }

    /// HTTP client for one pool URL: https is pinned to the invite's fingerprint; plain http is
    /// accepted for loopback only.
    fn pool_client(&self, url: &str) -> Result<reqwest::Client, String> {
        let (host, _) = split_url(url)?;
        if url.starts_with("https://") {
            let fp = self.cfg().pool_fp;
            if !tls::valid_fp(&fp) {
                return Err("this machine has no pinned pool certificate (old invite): ask for a new invite".into());
            }
            tls::pinned_reqwest(&fp, 5.0, 5.0)
        } else if matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") {
            Ok(http_client(5.0, 5.0))
        } else {
            Err("refusing plain http to a non-loopback pool".into())
        }
    }

    pub async fn register_once(&self) -> bool {
        let c = self.cfg();
        let url = if c.mode == "tunnel" {
            "tunnel".to_string()
        } else {
            c.advertise.clone()
        };
        let mut body =
            json!({"name": c.name, "url": url, "token": c.token, "fp": self.identity.fp});
        if let Some(inv) = &c.invite_secret {
            body["invite"] = json!(inv);
        }
        for url in self.pool_urls().await {
            let Ok(client) = self.pool_client(&url) else {
                *lock(&self.register_error) =
                    "no usable pool address (need https with a pinned fingerprint)".into();
                continue;
            };
            let Ok(r) = client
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
            if matches!(status, 401 | 403 | 429) {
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

    /// Keep one outbound tunnel to the pool, reconnecting with exponential backoff and jitter.
    pub async fn tunnel_loop(self: Arc<Self>, app: Router) {
        let mut backoff = 1.0f64;
        let cap = if lock(&self.cfg).backup_urls.is_empty() {
            30.0
        } else {
            2.0
        };
        tokio::spawn(self.clone().probe_loop());
        while !self.stopped.load(Ordering::SeqCst) && !lock(&self.cfg).left {
            if !lock(&self.cfg).registered {
                // the tunnel is only accepted once the pool has pinned this machine
                let _ =
                    tokio::time::timeout(Duration::from_millis(300), self.stop.notified()).await;
                continue;
            }
            let t0 = Instant::now();
            match self.tunnel_once(&app).await {
                Ok(()) => lock(&self.tunnel_error).clear(),
                Err(e) => *lock(&self.tunnel_error) = e,
            }
            self.tunnel_up.store(false, Ordering::SeqCst);
            if t0.elapsed() > Duration::from_secs(10) {
                backoff = 1.0;
            }
            let wait = backoff_wait(backoff);
            backoff = (backoff * 2.0).min(cap);
            let _ = tokio::time::timeout(wait, self.stop.notified()).await;
        }
    }

    /// Is the primary pool answering a TLS handshake with its pinned certificate?
    async fn probe_primary(&self) -> bool {
        let c = self.cfg();
        let Ok(cfg) = tls::client_config(allow_one(&c.pool_fp), None, &[b"http/1.1"]) else {
            return false;
        };
        let cfg = Arc::new(cfg);
        for url in &c.pool_urls {
            if let Ok((host, port)) = split_url(url)
                && url.starts_with("https://")
                && link::dial_tls(&host, port, cfg.clone(), Duration::from_secs(3))
                    .await
                    .is_ok()
            {
                return true;
            }
        }
        false
    }

    /// Watch the primary pool when a standby exists: this is what decides when to fail over,
    /// when to move back, and what this machine tells the standby about the primary.
    pub async fn probe_loop(self: Arc<Self>) {
        let c = self.cfg();
        if c.backup_urls.is_empty() || !tls::valid_fp(&c.backup_fp) {
            return;
        }
        let every = Duration::from_secs((c.failover_after / 2).clamp(1, 5));
        while !self.stopped.load(Ordering::SeqCst) && !lock(&self.cfg).left {
            let up = self.probe_primary().await;
            {
                let mut d = lock(&self.primary_down);
                if up {
                    *d = None;
                } else if d.is_none() {
                    *d = Some(Instant::now());
                }
            }
            if up && self.on_backup.load(Ordering::SeqCst) {
                self.move_back.notify_waiters(); // the primary is back: return to it
            }
            let _ = tokio::time::timeout(every, self.stop.notified()).await;
        }
    }

    async fn tunnel_once(&self, app: &Router) -> Result<(), String> {
        let c = self.cfg();
        // the primary first; the standby only after the primary has been unreachable for a while
        let mut targets = vec![(self.pool_urls().await, c.pool_fp.clone(), false)];
        let down_long = lock(&self.primary_down)
            .is_some_and(|t| t.elapsed() >= Duration::from_secs(c.failover_after));
        if down_long && !c.backup_urls.is_empty() && tls::valid_fp(&c.backup_fp) {
            targets.insert(0, (c.backup_urls.clone(), c.backup_fp.clone(), true));
        }
        let mut last = "no pool address".to_string();
        for (urls, fp, is_backup) in targets {
            let cfg = Arc::new(tls::client_config(
                allow_one(&fp),
                Some(&self.identity),
                &[TUNNEL_ALPN],
            )?);
            for url in urls {
                if !url.starts_with("https://") {
                    last = "the tunnel needs an https pool address".into();
                    continue;
                }
                let (host, port) = split_url(&url)?;
                let mut io =
                    match link::dial_tls(&host, port, cfg.clone(), Duration::from_secs(5)).await {
                        Ok(io) => io,
                        Err(e) => {
                            last = e;
                            continue;
                        }
                    };
                io.write_all(format!("BARNRAISE-TUNNEL/1 {} {}\n", c.name, c.token).as_bytes())
                    .await
                    .map_err(|e| e.to_string())?;
                self.tunnel_up.store(true, Ordering::SeqCst);
                self.on_backup.store(is_backup, Ordering::SeqCst);
                tokio::select! {
                    _ = serve::serve_h2(io, app.clone()) => {}
                    _ = self.stop.notified() => {}
                    _ = self.move_back.notified(), if is_backup => {}
                }
                self.on_backup.store(false, Ordering::SeqCst);
                return Ok(());
            }
        }
        Err(last)
    }

    /// Stop serving at once (persisted) and tell the pool, best effort.
    pub async fn leave(&self) {
        lock(&self.cfg).left = true;
        self.persist();
        self.shard.stop();
        notify_pool_leave(&self.cfg()).await;
    }

    /// Change the config and keep it: used for the sharing switches on My machine. The next
    /// `info` report already reflects it.
    pub fn update_cfg(&self, f: impl FnOnce(&mut AgentCfg)) {
        f(&mut lock(&self.cfg));
        self.persist();
    }

    /// Pause or resume serving (persisted). Pausing also leaves any shard group.
    pub fn set_paused(&self, paused: bool) {
        lock(&self.cfg).paused = paused;
        self.persist();
        if paused {
            self.shard.stop();
        }
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.stop.notify_waiters();
        self.shard.stop();
        lock(&self.announcement).take();
    }
}

/// Reconnect delay: `base` seconds with +/-25% jitter.
pub fn backoff_wait(base: f64) -> Duration {
    let mut b = [0u8; 4];
    let _ = getrandom::fill(&mut b);
    let unit = f64::from(u32::from_le_bytes(b)) / (f64::from(u32::MAX) + 1.0);
    Duration::from_secs_f64(base * (0.75 + 0.5 * unit))
}

/// Why an owner rule keeps requests out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Block {
    Left,
    Paused,
    Schedule,
    IdleUnknown,
    InUse,
}

impl Block {
    fn reason(self) -> &'static str {
        match self {
            Block::Left => "left the pool",
            Block::Paused => "paused by owner",
            Block::Schedule => "outside schedule",
            Block::IdleUnknown => "idle time unknown (idle-only fails closed)",
            Block::InUse => "owner is using this machine",
        }
    }
}

/// One in-flight request; the slot is freed on drop (or earlier, when the body ends).
struct Slot {
    agent: Option<Arc<Agent>>,
    model: String,
    /// Requests running when this one started, itself included.
    running: u32,
}
impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(a) = self.agent.take() {
            let mut n = lock(&a.in_flight);
            *n = n.saturating_sub(1);
            a.tuner.end(&self.model, now_ts());
        }
    }
}

pub async fn notify_pool_leave(cfg: &AgentCfg) -> bool {
    for url in &cfg.pool_urls {
        let client = if url.starts_with("https://") && tls::valid_fp(&cfg.pool_fp) {
            tls::pinned_reqwest(&cfg.pool_fp, 3.0, 3.0)
        } else if split_url(url)
            .is_ok_and(|(h, _)| matches!(h.as_str(), "127.0.0.1" | "localhost" | "::1"))
            && url.starts_with("http://")
        {
            Ok(http_client(3.0, 3.0))
        } else {
            continue;
        };
        let Ok(client) = client else { continue };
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
        .route("/barnraise/tune", post(tune_post))
        .route(
            "/barnraise/pull",
            get(pull_get).post(pull_post).delete(pull_delete),
        )
        .route("/barnraise/control/status", get(control_status))
        .route("/barnraise/control/{act}", post(control))
        .route("/barnraise/shard/{act}", post(shard_act))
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

async fn tune_post(State(a): S, req: Request) -> ApiResult {
    let (parts, body) = req.into_parts();
    if !authed(&a, &parts.headers) {
        return Err(ApiError::new(401, "agent token required"));
    }
    let raw = read_body(&parts.headers, body, 64 * 1024).await?;
    a.take_hints(&raw)?;
    Response::builder()
        .status(204)
        .body(Body::empty())
        .map_err(|e| ApiError::new(500, e.to_string()))
}

async fn pull_get(State(a): S, h: HeaderMap) -> ApiResult {
    if !authed(&a, &h) {
        return Err(ApiError::new(401, "agent token required"));
    }
    Ok(json_response(200, &json!(a.pull_status())))
}

async fn pull_post(State(a): S, h: HeaderMap, body: Bytes) -> ApiResult {
    if !authed(&a, &h) {
        return Err(ApiError::new(401, "agent token required"));
    }
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let Some(model) = v["model"].as_str() else {
        return Err(ApiError::new(422, "model required"));
    };
    a.start_pull(model, v["bytes"].as_u64().unwrap_or(0))
        .await?;
    Ok(json_response(202, &json!(a.pull_status())))
}

async fn pull_delete(State(a): S, h: HeaderMap) -> ApiResult {
    if !authed(&a, &h) {
        return Err(ApiError::new(401, "agent token required"));
    }
    a.stop_pull();
    Ok(Response::builder()
        .status(204)
        .body(Body::empty())
        .expect("empty response"))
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
    v["mode"] = json!(lock(&a.cfg).mode.clone());
    v["tunnel_up"] = json!(a.tunnel_up.load(Ordering::SeqCst));
    v["tunnel_error"] = json!(lock(&a.tunnel_error).clone());
    v["fingerprint"] = json!(a.identity.fp);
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
            a.set_paused(act == "pause");
        }
        _ => return Err(ApiError::new(404, "unknown action")),
    }
    let mut v = a.info().await;
    v["ok"] = json!(true);
    Ok(json_response(200, &v))
}

/// Pool-side shard calls: start/stop this machine's `rpc-server`, and the byte pipe to it.
async fn shard_act(State(a): S, Path(act): Path<String>, req: Request) -> ApiResult {
    let (parts, body) = req.into_parts();
    if !authed(&a, &parts.headers) {
        return Err(ApiError::new(401, "agent token required"));
    }
    match act.as_str() {
        "stop" => {
            a.shard.stop();
            Ok(json_response(200, &json!({"ok": true})))
        }
        "start" | "rpc" => {
            let cfg = a.cfg();
            let (ok, reason) = a.evaluate();
            if !cfg.allow_shard {
                return Err(ApiError::new(
                    403,
                    "the owner has not allowed sharding on this machine",
                ));
            }
            if !ok {
                return Err(ApiError::new(503, format!("not accepting: {reason}")));
            }
            if act == "start" {
                let port = a
                    .shard
                    .start(&cfg)
                    .await
                    .map_err(|e| ApiError::new(503, e))?;
                return Ok(json_response(200, &json!({"ok": true, "port": port})));
            }
            let body = a
                .shard
                .bridge(body)
                .await
                .map_err(|e| ApiError::new(503, e))?;
            Ok(Response::builder()
                .status(200)
                .header("content-type", "application/octet-stream")
                .body(body)
                .unwrap_or_default())
        }
        _ => Err(ApiError::new(404, "unknown action")),
    }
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
    let slot = a.acquire(&model)?;
    proxy(&a, raw, slot).await
}

async fn proxy(a: &Arc<Agent>, body: Bytes, slot: Slot) -> ApiResult {
    let t0 = Instant::now();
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
    let a = a.clone();
    tokio::spawn(async move {
        let mut up = r.bytes_stream();
        let mut tail: Vec<u8> = Vec::new();
        let mut first = None;
        while let Some(chunk) = up.next().await {
            match chunk {
                Ok(c) => {
                    first.get_or_insert_with(|| t0.elapsed().as_secs_f64());
                    tail.extend_from_slice(&c);
                    if tail.len() > 2048 {
                        tail.drain(..tail.len() - 1024);
                    }
                    if tx.send(Ok(c)).await.is_err() {
                        return; // client gone: slot freed by drop
                    }
                }
                Err(e) => {
                    // backend died mid-body: abort the stream so the pool sees truncation
                    let _ = tx.send(Err(std::io::Error::other(e))).await;
                    return;
                }
            }
        }
        let tokens = tokens_in(&tail);
        a.count_served(tokens, t0.elapsed().as_millis() as u64);
        a.learn_from(
            &slot,
            tokens,
            first.unwrap_or(0.0),
            t0.elapsed().as_secs_f64(),
        );
        drop(slot); // free the slot before the last bytes reach the pool
    });
    resp.body(Body::from_stream(ReceiverStream::new(rx)))
        .map_err(|e| ApiError::new(500, e.to_string()))
}

impl Agent {
    /// What My machine shows about the tuner: mode, limit, what is loaded, advice, and what it did.
    pub fn tuner_view(&self) -> Value {
        self.tuner_view_at(now_ts())
    }

    pub fn tuner_view_at(&self, now: f64) -> Value {
        let cfg = self.cfg();
        let ollama = self.backend.kind() != "llamacpp";
        let mode = self.tuner_mode();
        let mut snap = self.tuner.snapshot();
        if mode == Mode::Off {
            // the config can change under the tuner: Off shows nothing left over
            (snap.advise, snap.loaded) = (vec![], vec![]);
        }
        let advice: Vec<Value> = snap
            .advise
            .iter()
            .filter(|a| cfg.tuner_hidden.get(&a.id).is_none_or(|until| *until <= now))
            .map(|a| json!({"id": a.id, "text": a.text, "command": a.command, "can_do": a.action.is_some()}))
            .collect();
        let loaded: Vec<Value> = snap
            .loaded
            .iter()
            .map(|m| {
                json!({"name": m.name, "size": m.size, "size_vram": m.size_vram,
                            "unloads_in_s": m.expires_at.map(|e| (e - now).max(0.0))})
            })
            .collect();
        let log: Vec<Value> = snap
            .log
            .iter()
            .map(|a| json!({"at": a.at, "text": a.text, "manual": a.manual, "model": a.model}))
            .collect();
        json!({"mode": mode, "set_mode": cfg.tuner_mode,
               "reason": (!ollama).then_some("The machine tuner works with Ollama only; this machine's backend is not Ollama."),
               "limit": self.limit(), "ceiling": cfg.max_concurrent,
               "loaded": loaded, "advice": advice, "log": log})
    }

    pub fn tuner_set_mode(&self, mode: Mode) {
        self.update_cfg(|c| c.tuner_mode = mode);
        if mode == Mode::Off {
            self.tuner.reset_off(self.cfg().max_concurrent);
        }
    }

    /// "Not now": hide this advice for 24 hours (kept in the config, so a restart keeps it hidden).
    pub fn tuner_hide(&self, id: &str, now: f64) {
        self.tuner.count_hidden(id);
        self.update_cfg(|c| {
            c.tuner_hidden.retain(|_, until| *until > now);
            c.tuner_hidden.insert(id.to_string(), now + 24.0 * 3600.0);
        });
    }

    /// "Do it": run what a card offers.
    pub async fn tuner_do(&self, id: &str, env: &Env) -> Result<(), String> {
        if self.tuner_mode() == Mode::Off {
            return Err("The machine tuner is off, so nothing is changed.".into());
        }
        self.tuner.do_advice(id, env).await
    }

    /// The pool's hints that are still valid.
    pub fn live_hints(&self, now: f64) -> Vec<tune::Hint> {
        let mut h = lock(&self.hints);
        h.retain(|x| x.until > now);
        h.clone()
    }

    /// `POST /barnraise/tune`: remember what the pool would like. Refused when the tuner is Off.
    /// A hint never lasts more than a minute and a repeated one replaces the old; the machine's own
    /// rules decide whether anything happens.
    fn take_hints(&self, body: &[u8]) -> Result<(), ApiError> {
        if self.tuner_mode() == Mode::Off {
            return Err(ApiError::new(403, "the machine tuner is off here"));
        }
        let bad = || ApiError::new(422, "hints: [{model, kind: keep_hot|release, until}]");
        let v: Value = serde_json::from_slice(body).map_err(|_| bad())?;
        let list = v["hints"].as_array().ok_or_else(bad)?;
        let (now, name) = (now_ts(), lock(&self.cfg).name.clone());
        let mut parsed = vec![];
        for h in list {
            let kind = match h["kind"].as_str() {
                Some("keep_hot") => tune::HintKind::KeepHot,
                Some("release") => tune::HintKind::Release,
                _ => return Err(bad()),
            };
            let model = h["model"]
                .as_str()
                .filter(|m| valid_model_name(m))
                .ok_or_else(bad)?;
            let until = h["until"].as_f64().ok_or_else(bad)?;
            parsed.push(tune::Hint {
                machine: name.clone(),
                model: model.into(),
                kind,
                until: until.min(now + 60.0),
            });
        }
        let mut cur = lock(&self.hints);
        cur.retain(|x| {
            x.until > now
                && !parsed
                    .iter()
                    .any(|p| p.model == x.model && p.kind == x.kind)
        });
        cur.extend(parsed);
        Ok(())
    }

    /// The owner's switches as the tuner's gate sees them.
    fn owner_state(&self) -> tune::OwnerState {
        let c = self.cfg();
        let blocked = self.blocked();
        tune::OwnerState {
            paused: matches!(blocked, Some(Block::Paused | Block::Left)),
            idle_blocked: matches!(blocked, Some(Block::IdleUnknown | Block::InUse)),
            off_schedule: blocked == Some(Block::Schedule),
            models: c.models.clone(),
            ceiling: c.max_concurrent,
        }
    }

    /// What the tuner needs to know now that it cannot find out itself.
    pub async fn tuner_env(&self) -> Env {
        let (c, now) = (self.cfg(), now_ts());
        let installed = match self.catalogue().await {
            Some(cat) => cat,
            None => Catalogue {
                names: vec![],
                sizes: HashMap::new(),
                shapes: HashMap::new(),
            },
        };
        let p = shared_profile(&c).unwrap_or_default();
        let gib = |gb: Option<f64>| gb.map(|g| (g * 1_073_741_824.0) as u64);
        let unified = p.unified_memory == Some(true);
        let discrete = p.gpu.is_some() && !unified && p.vram_gb.is_some();
        Env {
            now,
            mode: self.tuner_mode(),
            owner: self.owner_state(),
            mem: tune::MemFacts {
                total: gib(if discrete { p.vram_gb } else { p.ram_gb }),
                free: gib(p.free_gb),
                unified,
                discrete_gpu: discrete,
            },
            installed: installed
                .names
                .iter()
                .filter_map(|n| {
                    Some(tune::Installed {
                        name: n.clone(),
                        size: *installed.sizes.get(n)?,
                    })
                })
                .collect(),
            shapes: installed.shapes,
            hints: self.live_hints(now),
            os: match std::env::consts::OS {
                "macos" => tune::Os::Mac,
                "linux" => tune::Os::Linux,
                _ => tune::Os::Other,
            },
        }
    }

    /// Every few seconds: let the tuner read Ollama, decide and (in Auto) act.
    pub async fn tuner_loop(self: Arc<Self>) {
        while !self.stopped.load(Ordering::SeqCst) {
            if self.tuner_mode() == Mode::Off {
                // drop what an earlier mode left behind, without asking Ollama anything
                self.tuner.reset_off(self.cfg().max_concurrent);
            } else {
                let env = self.tuner_env().await;
                self.tuner.tick(&env).await;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                _ = self.stop.notified() => {}
            }
        }
    }

    /// The machine tuner's mode here: Ollama only; any other backend reads as Off.
    pub fn tuner_mode(&self) -> Mode {
        if self.backend.kind() == "llamacpp" {
            Mode::Off
        } else {
            lock(&self.cfg).tuner_mode
        }
    }

    /// A request answered: tell the tuner, and in Auto set how long its model stays loaded.
    /// Ollama's OpenAI-compatible route ignores `keep_alive` (checked on 0.34.0), so the value
    /// goes in one native call after the request instead of in its body.
    fn learn_from(self: &Arc<Self>, slot: &Slot, tokens: u64, ttfb: f64, secs: f64) {
        let mode = self.tuner_mode();
        if mode == Mode::Off {
            return;
        }
        let tps = if secs > ttfb {
            tokens as f64 / (secs - ttfb)
        } else {
            0.0
        };
        self.tuner.record(tune::Sample {
            model: slot.model.clone(),
            at: now_ts(),
            ctx_tokens: tokens.min(u64::from(u32::MAX)) as u32,
            ttfb,
            tps,
            in_flight: slot.running,
            // a request that shared the machine and waited for its first token was queueing
            wait_s: if slot.running > 1 { ttfb } else { 0.0 },
        });
        if mode == Mode::Auto {
            let (a, model) = (self.clone(), slot.model.clone());
            tokio::spawn(async move {
                let owner = a.owner_state();
                a.tuner
                    .set_keep_alive(&model, a.tuner_mode(), &owner, now_ts())
                    .await;
            });
        }
    }
}

/// Tokens a response reports: its last `total_tokens`, or prompt plus completion tokens
/// (0 when the backend reported none). Looks at the tail of the body only.
fn tokens_in(tail: &[u8]) -> u64 {
    let t = String::from_utf8_lossy(tail);
    let last = |key: &str| -> Option<u64> {
        let i = t.rfind(&format!("\"{key}\""))? + key.len() + 2;
        t[i..]
            .trim_start_matches([':', ' '])
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse()
            .ok()
    };
    last("total_tokens")
        .or_else(|| Some(last("prompt_tokens").unwrap_or(0) + last("completion_tokens")?))
        .unwrap_or(0)
}

/// TLS settings for an agent's listener: only the pool's (or, for local control, its own)
/// pinned certificate is accepted as a client.
pub fn listener_tls(pool_fp: &str, own: &Identity) -> Result<Arc<rustls::ServerConfig>, String> {
    listener_tls_for(&[pool_fp], own)
}

/// Same, for a primary pool and its standby: either one may dial this machine.
pub fn listener_tls_for(
    pool_fps: &[&str],
    own: &Identity,
) -> Result<Arc<rustls::ServerConfig>, String> {
    let (ps, o): (Vec<String>, String) = (
        pool_fps
            .iter()
            .filter(|p| !p.is_empty())
            .map(|p| p.to_string())
            .collect(),
        own.fp.clone(),
    );
    let allow: tls::Allow = Arc::new(move |fp| ps.iter().any(|p| same(fp, p)) | same(fp, &o));
    Ok(Arc::new(tls::server_config(
        own,
        tls::ClientAuth::Required(allow),
        &[b"h2", b"http/1.1"],
    )?))
}

/// A running agent: its state, its listener and the host and port it is bound to.
pub struct AgentRun {
    pub agent: Arc<Agent>,
    pub host: String,
    pub port: u16,
    server: serve::Server,
}

impl AgentRun {
    pub async fn stop(mut self) {
        self.agent.stop();
        self.server.stop().await;
    }
}

/// Start the agent from `agent.json` and return at once.
pub async fn start_agent(host: &str, port: u16, mdns: bool) -> Result<AgentRun, String> {
    let cfg: AgentCfg = read_json_file(&agent_file())
        .ok_or("no agent config: run `barnraise join <invite>` first")?;
    if cfg.left {
        return Err(
            "this machine has left the pool; run `barnraise join` with a new invite".into(),
        );
    }
    let identity = Identity::load_or_create(&home(), "agent", &tls::default_sans())?;
    let agent = Agent::standard(cfg.clone(), identity.clone())?;
    // a tunnel agent binds loopback only: nothing on the network can reach it
    let host = if cfg.mode == "tunnel" {
        "127.0.0.1"
    } else {
        host
    };
    let listener = tokio::net::TcpListener::bind((host, port))
        .await
        .map_err(|e| format!("cannot bind {host}:{port}: {e}"))?;
    let app = router(agent.clone());
    let server = serve::serve(
        listener,
        Some(listener_tls_for(
            &[&cfg.pool_fp, &cfg.backup_fp],
            &identity,
        )?),
        app.clone(),
        Arc::new(serve::NoGate),
        serve::Opts {
            max_conns: 64,
            ..Default::default()
        },
    );
    tokio::spawn(agent.clone().register_loop());
    tokio::spawn(agent.clone().tuner_loop());
    if cfg.mode == "tunnel" {
        tokio::spawn(agent.clone().tunnel_loop(app));
    } else {
        tokio::spawn(agent.clone().probe_loop());
    }
    if cfg.mode != "tunnel" && mdns {
        let (name, host) = (cfg.name.clone(), host.to_string());
        let ann = tokio::task::spawn_blocking(move || {
            discover::announce("agent", &name, &host, port, &[("v", VERSION)])
        })
        .await
        .ok()
        .flatten();
        *lock(&agent.announcement) = ann;
    }
    Ok(AgentRun {
        agent,
        host: host.to_string(),
        port,
        server,
    })
}

/// Run an agent until Ctrl-C.
pub async fn run_agent(host: &str, port: u16, mdns: bool) -> Result<(), String> {
    let run = start_agent(host, port, mdns).await?;
    let cfg = run.agent.cfg();
    let (host, port) = (run.host.clone(), run.port);
    let shares = if cfg.models.iter().any(|m| m == "*") {
        "all installed models".to_string()
    } else {
        cfg.models.join(", ")
    };
    println!(
        "agent {:?} ({}) on https://{host}:{port}  backend {}",
        cfg.name, cfg.mode, cfg.backend_url
    );
    println!(
        "sharing: {shares}; max concurrent {}; idle-only {}; schedule {}; shard {}",
        cfg.max_concurrent,
        if cfg.idle_only > 0 {
            cfg.idle_only.to_string()
        } else {
            "off".into()
        },
        cfg.schedule
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("off"),
        if cfg.allow_shard { "allowed" } else { "off" }
    );
    println!("certificate sha256: {}", run.agent.identity.fp);
    if cfg.mode == "tunnel" {
        println!("no port is open to the network: this agent dials out to the pool.");
    }
    println!("Reminder: the pool can read every prompt this machine serves.");
    let _ = tokio::signal::ctrl_c().await;
    run.stop().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::Profile;

    fn cfg(extra: Value) -> AgentCfg {
        let mut v = json!({"name": "m", "backend_url": "http://127.0.0.1:1", "models": ["*"],
            "token": "t", "control_token": "c", "advertise": "https://127.0.0.1:2"});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(v).unwrap()
    }

    fn full() -> Profile {
        Profile {
            cpu_cores: Some(8),
            ram_gb: Some(32.0),
            gpu: Some("Apple M2 Pro (built-in)".into()),
            vram_gb: Some(16.0),
            unified_memory: Some(true),
            on_ac: Some(true),
            battery_pct: Some(80),
            free_gb: Some(20.0),
            chip: Some("Apple M2 Pro".into()),
            free_disk_gb: Some(100.0),
        }
    }

    #[test]
    fn a_config_without_a_share_block_shares_everything() {
        assert_eq!(shared_profile_of(&cfg(json!({})), full()), Some(full()));
    }

    #[test]
    fn a_hidden_gpu_leaves_unified_memory_empty_not_false() {
        let mut c = cfg(json!({}));
        c.share.gpu = false;
        let v = serde_json::to_value(shared_profile_of(&c, full())).unwrap();
        assert!(v["unified_memory"].is_null(), "{v}");
        assert!(v["gpu"].is_null() && v["vram_gb"].is_null());
        // shown, it is the value
        let v = serde_json::to_value(shared_profile_of(&cfg(json!({})), full())).unwrap();
        assert_eq!(v["unified_memory"], true);
    }

    #[test]
    fn each_switch_removes_only_its_own_facts() {
        let table: [(&str, Profile); 7] = [
            (
                "cores",
                Profile {
                    cpu_cores: None,
                    ..full()
                },
            ),
            (
                "chip",
                Profile {
                    chip: None,
                    ..full()
                },
            ),
            (
                "memory",
                Profile {
                    ram_gb: None,
                    ..full()
                },
            ),
            (
                "free_memory",
                Profile {
                    free_gb: None,
                    ..full()
                },
            ),
            (
                "gpu",
                Profile {
                    gpu: None,
                    vram_gb: None,
                    unified_memory: None,
                    ..full()
                },
            ),
            (
                "power",
                Profile {
                    on_ac: None,
                    battery_pct: None,
                    ..full()
                },
            ),
            (
                "disk",
                Profile {
                    free_disk_gb: None,
                    ..full()
                },
            ),
        ];
        for (switch, expected) in table {
            let c = cfg(json!({"share": {switch: false}}));
            assert_eq!(shared_profile_of(&c, full()), Some(expected), "{switch}");
        }
    }

    #[test]
    fn share_profile_false_hides_everything_whatever_the_switches_say() {
        let c = cfg(json!({"share_profile": false, "share": {"cores": true}}));
        assert_eq!(shared_profile_of(&c, full()), None);
    }

    #[test]
    fn a_config_that_predates_allow_pull_has_it_off() {
        assert!(!cfg(json!({})).allow_pull);
        assert!(cfg(json!({"allow_pull": true})).allow_pull);
    }

    #[test]
    fn model_names_are_checked_before_they_reach_the_backend() {
        for ok in [
            "qwen3.5:4b",
            "library/llama3.2:1b-instruct-q4_K_M",
            "a",
            "hf.co/x/y:Q4_0",
        ] {
            assert!(valid_model_name(ok), "{ok}");
        }
        for bad in ["", "a b", "a;b", "a\nb", "名前", &"x".repeat(129)] {
            assert!(!valid_model_name(bad), "{bad:?}");
        }
        assert!(valid_model_name(&"x".repeat(128)));
    }
}
