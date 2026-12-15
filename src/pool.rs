//! Pool: OpenAI-compatible endpoint that routes whole requests to the best member, with failover.
//!
//! Members are reached over one mutual-TLS HTTP/2 link each: either an outbound tunnel the
//! member opened (no open port on the member) or a connection the pool dials (LAN mode).

use crate::db::{Db, Key, KeyId, Member, Usage};
use crate::discover;
use crate::guard::{Guard, Limits, Verdict};
use crate::link::{self, ReqBody, Send2};
use crate::points::{
    Burn, Cmd, KeyPoints, Outcome, Points, PointsStore, Refusal, Served, Skip, Tier, Who,
};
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
impl Info {
    /// Requests at once this machine takes now: its limit, else its ceiling.
    pub fn limit(&self) -> usize {
        self.limit.unwrap_or(self.max_concurrent)
    }
}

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
    /// The owner ceiling.
    #[serde(default)]
    pub max_concurrent: usize,
    /// Requests at once the machine runs now (the tuner's parallel limit); absent from agents that predate it.
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub in_flight: usize,
    #[serde(default)]
    pub shard: ShardInfo,
    /// How long (seconds) this member has been unable to reach the primary pool, if at all.
    #[serde(default)]
    pub primary_down_s: Option<f64>,
    /// Hardware facts the owner chose to share.
    #[serde(default)]
    pub profile: Option<crate::profile::Profile>,
    /// Size on disk of each shared model, bytes (what loading it takes, roughly).
    #[serde(default)]
    pub model_bytes: std::collections::HashMap<String, u64>,
    /// "ollama", "llamacpp" or "auto" (not yet known); empty from an agent that predates it.
    #[serde(default)]
    pub backend: String,
    /// Cache shape of each shared model, where the backend says (Ollama `/api/show`).
    #[serde(default)]
    pub model_shapes: std::collections::HashMap<String, crate::fit::KvShape>,
    /// The owner allows the pool to download models on this machine.
    #[serde(default)]
    pub allow_pull: bool,
    #[serde(default)]
    pub pull: crate::agent::PullStatus,
    /// What the machine has loaded, in detail; only from an agent whose tuner is not Off.
    #[serde(default)]
    pub loaded_detail: Vec<crate::backend::LoadedModel>,
    /// The agent's tuner mode; absent from agents that predate the tuner (read as Off).
    #[serde(default)]
    pub tuner_mode: Option<crate::tune::Mode>,
    /// What the tuner has done, for metrics; absent when it is Off or the agent predates it.
    #[serde(default)]
    pub tuner_stats: Option<crate::tuner::TunerStats>,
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
    /// Pool clock of the last answer per model.
    pub last_by_model: HashMap<String, f64>,
    pub last_error: String,
    /// Pool clock of the last good health check.
    pub last_seen: Option<f64>,
    /// Failed attempts on this member since the pool started.
    pub errors: u64,
    /// Smoothed generation speed per model, with how many answers it is based on.
    pub tps_by_model: HashMap<String, (f64, u32)>,
    /// Smoothed share of recent attempts that failed (0 to 1).
    pub err_rate: f64,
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

/// Seconds after a start in which a request that finds no machine gets a retry hint, not a 404.
const RECONNECT_WINDOW_S: f64 = 30.0;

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
    /// Counts placements, so every EXPLORE_EVERY-th one can try an unmeasured machine.
    route_seq: AtomicU64,
    start: Instant,
    /// Seconds after start during which a machine that has not reconnected yet is waited for.
    reconnect_window: Mutex<f64>,
    poll_every: f64,
    pub(crate) read_timeout: Duration,
    stop: Notify,
    pub announcement: Mutex<Option<discover::Announcement>>,
    pub(crate) pod: crate::pod_service::PodService,
    /// What is asked for, and the hints the tuner sends to machines.
    pub(crate) tuner: crate::tuner_service::TunerService,
    points: Points<PointsDb>,
    points_stats: PointsStats,
    /// The UTC day of the last points sweep.
    swept_day: std::sync::atomic::AtomicI64,
}

/// Points sit behind one shared store so a test can swap in a failing one.
pub type PointsDb = Arc<dyn PointsStore + Send + Sync>;

/// What `/metrics` reports about points since the pool started.
#[derive(Default)]
struct PointsStats {
    earned: AtomicU64,
    burned: AtomicU64,
    refunded: AtomicU64,
    skipped: [AtomicU64; Skip::ALL.len()],
    store_errors: AtomicU64,
}

/// A reading of [`PointsStats`]: points earned, answers skipped per reason, failed store writes.
pub struct PointsCounts {
    pub earned: u64,
    /// Points burned for priority waits, and the part of them given back.
    pub burned: u64,
    pub refunded: u64,
    pub skipped: Vec<(&'static str, u64)>,
    pub store_errors: u64,
}

/// One plain sentence about a member's points, for the member view.
pub fn points_line(v: &KeyPoints) -> String {
    let date = |ts: u64| {
        chrono::DateTime::from_timestamp(ts as i64, 0)
            .map(|d| d.format("%Y-%m-%d").to_string())
            .unwrap_or_default()
    };
    let later = "Spend them on the Ask tab: priority, or a higher daily limit.";
    let mut s = String::new();
    if !v.enabled {
        s.push_str("Points are off, nothing is being earned. ");
    }
    match v.oldest_expiry.filter(|_| v.balance > 0) {
        None => s.push_str(
            "You have no points yet. Your machines earn them when they answer other people.",
        ),
        Some(at) => {
            let verb = if v.expiring == 1 { "expires" } else { "expire" };
            s.push_str(&format!(
                "Your points: {}. {} {verb} on {}. Earned today: {}.",
                v.balance,
                v.expiring,
                date(at),
                v.earned_today
            ));
        }
    }
    format!("{s} {later}")
}

// ---- pure routing + quota logic (unit-tested) ---------------------------------
/// Quota check done before routing. `Err` carries the 429 message.
pub fn check_quota(
    key: &Key,
    tokens_today: i64,
    requests_today: i64,
    boost_tokens: i64,
) -> Result<(), String> {
    if key.daily_requests > 0 && requests_today >= key.daily_requests {
        return Err(format!(
            "daily request quota reached for key {:?}",
            key.name
        ));
    }
    if key.daily_tokens > 0 && tokens_today >= key.daily_tokens + boost_tokens {
        return Err(format!("daily token quota reached for key {:?}", key.name));
    }
    Ok(())
}

/// Why the first-ranked machine was chosen, in plain words (shown under Ask's answer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    Sticky,
    Only,
    Fastest,
    Explore,
    Tie,
    BestFit,
}

impl Why {
    pub fn text(self) -> &'static str {
        match self {
            Why::Sticky => "kept your conversation on the machine that already has it",
            Why::Only => "the only free machine with this model",
            Why::Fastest => "fastest free machine for this model",
            Why::Explore => "trying a machine that has not been timed yet",
            Why::Tie => "equally fast machines: picked the least busy, on mains power",
            Why::BestFit => "the smallest machine that can do it within 20% of the fastest time",
        }
    }
}

pub struct Ranked {
    /// Eligible members, best first, as indexes into `members`.
    pub order: Vec<usize>,
    /// Whether any healthy member lists the model at all.
    pub listed: bool,
    pub why: Why,
    /// A clearly faster machine is full but will free up soon: better to wait for it than to use
    /// a free slow one. `order` is empty in that case.
    pub hold: bool,
}

/// The models a machine has loaded, in the detail its agent reported (names only from an older agent).
fn loaded_facts(s: &MemberState) -> Vec<crate::balance::LoadedFact> {
    let fact = |name: &str, size: u64, in_flight: u32| crate::balance::LoadedFact {
        name: name.into(),
        size,
        in_flight,
        last_request: s.last_by_model.get(name).copied(),
    };
    if s.info.loaded_detail.is_empty() {
        s.info.loaded.iter().map(|n| fact(n, 0, 0)).collect()
    } else {
        s.info
            .loaded_detail
            .iter()
            .map(|m| fact(&m.name, m.size, m.in_flight))
            .collect()
    }
}

/// The balance module's view of one machine for placing `model`, from what its agent reported.
fn view_of(s: &MemberState, model: &str, busy: usize) -> crate::balance::MachineView {
    machine_view("", s, Some(model), busy)
}

/// What the owner sees of a member's tuner: its mode and numbers, never its advice or log.
/// An agent that predates the tuner is "not reporting"; one with the tuner Off shows only that.
fn tuner_row(s: &MemberState) -> Value {
    use crate::tune::Mode;
    match s.info.tuner_mode {
        None => json!({"reporting": false}),
        Some(Mode::Off) => json!({"reporting": true, "mode": "off"}),
        Some(mode) => {
            let view = machine_view("", s, None, s.in_flight.max(s.info.in_flight));
            let spare = view
                .models
                .first()
                .map(|m| crate::balance::spare(&view, &m.name, &Default::default()))
                .unwrap_or(0.0);
            json!({"reporting": true, "mode": mode, "limit": s.info.limit(),
                   "ceiling": s.info.max_concurrent, "spare": (spare * 100.0).round() / 100.0,
                   "loaded": s.info.loaded})
        }
    }
}

/// A machine as `balance` sees it: all its listed models, or only `only`.
fn machine_view(
    name: &str,
    s: &MemberState,
    only: Option<&str>,
    busy: usize,
) -> crate::balance::MachineView {
    let p = s.info.profile.as_ref();
    let bytes = |gb: Option<f64>| gb.map(|g| (g * GIB) as u64);
    crate::balance::MachineView {
        name: name.into(),
        mode: s.info.tuner_mode.unwrap_or(crate::tune::Mode::Off),
        limit: s.info.limit().max(1),
        in_flight: busy as u32,
        mem: crate::tune::MemFacts {
            total: bytes(p.and_then(|p| p.vram_gb.or(p.ram_gb))),
            free: bytes(p.and_then(|p| p.free_gb)),
            unified: p.is_some_and(|p| p.unified_memory == Some(true)),
            discrete_gpu: p.is_some_and(|p| p.vram_gb.is_some()),
        },
        loaded: loaded_facts(s),
        models: s
            .info
            .models
            .iter()
            .filter(|m| only.is_none_or(|o| o == m.as_str()))
            .map(|m| crate::balance::ModelFact {
                name: m.clone(),
                bytes: s.info.model_bytes.get(m).copied(),
                shape: s.info.model_shapes.get(m).copied(),
            })
            .collect(),
    }
}

/// Scheduler v2 (spec 13). Each eligible machine gets an expected time to finish this request:
///
/// ```text
/// t = ttfb + out_tokens / tps * (1 + CONTENTION * in_flight)      (+ COLD_LOAD_S if the model is not loaded)
/// t *= 1 + ERR_WEIGHT * err_rate
/// t *= 1 + SPARE_WEIGHT * (1 - spare)                              (spare capacity, spec 16)
/// ```
///
/// `tps` is measured per model; an unmeasured machine is assumed to be as fast as the median of the
/// measured ones. The lowest `t` wins. Among the machines that can run the model (it fits their memory), the
/// smallest one within BEST_FIT_BAND of the best time goes first; ties go to the idlest, then the
/// one on mains power, then least recently used. The conversation's own
/// machine goes first while its `t` is at most STICKY_FACTOR times the best plus STICKY_SLACK. When
/// `explore` is set, the least-measured machine (under MIN_SAMPLES answers) is tried first so every
/// machine gets timed.
#[allow(clippy::too_many_arguments)]
pub fn rank_detail(
    model: &str,
    keep_local: bool,
    exclude: &HashSet<String>,
    now: f64,
    members: &[(Member, &MemberState)],
    sticky: Option<&str>,
    out_tokens: f64,
    ctx_tokens: f64,
    explore: bool,
    queue: Option<usize>,
) -> Ranked {
    // can it do it: `fit::fits` in the memory the model would use (graphics memory, else RAM);
    // a model already loaded is held against the total only
    let fits = |s: &MemberState| -> bool {
        let (Some(bytes), Some(p)) = (s.info.model_bytes.get(model), s.info.profile.as_ref())
        else {
            return true; // size or hardware unknown: do not guess
        };
        let total = p.vram_gb.or(p.ram_gb);
        let warm = s.info.loaded.iter().any(|x| x == model);
        let room = if warm { total } else { p.free_gb.or(total) };
        let free = room.map(|r| (r * GIB) as u64);
        crate::fit::fits(
            *bytes,
            s.info.model_shapes.get(model).copied(),
            ctx_tokens as u32,
            free,
        )
        .may_fit()
    };
    let size_of = |s: &MemberState| {
        s.info
            .profile
            .as_ref()
            .and_then(|p| p.vram_gb.or(p.ram_gb))
            .unwrap_or(f64::INFINITY)
    };
    let mut listed = false;
    let mut eligible: Vec<(usize, &MemberState, usize)> = vec![];
    let mut full: Vec<(usize, &MemberState, usize, usize)> = vec![];
    for (i, (m, s)) in members.iter().enumerate() {
        if (keep_local && !m.own) || !s.healthy || !s.info.models.iter().any(|x| x == model) {
            continue;
        }
        if !fits(s) {
            continue; // the model would not fit this machine: never sent there
        }
        listed = true;
        if exclude.contains(&m.name) || now < s.quarantine_until || !s.info.accepting {
            continue;
        }
        let cap = s.info.limit().max(1);
        let busy = s.in_flight.max(s.info.in_flight);
        if busy >= cap {
            full.push((i, s, busy, cap));
            continue;
        }
        eligible.push((i, s, busy));
    }
    // the median speed of the machines that have been timed on this model stands in for the rest
    let mut known: Vec<f64> = eligible
        .iter()
        .filter_map(|(_, s, _)| s.tps_by_model.get(model).map(|t| t.0))
        .collect();
    known.sort_by(|a, b| a.total_cmp(b));
    let assumed = known.get(known.len() / 2).copied().unwrap_or(DEFAULT_TPS);
    let ttfbs: Vec<f64> = eligible.iter().filter_map(|(_, s, _)| s.ttfb).collect();
    let assumed_ttfb = if ttfbs.is_empty() {
        DEFAULT_TTFB
    } else {
        ttfbs.iter().sum::<f64>() / ttfbs.len() as f64
    };
    let bcfg = crate::balance::BalanceCfg {
        ctx_tokens: ctx_tokens as u32,
        ..Default::default()
    };
    let spare_of = |s: &MemberState, busy: usize| {
        crate::balance::spare(&view_of(s, model, busy), model, &bcfg)
    };
    let time = |s: &MemberState, busy: usize| {
        let tps = s.tps_by_model.get(model).map_or(assumed, |t| t.0).max(0.1);
        let ttfb = s.ttfb.unwrap_or(assumed_ttfb);
        let warm = s.info.loaded.iter().any(|x| x == model);
        let t = ttfb
            + out_tokens / tps * (1.0 + CONTENTION * busy as f64)
            + if warm { 0.0 } else { COLD_LOAD_S };
        // a machine with room for more is better than one that is nearly full (spec 16)
        t * (1.0 + ERR_WEIGHT * s.err_rate) * (1.0 + SPARE_WEIGHT * (1.0 - spare_of(s, busy)))
    };
    let mut ranked: Vec<(f64, usize, usize)> = eligible
        .iter()
        .map(|(i, s, busy)| (time(s, *busy), *i, *busy))
        .collect();
    ranked.sort_by(|a, b| {
        a.0.total_cmp(&b.0).then(
            members[a.1]
                .1
                .last_used
                .total_cmp(&members[b.1].1.last_used),
        )
    });
    let mut why = if ranked.len() == 1 {
        Why::Only
    } else {
        Why::Fastest
    };
    if let Some(best) = ranked.first().map(|r| r.0) {
        let fastest = ranked[0].1;
        let band = ranked
            .iter()
            .take_while(|r| r.0 <= best * BEST_FIT_BAND + 0.01)
            .count();
        if band > 1 {
            // the smallest machine within the band, then the idlest, then one on mains power
            ranked[..band].sort_by(|a, b| {
                let (sa, sb) = (members[a.1].1, members[b.1].1);
                let batt =
                    |s: &MemberState| s.info.profile.as_ref().and_then(|p| p.on_ac) == Some(false);
                size_of(sa)
                    .total_cmp(&size_of(sb))
                    .then(a.2.cmp(&b.2))
                    .then(spare_of(sb, b.2).total_cmp(&spare_of(sa, a.2)))
                    .then(batt(sa).cmp(&batt(sb)))
                    .then(sa.last_used.total_cmp(&sb.last_used))
            });
            why = if size_of(members[ranked[0].1].1) < size_of(members[fastest].1) {
                Why::BestFit
            } else {
                Why::Tie
            };
        }
    }
    let times: Vec<(usize, f64)> = ranked.iter().map(|r| (r.1, r.0)).collect();
    let mut order: Vec<usize> = ranked.into_iter().map(|r| r.1).collect();
    if explore && order.len() > 1 {
        let samples = |i: usize| members[i].1.tps_by_model.get(model).map_or(0, |t| t.1);
        // untimed machines first; then ones nobody has used for STALE_S, since a machine's speed
        // can change and a speed that is never re-checked never improves
        let idle = |i: usize| now - members[i].1.last_used;
        if let Some(pos) = (0..order.len())
            .filter(|p| samples(order[*p]) < MIN_SAMPLES || idle(order[*p]) > STALE_S)
            .min_by_key(|p| {
                let (n, i) = (samples(order[*p]), order[*p]);
                (n.min(MIN_SAMPLES), -(idle(i) as i64))
            })
        {
            let i = order.remove(pos);
            order.insert(0, i);
            why = Why::Explore;
        }
    }
    // the member that holds this conversation's cache goes first, unless it is much slower
    if let Some(name) = sticky
        && let Some(pos) = order.iter().position(|i| members[*i].0.name == name)
    {
        let t_of = |i: usize| times.iter().find(|t| t.0 == i).map_or(f64::MAX, |t| t.1);
        let best = times.iter().map(|t| t.1).fold(f64::MAX, f64::min);
        if t_of(order[pos]) <= best * STICKY_FACTOR + STICKY_SLACK {
            let i = order.remove(pos);
            order.insert(0, i);
            why = Why::Sticky;
        }
    }
    // Waiting for a full machine can beat a free slow one: its expected time is the wait for a
    // slot (the work ahead of us, shared over its slots) plus its own time. Only when the queue is
    // on, nothing has failed yet, and the gain is clear (HOLD_MARGIN); never for a conversation
    // that has a machine, nor for an exploration turn.
    let mut hold = false;
    if let Some(ahead) = queue
        && !matches!(why, Why::Sticky | Why::Explore)
        && let Some(first) = order.first()
    {
        let t_first = times
            .iter()
            .find(|t| t.0 == *first)
            .map_or(f64::MAX, |t| t.1);
        let measured = |s: &MemberState| s.tps_by_model.contains_key(model);
        let t_wait = full
            .iter()
            .filter(|(_, s, _, _)| measured(s))
            .map(|(_, s, busy, cap)| {
                let svc = time(s, 0);
                svc * ((busy - cap + 1 + ahead) as f64 / (*cap as f64)) + svc
            })
            .fold(f64::MAX, f64::min);
        if t_wait < t_first * HOLD_MARGIN {
            hold = true;
            order.clear();
        }
    }
    Ranked {
        order,
        listed,
        why,
        hold,
    }
}

/// The ranking without the reason: kept for callers that only need the order.
pub fn rank_members(
    model: &str,
    keep_local: bool,
    exclude: &HashSet<String>,
    now: f64,
    members: &[(Member, &MemberState)],
    sticky: Option<&str>,
) -> (Vec<usize>, bool) {
    let r = rank_detail(
        model, keep_local, exclude, now, members, sticky, EXPECT_OUT, EXPECT_OUT, false, None,
    );
    (r.order, r.listed)
}

/// A reference answer length when the request does not say how long it will be.
pub const EXPECT_OUT: f64 = 200.0;
/// Speed assumed for a model nobody has timed yet, tokens per second.
const DEFAULT_TPS: f64 = 20.0;
const DEFAULT_TTFB: f64 = 0.5;
/// What loading a model that is not in memory costs, seconds.
const COLD_LOAD_S: f64 = 5.0;
/// Each request already running on a machine slows a new one by this share.
const CONTENTION: f64 = 0.5;
/// A machine whose recent attempts all failed counts as this many times slower.
const ERR_WEIGHT: f64 = 5.0;
/// Best fit: among machines that can do it, the smallest one within this factor of the fastest time.
pub const BEST_FIT_BAND: f64 = 1.20;
const GIB: f64 = 1_073_741_824.0;
/// The conversation's machine keeps it unless its time is above best * STICKY_FACTOR + STICKY_SLACK.
pub const STICKY_FACTOR: f64 = 1.3;
const STICKY_SLACK: f64 = 0.25;
/// A machine with fewer timed answers than this (per model) gets an exploration turn.
pub const MIN_SAMPLES: u32 = 3;
/// Every Nth placement goes to the least-timed machine.
pub const EXPLORE_EVERY: u64 = 5;
/// How much a machine with no room left is slowed in the ranking: its estimated time grows by up to this share.
pub const SPARE_WEIGHT: f64 = 0.3;
/// Hold a request for a full machine only if it would finish in under this share of the free option's time.
pub const HOLD_MARGIN: f64 = 0.7;
/// A machine unused for this long (seconds) is due another look on an exploration turn.
pub const STALE_S: f64 = 300.0;

impl MemberState {
    /// Estimated seconds for a typical answer, from what was measured. `None` until measured.
    pub fn est_time(&self) -> Option<f64> {
        if self.ttfb.is_none() && self.tps.is_none() {
            return None;
        }
        Some(self.ttfb.unwrap_or(0.0) + self.tps.map_or(0.0, |t| EXPECT_OUT / t.max(0.1)))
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

    pub async fn bytes(self) -> Result<Bytes, String> {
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
        let store: PointsDb = db.clone();
        Pool::with_points(db, identity, read_timeout, poll_every, limits, store)
    }

    /// A pool whose points live in `store` (the database itself, except in tests).
    pub fn with_points(
        db: Arc<Db>,
        identity: Identity,
        read_timeout: f64,
        poll_every: f64,
        limits: Limits,
        store: PointsDb,
    ) -> Arc<Pool> {
        let pod = crate::pod_service::PodService::new(
            db.clone(),
            Arc::new(crate::pod_service::SystemClock),
        );
        Arc::new(Pool {
            tuner: Default::default(),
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
            route_seq: AtomicU64::new(0),
            start: Instant::now(),
            reconnect_window: Mutex::new(RECONNECT_WINDOW_S),
            poll_every,
            read_timeout: Duration::from_secs_f64(read_timeout),
            stop: Notify::new(),
            announcement: Mutex::new(None),
            pod,
            points: Points::new(store),
            points_stats: PointsStats::default(),
            swept_day: std::sync::atomic::AtomicI64::new(i64::MIN),
        })
    }

    /// Tidy expired points the first time it is asked on each UTC day; true if it did.
    pub fn sweep_if_due(&self, now: f64) -> bool {
        let day = crate::points::day_of(now);
        if self.swept_day.swap(day, Ordering::Relaxed) == day {
            return false;
        }
        self.db.sweep(now);
        true
    }

    /// Are points on? (The owner can turn them off.)
    pub fn points_on(&self) -> bool {
        self.points.store().enabled()
    }

    /// The points of this pool.
    pub fn points(&self) -> &Points<PointsDb> {
        &self.points
    }

    /// What points did since the pool started.
    pub fn points_counts(&self) -> PointsCounts {
        let s = &self.points_stats;
        PointsCounts {
            earned: s.earned.load(Ordering::Relaxed),
            burned: s.burned.load(Ordering::Relaxed),
            refunded: s.refunded.load(Ordering::Relaxed),
            skipped: Skip::ALL
                .iter()
                .zip(&s.skipped)
                .map(|(k, n)| (k.reason(), n.load(Ordering::Relaxed)))
                .collect(),
            store_errors: s.store_errors.load(Ordering::Relaxed),
        }
    }

    /// Credit the member whose machine finished an answer, if the rules say so. Whatever
    /// happens here, the client already has its answer: a store error is only counted.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn earn(
        &self,
        key: &Key,
        member: &str,
        usage_id: i64,
        model: &str,
        completion: i64,
        status: i64,
        estimated: bool,
    ) {
        if usage_id <= 0 {
            return;
        }
        let model_bytes = self.with_state(member, |s| s.info.model_bytes.get(model).copied());
        let served = served_of(
            &self.db,
            key,
            member,
            usage_id,
            model_bytes,
            completion,
            status,
            estimated,
        );
        let s = &self.points_stats;
        match self.points.apply(Cmd::Earn(served), now_ts()) {
            Ok(Outcome::Earned(n)) => {
                s.earned.fetch_add(n, Ordering::Relaxed);
            }
            Ok(Outcome::Skipped(why)) => {
                if let Some(i) = Skip::ALL.iter().position(|k| *k == why) {
                    s.skipped[i].fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(Refusal::Store) => {
                s.store_errors.fetch_add(1, Ordering::Relaxed);
                eprintln!("points: could not record points for answer {usage_id}");
            }
            _ => {}
        }
    }

    /// The virtual pod: waits, suggestions and what the owner settled.
    pub fn pod(&self) -> &crate::pod_service::PodService {
        &self.pod
    }

    /// (shown, loaded, hidden) suggestions since the pool started, for `/metrics`.
    pub fn pod_counts(&self) -> (u64, u64, u64) {
        self.pod.counts()
    }

    /// The address members reach the pool at; the Pod card shows it.
    pub fn set_address(&self, url: &str) {
        self.pod.set_address(url);
    }

    /// How long after start a machine that has not reconnected yet is waited for (tests set it).
    pub fn set_reconnect_window(&self, secs: f64) {
        *lock(&self.reconnect_window) = secs;
    }

    /// The pool has only just started and some machine it knows has not reconnected yet.
    fn reconnecting(&self) -> bool {
        self.clock() < *lock(&self.reconnect_window)
            && lock(&self.inner).state.values().any(|s| !s.healthy)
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
        self.send_hints().await;
        self.dispatch(); // a member that came back may have room
    }

    /// Tell the machines what the pool would like them to keep or give back (the machine decides).
    async fn send_hints(&self) {
        let views: Vec<crate::balance::MachineView> = {
            let inner = lock(&self.inner);
            let mut v: Vec<_> = inner
                .state
                .iter()
                .filter(|(_, s)| s.healthy)
                .map(|(n, s)| machine_view(n, s, None, s.in_flight.max(s.info.in_flight)))
                .collect();
            v.sort_by(|a, b| a.name.cmp(&b.name));
            v
        };
        if views.iter().all(|v| v.mode == crate::tune::Mode::Off) {
            return;
        }
        let waiting: HashSet<String> = self
            .queued_waits()
            .into_iter()
            .chain(self.pod.waits())
            .map(|w| w.model)
            .collect();
        self.tuner
            .run(&views, &waiting, &PoolSink(self), self.clock())
            .await;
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
                p.sweep_if_due(crate::util::now_ts());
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
        out_tokens: u32,
        ctx_tokens: u32,
    ) -> (Vec<Member>, bool, Why) {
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
        let explore =
            self.route_seq.fetch_add(1, Ordering::Relaxed) % EXPLORE_EVERY == EXPLORE_EVERY - 1;
        let queue = (self.queue_enabled() && exclude.is_empty())
            .then(|| self.queue_len.load(Ordering::SeqCst));
        let r = rank_detail(
            model,
            keep_local,
            exclude,
            self.clock(),
            &pairs,
            sticky.as_deref(),
            f64::from(out_tokens),
            f64::from(ctx_tokens),
            explore,
            queue,
        );
        (
            r.order.into_iter().map(|i| members[i].clone()).collect(),
            r.listed,
            r.why,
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
        let points = match self.db.machine_party(member) {
            Some((false, Some(_), Some(key))) => {
                let v = self.points.view(key, now_ts());
                json!({"line": points_line(&v), "points": v})
            }
            Some((false, Some(_), None)) => {
                json!({"line": "Ask the owner for a key to see your points."})
            }
            _ => Value::Null,
        };
        json!({"pool": snap["pool"], "machines": machines, "models": self.models(false),
               "today": {"requests": requests, "tokens": tokens}, "points": points,
               "mine": {"requests": mine.requests, "tokens": mine.tokens}, "activity": feed,
               "pod": self.pod_card_json()})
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
                    "max_concurrent": i.max_concurrent, "tuner": tuner_row(s), "via": if m.url == "tunnel" { "tunnel" } else { "dial" },
                    "tunnel_up": tunnels.contains(&m.name),
                    "latency_ms": s.ttfb.map(|l| (l * 1000.0).round() as i64),
                    "tokens_per_s": s.tps.map(|t| (t * 10.0).round() / 10.0),
                    "served": served.get(&m.name).copied().unwrap_or_default()})
            })
            .collect();
        drop(inner);
        let (depths, total) = self.queue_view();
        let counts = self.db.people_machines();
        let people: Vec<Value> = self
            .db
            .people()
            .into_iter()
            .map(|p| {
                let n = counts.get(&p.id).copied().unwrap_or(0);
                json!({"id": p.id, "name": p.name, "owner": p.owner, "machines": n})
            })
            .collect();
        let people = json!(people);
        let mut keys = serde_json::to_value(self.db.keys_with_usage()).unwrap_or(json!([]));
        for k in keys.as_array_mut().into_iter().flatten() {
            let d = depths.iter().find(|d| Some(d.key) == k["id"].as_i64());
            k["queued"] = json!(d.map_or(0, |d| d.depth));
            k["oldest_wait_ms"] = json!(d.map_or(0, |d| d.oldest.as_millis() as i64));
        }
        for k in keys.as_array_mut().into_iter().flatten() {
            let linked = !k["linked_to"].is_null() && k["revoked"] == false;
            k["points"] = match k["id"].as_i64().filter(|_| linked) {
                Some(id) => {
                    serde_json::to_value(self.points.view(id, now_ts())).unwrap_or_default()
                }
                None => Value::Null,
            };
        }
        let (cap, wait) = *lock(&self.queue_cfg);
        json!({"pool": self.db.get_meta("name").unwrap_or_else(|| "pool".into()), "members": rows,
               "keys": keys, "people": people, "points": {"enabled": self.points_on()}, "time": now_ts(), "fingerprint": self.identity.fp,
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

    /// Generation speed: `tokens` produced in `secs`. Very short answers are too noisy to count.
    pub(crate) fn observe_tps(&self, name: &str, model: &str, tokens: i64, secs: f64) {
        let now = self.clock();
        self.with_state(name, |s| {
            s.last_by_model.insert(model.to_string(), now);
        });
        self.tuner.record(now, model, secs);
        // an answer under 50 ms cannot be timed more finely: count it as 50 ms rather than not at all
        if tokens >= 8 && secs > 0.0 {
            let t = tokens as f64 / secs.max(0.05);
            self.with_state(name, |s| {
                s.tps = Some(s.tps.map_or(t, |p| 0.7 * p + 0.3 * t));
                let e = s.tps_by_model.entry(model.to_string()).or_insert((t, 0));
                e.0 = if e.1 == 0 { t } else { 0.7 * e.0 + 0.3 * t };
                e.1 += 1;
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
            s.err_rate = 0.8 * s.err_rate + 0.2;
            s.last_error = why.chars().take(120).collect();
        });
    }
}

// ---- the queue ------------------------------------------------------------
/// The queue weight a request gets, and the points that paid for it.
struct QueueTier {
    weight: u32,
    burned: Vec<Burn>,
}

/// A job waiting in the queue. Dropping it (the client went away) takes the job out again.
struct Waiting {
    pool: Arc<Pool>,
    id: u64,
    key: KeyId,
    kind: &'static str,
    model: String,
    since: Instant,
    rx: Option<oneshot::Receiver<Member>>,
    done: bool,
    /// Points burned for this wait; given back if the job leaves the queue unserved.
    burned: Vec<Burn>,
}

impl Waiting {
    fn finish(&mut self, outcome: &str) {
        self.done = true;
        if outcome != "served" {
            self.pool.refund(self.key, std::mem::take(&mut self.burned));
        }
        if outcome != "cancelled" {
            self.pool.pod.record_wait(crate::pod::Wait {
                model: self.model.clone(),
                waited_s: self.since.elapsed().as_secs_f64(),
                at: now_ts(),
                kind: crate::pod::WaitKind::Queued,
            });
        }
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
    /// The queue weight for a request that has to wait, and whether it cost points. The owner's
    /// key always has weight 4, free; any other key gets it only by asking with the
    /// `X-Barnraise-Priority: 1` header and spending points. What became of the request's wish
    /// is told to the client in `x-barnraise-priority`.
    fn queue_tier(&self, ctx: &Ctx) -> QueueTier {
        let owner = self.db.key_party(ctx.key.id).is_some_and(|(_, o)| o);
        let normal = QueueTier {
            weight: Tier::Normal.weight(),
            burned: vec![],
        };
        if !ctx.want_priority && !owner {
            return normal;
        }
        let (tier, burned) = match self
            .points
            .apply(Cmd::Priority { key: ctx.key.id }, now_ts())
        {
            Ok(Outcome::Tier(t)) => (t, vec![]),
            Ok(Outcome::Burned(b)) => {
                let n: u64 = b.iter().map(|x| x.amount).sum();
                self.points_stats.burned.fetch_add(n, Ordering::Relaxed);
                (Tier::Priority, b)
            }
            _ => (Tier::Normal, vec![]),
        };
        if ctx.want_priority {
            *lock(&ctx.priority) = Some(match tier {
                Tier::Priority => "used",
                Tier::Normal if !self.points_on() => "off",
                Tier::Normal => "unavailable",
            });
        }
        QueueTier {
            weight: tier.weight(),
            burned,
        }
    }

    /// Give back the points a wait cost. Never blocks for long and never panics: it runs when a
    /// client goes away.
    fn refund(&self, key: KeyId, burned: Vec<Burn>) {
        if !burned.is_empty() {
            let n: u64 = burned.iter().map(|b| b.amount).sum();
            if self
                .points
                .apply(Cmd::Refund { key, burned }, now_ts())
                .is_ok()
            {
                self.points_stats.refunded.fetch_add(n, Ordering::Relaxed);
            }
        }
    }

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
        out_tokens: u32,
        ctx_tokens: u32,
    ) -> (Option<Member>, bool, Why) {
        let (cands, listed, why) =
            self.candidates(model, keep_local, exclude, affinity, out_tokens, ctx_tokens);
        let found = cands.into_iter().next();
        if let Some(m) = &found {
            let now = self.clock();
            self.with_state(&m.name, |s| {
                s.in_flight += 1;
                s.last_used = now;
            });
        }
        (found, listed, why)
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
                out_tokens,
                ctx_tokens,
            } => {
                self.reserve(
                    model,
                    *keep_local,
                    &none,
                    affinity.as_deref(),
                    *out_tokens,
                    *ctx_tokens,
                )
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
    async fn wait_in_queue(self: &Arc<Self>, ctx: &Ctx, job: Job) -> Result<Member, ApiError> {
        let key = &ctx.key;
        let (cap, wait) = *lock(&self.queue_cfg);
        let (kind, model) = (job.kind(), job.model().to_string());
        let since = Instant::now();
        let QueueTier { weight, burned } = self.queue_tier(ctx);
        let (id, rx) = {
            let mut q = lock(&self.queue);
            let r = q.push(key.id, job, weight, since, cap);
            self.queue_len.store(q.len(), Ordering::SeqCst);
            match r {
                Ok(x) => x,
                Err(_) => {
                    drop(q);
                    self.refund(key.id, burned);
                    return Err(ApiError::new(
                        429,
                        format!("too many queued requests for key {:?}", key.name),
                    )
                    .retry_after(5));
                }
            }
        };
        let mut w = Waiting {
            pool: self.clone(),
            id,
            key: key.id,
            kind,
            model: model.clone(),
            since,
            rx: Some(rx),
            done: false,
            burned,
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
    /// (member, model, tokens per second, answers measured) for every timed pair.
    pub fn speed_table(&self) -> Vec<(String, String, f64, u32)> {
        let inner = lock(&self.inner);
        let mut v: Vec<_> = inner
            .state
            .iter()
            .flat_map(|(n, s)| {
                s.tps_by_model
                    .iter()
                    .map(|(m, (t, c))| (n.clone(), m.clone(), *t, *c))
            })
            .collect();
        v.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        v
    }

    pub fn queue_depth(&self) -> usize {
        self.queue_len.load(Ordering::Relaxed)
    }

    /// The jobs still queued, as waits the pod can already count.
    pub(crate) fn queued_waits(&self) -> Vec<crate::pod::Wait> {
        let now = now_ts();
        lock(&self.queue)
            .waiting()
            .map(|w| crate::pod::Wait {
                model: w.job.model().to_string(),
                waited_s: w.since.elapsed().as_secs_f64(),
                at: now,
                kind: crate::pod::WaitKind::Queued,
            })
            .collect()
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
        // the owner's own tools on this machine must not lock themselves out (a client with an old
        // TLS version fails every handshake); wrong keys from loopback still count
        if !ip.is_loopback() {
            self.0.guard.fail(ip);
        }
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
        .route("/v1/barnraise/points", get(my_points))
        .route("/v1/barnraise/points/limit", post(buy_limit))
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
            .header("retry-after", p.guard.retry_after(ip).to_string())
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

/// The numbers of the key making the request. Only a key linked to a member has points.
async fn my_points(State(p): S, h: HeaderMap) -> ApiResult {
    p.standby_gate()?;
    let key = key_of(&p, &h)?;
    match p.db.key_party(key.id) {
        Some((Some(_), false)) => {}
        Some((_, true)) => return Err(ApiError::new(403, "the owner's key holds no points")),
        _ => return Err(ApiError::new(403, "guest key")),
    }
    let v = p.points.view(key.id, now_ts());
    Ok(json_response(
        200,
        &serde_json::to_value(v).unwrap_or_default(),
    ))
}

/// Spend points to raise today's daily limit: `{"tokens": n}`.
async fn buy_limit(State(p): S, req: Request) -> ApiResult {
    p.standby_gate()?;
    let (parts, body) = req.into_parts();
    let key = key_of(&p, &parts.headers)?;
    let d = read_json(&parts.headers, body, 1024).await?;
    let tokens = d["tokens"]
        .as_u64()
        .filter(|t| (1..=u64::from(u32::MAX)).contains(t))
        .ok_or_else(|| ApiError::new(400, "tokens: a whole number of tokens, 1 or more"))?;
    match p.points.apply(
        Cmd::BuyLimit {
            key: key.id,
            tokens,
        },
        now_ts(),
    ) {
        Ok(Outcome::Bought { points }) => Ok(json_response(
            200,
            &json!({"bought": tokens, "points": points}),
        )),
        Ok(_) => Err(ApiError::new(500, "unexpected answer from points")),
        Err(Refusal::Insufficient { have, need }) => Err(ApiError::new(
            402,
            format!("that costs {need} points and you have {have}"),
        )),
        Err(Refusal::Guest) => Err(ApiError::new(403, "only a key linked to a member can buy")),
        Err(Refusal::Off) => Err(ApiError::new(403, "points are off")),
        Err(Refusal::OverMax) => Err(ApiError::new(
            422,
            "that is more than twice this key's daily limit in one day",
        )),
        Err(Refusal::NoLimit) => Err(ApiError::new(
            422,
            "this key has no daily limit, so there is nothing to raise",
        )),
        Err(Refusal::UnknownKey) => Err(unauthorized()),
        Err(Refusal::Store) => {
            Err(ApiError::new(503, "points are unavailable right now").retry_after(5))
        }
    }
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
    let mut person = None;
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
        None => {
            let joined = invite
                .and_then(|i| db.consume_invite(i))
                .ok_or_else(refuse)?;
            person = joined.person;
            joined.own
        }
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
    if let Some(person) = person.filter(|_| !own) {
        db.assign_machine(name, &person)
            .map_err(|e| ApiError::new(500, e.to_string()))?;
    }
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

/// How long the answer is expected to be: the request's own limit if it has one, else a typical answer.
fn expect_out(req: &Value) -> u32 {
    let n = req["max_tokens"]
        .as_u64()
        .or_else(|| req["max_completion_tokens"].as_u64());
    n.map_or(EXPECT_OUT as u32, |n| n.clamp(16, 1000) as u32)
}

async fn chat(State(p): S, req: Request) -> ApiResult {
    p.standby_gate()?;
    let (parts, body) = req.into_parts();
    let key = key_of(&p, &parts.headers)?;
    let raw = read_body(&parts.headers, body, MAX_BODY).await?;
    let raw_len = raw.len();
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
    // the owner's key is never limited; a member's may have bought some extra today
    if !p.db.key_party(key.id).is_some_and(|(_, owner)| owner) {
        let (tokens, reqs) = p.db.usage_today(key.id);
        let boost = if key.daily_tokens > 0 {
            i64::try_from(p.points.view(key.id, now_ts()).boost_today).unwrap_or(i64::MAX)
        } else {
            0
        };
        check_quota(&key, tokens, reqs, boost).map_err(|m| ApiError::new(429, m))?;
    }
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
    let want_priority = header(&parts.headers, "x-barnraise-priority") == "1";
    let ctx = Ctx {
        affinity,
        key,
        model,
        stream,
        client_wants_usage,
        t0: Instant::now(),
        body,
        out_tokens: expect_out(&req),
        ctx_tokens: expect_out(&req) + estimate_tokens(raw_len) as u32,
        why: Mutex::new(String::new()),
        want_priority,
        // answered "unused" unless the request has to queue and priority is then decided
        priority: Mutex::new(want_priority.then_some("unused")),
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
    /// Expected answer length in tokens (from max_tokens, else a typical answer).
    pub out_tokens: u32,
    /// Prompt plus answer, in tokens: what the model's memory must hold besides its weights.
    pub ctx_tokens: u32,
    /// Why the scheduler chose the machine now answering.
    pub why: Mutex<String>,
    /// The client sent `X-Barnraise-Priority: 1`.
    pub want_priority: bool,
    /// What became of that wish: unused (placed at once), used, unavailable or off.
    pub priority: Mutex<Option<&'static str>>,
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
        let (found, listed, why) = p.reserve(
            &model,
            keep_local,
            &tried,
            ctx.affinity.as_deref(),
            ctx.out_tokens,
            ctx.ctx_tokens,
        );
        *lock(&ctx.why) = why.text().to_string();
        let m = match found {
            Some(m) => m,
            // everyone who could serve this is busy: the job waits for a place instead of failing
            None if tried.is_empty() && listed && p.queue_enabled() => {
                p.wait_in_queue(
                    &ctx,
                    Job::Chat {
                        model: model.clone(),
                        keep_local,
                        affinity: ctx.affinity.clone(),
                        out_tokens: ctx.out_tokens,
                        ctx_tokens: ctx.ctx_tokens,
                    },
                )
                .await?
            }
            None => {
                return Err(if !tried.is_empty() {
                    ApiError::new(503, format!("all members for {model:?} failed or are busy"))
                        .retry_after(5)
                } else if !listed && p.reconnecting() {
                    // a restart: the machines dial back in within seconds, so this is not "nobody has it"
                    ApiError::new(
                        503,
                        "the pool just started and its machines are reconnecting: try again in a few seconds",
                    )
                    .retry_after(5)
                } else if !listed {
                    if !keep_local {
                        // no machine can serve it: the pod may suggest a download
                        p.pod.record_wait(crate::pod::Wait {
                            model: model.clone(),
                            waited_s: 0.0,
                            at: now_ts(),
                            kind: crate::pod::WaitKind::NoMachine,
                        });
                    }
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
        p.with_state(member, |s| {
            s.hist_dur.observe(secs);
            s.err_rate *= 0.8;
        });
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
    let usage_id = p.db.record_usage(&Usage {
        key_id: ctx.key.id,
        member,
        model: &ctx.model,
        prompt,
        completion,
        ms: ctx.t0.elapsed().as_millis() as i64,
        status,
        estimated,
    });
    p.earn(
        &ctx.key, member, usage_id, &ctx.model, completion, status, estimated,
    );
}

/// The finished answer as the points rules see it: who asked, whose machine answered.
#[allow(clippy::too_many_arguments)]
fn served_of(
    db: &Db,
    key: &Key,
    member: &str,
    usage_id: i64,
    model_bytes: Option<u64>,
    completion: i64,
    status: i64,
    estimated: bool,
) -> Served {
    let (person, owner) = db.key_party(key.id).unwrap_or((None, false));
    let server = match db.machine_party(member) {
        Some((own, person, key)) => Who {
            key,
            person,
            owner: own,
        },
        // a sharded model is answered by several machines at once: nobody earns
        None => Who::default(),
    };
    Served {
        usage_id,
        requester: Who {
            key: Some(key.id),
            person,
            owner,
        },
        server,
        model_bytes,
        completion_tokens: completion.clamp(0, i64::from(u32::MAX)) as u32,
        estimated,
        status: status.clamp(0, i64::from(u16::MAX)) as u16,
    }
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
    let mut hdr = vec![
        ("x-barnraise-member", name.clone()),
        ("x-barnraise-attempts", attempt.to_string()),
        ("x-barnraise-why", lock(&ctx.why).clone()),
    ];
    if let Some(v) = *lock(&ctx.priority) {
        hdr.push(("x-barnraise-priority", v.to_string()));
    }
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
                    &ctx.model,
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
                out_tokens: ctx.out_tokens,
                ctx_tokens: ctx.ctx_tokens,
                why: Mutex::new(String::new()),
                want_priority: false,
                priority: Mutex::new(None),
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
            let mut h = hdr.clone();
            h.push(("cache-control", "no-cache".into()));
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
        p.observe_tps(name, &ctx.model, tokens, t_first.elapsed().as_secs_f64());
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

/// Production hint sink: `POST /barnraise/tune` over the pool's link to the agent.
struct PoolSink<'a>(&'a Pool);

impl crate::tuner_service::HintSink for PoolSink<'_> {
    async fn send(&self, machine: &str, hints: &[crate::tune::Hint]) -> Result<(), String> {
        let m = self.0.db.member(machine).ok_or("machine gone")?;
        // hints carry pool-clock expiry; the agent gets "until" on the epoch clock
        let (pool_now, epoch) = (self.0.clock(), now_ts());
        let list: Vec<serde_json::Value> = hints
            .iter()
            .map(|h| {
                serde_json::json!({"model": h.model, "kind": crate::tuner_service::kind_name(h.kind),
                                   "until": epoch + (h.until - pool_now)})
            })
            .collect();
        let body = serde_json::json!({"hints": list}).to_string();
        let r = self
            .0
            .call(
                &m,
                hyper::Method::POST,
                "/barnraise/tune",
                link::full(body.into()),
            )
            .await?;
        match r.status() {
            204 => Ok(()),
            code => Err(format!("the machine answered {code}")),
        }
    }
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
    fn slot_accounting_uses_the_limit_not_the_ceiling() {
        // ceiling 4, limit 1, one request running: full, so the other machine is chosen
        let mut tuned = st(&["m1"], &["m1"], 4, 1);
        tuned.info.limit = Some(1);
        let ms = [
            (m("tuned", false), tuned),
            (m("plain", false), st(&["m1"], &["m1"], 4, 1)),
        ];
        assert_eq!(rank(&ms, false, &[]).0, ["plain"]);
        // an agent that sends no limit is counted at its ceiling
        assert_eq!(
            Info {
                max_concurrent: 4,
                ..Default::default()
            }
            .limit(),
            4
        );
    }

    #[test]
    fn old_agent_not_reporting() {
        let mut s = MemberState::default();
        assert_eq!(tuner_row(&s), json!({"reporting": false}));
        s.info.tuner_mode = Some(crate::tune::Mode::Off);
        assert_eq!(tuner_row(&s), json!({"reporting": true, "mode": "off"}));
    }

    #[test]
    fn spare_breaks_ties() {
        // the same machine twice, one request running on each: the one that can take more wins
        let mut few = st(&["m1"], &["m1"], 2, 1);
        few.info.limit = Some(2);
        let mut many = st(&["m1"], &["m1"], 4, 1);
        many.info.limit = Some(4);
        let ms = [(m("few", false), few), (m("many", false), many)];
        assert_eq!(rank(&ms, false, &[]).0, ["many", "few"]);
    }

    #[test]
    fn fast_machine_still_wins() {
        // nearly full but four times as fast: the spare weight (at most 30%) does not outvote it
        let mut fast = st(&["m1"], &["m1"], 4, 3);
        fast.tps_by_model.insert("m1".into(), (40.0, 5));
        let mut slow = st(&["m1"], &["m1"], 4, 0);
        slow.tps_by_model.insert("m1".into(), (10.0, 5));
        let ms = [(m("slow", false), slow), (m("fast", false), fast)];
        assert_eq!(rank(&ms, false, &[]).0[0], "fast");
    }

    #[test]
    fn a_full_machine_is_never_chosen_for_its_spare() {
        let mut full = st(&["m1"], &["m1"], 2, 2);
        full.info.limit = Some(2);
        let ms = [
            (m("full", false), full),
            (m("busy", false), st(&["m1"], &["m1"], 4, 3)),
        ];
        assert_eq!(rank(&ms, false, &[]).0, ["busy"]);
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
        // with half its capacity taken it would answer twice as slowly: the conversation moves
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

    /// A state that was timed on m1: `tps` tokens per second, `n` answers behind it.
    fn timed(mut s: MemberState, tps: f64, n: u32) -> MemberState {
        s.ttfb = Some(0.2);
        s.tps_by_model.insert("m1".into(), (tps, n));
        s
    }

    fn detail(
        members: &[(Member, MemberState)],
        sticky: Option<&str>,
        explore: bool,
    ) -> (Vec<String>, Why) {
        let refs: Vec<(Member, &MemberState)> =
            members.iter().map(|(m, s)| (m.clone(), s)).collect();
        let r = rank_detail(
            "m1",
            false,
            &HashSet::new(),
            100.0,
            &refs,
            sticky,
            200.0,
            200.0,
            explore,
            None,
        );
        (
            r.order
                .into_iter()
                .map(|i| members[i].0.name.clone())
                .collect(),
            r.why,
        )
    }

    #[test]
    fn the_machine_that_finishes_first_wins_even_if_it_was_used_more_recently() {
        let mut slow = timed(st(&["m1"], &["m1"], 2, 0), 8.0, 9);
        slow.last_used = 0.0; // would win a plain tie
        let mut fast = timed(st(&["m1"], &["m1"], 2, 0), 60.0, 9);
        fast.last_used = 9.0;
        let ms = [(m("slow", false), slow), (m("fast", false), fast)];
        assert_eq!(
            detail(&ms, None, false),
            (vec!["fast".into(), "slow".into()], Why::Fastest)
        );
        // one request already running on the fast machine slows a new one by half, which still
        // beats an idle machine that is more than seven times slower
        let busy_fast = timed(st(&["m1"], &["m1"], 4, 1), 60.0, 9);
        let idle_slow = timed(st(&["m1"], &["m1"], 4, 0), 8.0, 9);
        let ms = [(m("fast", false), busy_fast), (m("slow", false), idle_slow)];
        assert_eq!(detail(&ms, None, false).0, ["fast", "slow"]);
        // but three running on it (a 2.5x slowdown) hand the request to a 3x slower idle one
        let jammed = timed(st(&["m1"], &["m1"], 4, 3), 60.0, 9);
        let idle_mid = timed(st(&["m1"], &["m1"], 4, 0), 30.0, 9);
        let ms = [(m("fast", false), jammed), (m("mid", false), idle_mid)];
        assert_eq!(detail(&ms, None, false).0, ["mid", "fast"]);
    }

    #[test]
    fn differences_under_ten_percent_are_a_tie_and_go_to_the_least_recent() {
        let mut a = timed(st(&["m1"], &["m1"], 2, 0), 50.0, 9);
        a.last_used = 9.0;
        let mut b = timed(st(&["m1"], &["m1"], 2, 0), 48.0, 9); // 4% slower
        b.last_used = 0.0;
        let ms = [(m("a", false), a), (m("b", false), b)];
        assert_eq!(
            detail(&ms, None, false),
            (vec!["b".into(), "a".into()], Why::Tie)
        );
    }

    #[test]
    fn mains_power_beats_battery_and_idle_beats_busy_on_a_tie() {
        let on_battery = |mut s: MemberState| {
            s.info.profile = Some(crate::profile::Profile {
                on_ac: Some(false),
                ..Default::default()
            });
            s
        };
        let mut lap = on_battery(timed(st(&["m1"], &["m1"], 2, 0), 50.0, 9));
        lap.last_used = 0.0; // least recent, would win the tie
        let mut mac = timed(st(&["m1"], &["m1"], 2, 0), 50.0, 9);
        mac.info.profile = Some(crate::profile::Profile {
            on_ac: Some(true),
            ..Default::default()
        });
        mac.last_used = 9.0;
        let unknown = timed(st(&["m1"], &["m1"], 2, 0), 50.0, 9); // no profile: neutral
        let ms = [
            (m("lap", false), lap),
            (m("mac", false), mac),
            (m("unk", false), unknown),
        ];
        let order = detail(&ms, None, false).0;
        assert_eq!(
            order.last().unwrap(),
            "lap",
            "battery goes last among equals: {order:?}"
        );
        // among equals the idle machine goes before one that is already working
        let working = timed(st(&["m1"], &["m1"], 8, 1), 80.0, 9); // 1.5x slower from contention: 53 effective
        let idle = timed(st(&["m1"], &["m1"], 8, 0), 55.0, 9);
        let ms = [(m("working", false), working), (m("idle", false), idle)];
        assert_eq!(detail(&ms, None, false).0[0], "idle");
    }

    #[test]
    fn the_conversations_machine_stays_unless_it_is_much_slower() {
        let mut mine = timed(st(&["m1"], &["m1"], 4, 0), 34.0, 9); // 1.2x slower than the best
        mine.last_used = 9.0;
        let best = timed(st(&["m1"], &["m1"], 4, 0), 42.0, 9);
        let ms = [(m("mine", false), mine), (m("best", false), best)];
        assert_eq!(
            detail(&ms, Some("mine"), false),
            (vec!["mine".into(), "best".into()], Why::Sticky)
        );
        let slow = timed(st(&["m1"], &["m1"], 4, 0), 15.0, 9); // 3x slower: the cache is not worth it
        let best = timed(st(&["m1"], &["m1"], 4, 0), 45.0, 9);
        let ms = [(m("mine", false), slow), (m("best", false), best)];
        assert_eq!(detail(&ms, Some("mine"), false).0, ["best", "mine"]);
    }

    /// A machine of `total` GB (all of it free) that holds a model file of `model_gb`.
    fn sized(mut s: MemberState, total: f64, free: f64, model_gb: f64) -> MemberState {
        s.info.profile = Some(crate::profile::Profile {
            ram_gb: Some(total),
            free_gb: Some(free),
            ..Default::default()
        });
        s.info
            .model_bytes
            .insert("m1".into(), (model_gb * GIB) as u64);
        s
    }

    #[test]
    fn best_fit_takes_the_small_machine_when_it_is_within_twenty_percent() {
        // 5 GB model; big is 64 GB and fastest, small is 16 GB and 15 % slower
        let big = sized(timed(st(&["m1"], &["m1"], 2, 0), 40.0, 9), 64.0, 50.0, 5.0);
        let small = sized(timed(st(&["m1"], &["m1"], 2, 0), 35.0, 9), 16.0, 10.0, 5.0);
        let ms = [(m("big", false), big), (m("small", false), small)];
        assert_eq!(
            detail(&ms, None, false),
            (vec!["small".into(), "big".into()], Why::BestFit)
        );
    }

    #[test]
    fn best_fit_takes_the_big_machine_when_the_small_one_is_over_twenty_percent_slower() {
        let big = sized(timed(st(&["m1"], &["m1"], 2, 0), 40.0, 9), 64.0, 50.0, 5.0);
        let small = sized(timed(st(&["m1"], &["m1"], 2, 0), 30.0, 9), 16.0, 10.0, 5.0);
        let ms = [(m("big", false), big), (m("small", false), small)];
        assert_eq!(
            detail(&ms, None, false),
            (vec!["big".into(), "small".into()], Why::Fastest)
        );
    }

    #[test]
    fn a_model_that_does_not_fit_is_never_sent_to_a_too_small_machine() {
        // 14 GiB model: with 6 GiB free it cannot be held (it needs about 17.5 GiB free), however fast
        let tiny = sized(timed(st(&["m1"], &[], 2, 0), 400.0, 9), 16.0, 6.0, 14.0);
        let big = sized(timed(st(&["m1"], &[], 2, 0), 20.0, 9), 64.0, 50.0, 14.0);
        let ms = [(m("tiny", false), tiny), (m("big", false), big)];
        assert_eq!(detail(&ms, None, false).0, ["big"]);
        // and when nobody can hold it, the pool says no machine shares it
        let tiny = sized(timed(st(&["m1"], &[], 2, 0), 400.0, 9), 16.0, 6.0, 14.0);
        let r = rank_detail(
            "m1",
            false,
            &HashSet::new(),
            100.0,
            &[(m("tiny", false), &tiny)],
            None,
            200.0,
            200.0,
            false,
            None,
        );
        assert!(r.order.is_empty() && !r.listed);
        // a long prompt tips a model that fits a short one
        let edge = sized(timed(st(&["m1"], &[], 2, 0), 40.0, 9), 16.0, 12.0, 9.0);
        let at = |ctx: f64| {
            rank_detail(
                "m1",
                false,
                &HashSet::new(),
                100.0,
                &[(m("edge", false), &edge)],
                None,
                200.0,
                ctx,
                false,
                None,
            )
            .order
            .len()
        };
        assert_eq!((at(1_000.0), at(100_000.0)), (1, 0));
    }

    #[test]
    fn a_10_gib_model_needs_just_over_12_5_gib_free_not_12_4() {
        // weights 10 GiB + 200 tokens x 0.125 MiB = 10_763_632_640 bytes; / 0.8 = 12.53 GiB free
        let at = |free: f64| {
            let s = sized(timed(st(&["m1"], &[], 2, 0), 40.0, 9), 64.0, free, 10.0);
            rank_detail(
                "m1",
                false,
                &HashSet::new(),
                100.0,
                &[(m("edge", false), &s)],
                None,
                200.0,
                200.0,
                false,
                None,
            )
            .order
            .len()
        };
        assert_eq!((at(12.4), at(12.5), at(12.55)), (0, 0, 1));
    }

    #[test]
    fn the_scheduler_and_the_pod_agree_on_what_fits_once_the_models_shape_is_known() {
        use crate::fit::KvShape;
        use crate::pod::{Cfg, Input, MachineFacts, ModelFact, Wait, WaitKind};
        // 4 GiB of weights on a machine with 5.5 GiB free, 1000 tokens of context: the 0.125 MiB
        // a token guess (131 MB) fits; this model's real cache (80 x 64 x 128 x 4 B x 1000 = 2.6 GB) does not
        let shape = KvShape {
            layers: 80,
            kv_heads: 64,
            head_dim: 128,
        };
        let bytes = (4.0 * GIB) as u64;
        let scheduler = |known: Option<KvShape>| {
            let mut s = sized(timed(st(&["m1"], &[], 2, 0), 40.0, 9), 64.0, 5.5, 4.0);
            s.info
                .model_shapes
                .extend(known.map(|k| ("m1".to_string(), k)));
            rank_detail(
                "m1",
                false,
                &HashSet::new(),
                100.0,
                &[(m("x", false), &s)],
                None,
                200.0,
                1000.0,
                false,
                None,
            )
            .order
            .len()
        };
        let pod = |known: Option<KvShape>| {
            let machine = |name: &str, models: Vec<ModelFact>| MachineFacts {
                name: name.into(),
                backend: crate::pod::BackendKind::Ollama,
                healthy: true,
                accepting: true,
                in_flight: 0,
                models,
                loaded: vec![],
                free_mem: Some((5.5 * GIB) as u64),
                total_mem: Some((64.0 * GIB) as u64),
                free_disk: Some(500 * 1_073_741_824),
                can_pull: true,
                pulling: None,
            };
            let holder = machine(
                "holder",
                vec![ModelFact {
                    name: "m1".into(),
                    bytes,
                    kv: known,
                }],
            );
            let waits = [Wait {
                model: "m1".into(),
                waited_s: 30.0,
                at: 100.0,
                kind: WaitKind::Queued,
            }];
            let machines = [holder, machine("x", vec![])];
            let cfg = Cfg {
                suggest_ctx: 1000,
                ..Cfg::default()
            };
            crate::pod::advise(
                &Input {
                    machines: &machines,
                    waits: &waits,
                    memory: &[],
                    cfg: &cfg,
                },
                100.0,
            )
            .len()
        };
        // the same verdict from both, with and without the shape
        assert_eq!((scheduler(None), pod(None)), (1, 1));
        assert_eq!((scheduler(Some(shape)), pod(Some(shape))), (0, 0));
    }

    #[test]
    fn equal_sized_machines_in_the_band_go_to_the_idle_one_then_the_one_on_mains() {
        let mk = |busy: usize, ac: Option<bool>| {
            let mut s = sized(
                timed(st(&["m1"], &["m1"], 4, busy), 40.0, 9),
                16.0,
                10.0,
                5.0,
            );
            s.info.profile.as_mut().unwrap().on_ac = ac;
            s
        };
        let ms = [
            (m("busy", false), mk(1, Some(true))),
            (m("battery", false), mk(0, Some(false))),
            (m("mains", false), mk(0, Some(true))),
        ];
        assert_eq!(detail(&ms, None, false).0[..2], ["mains", "battery"]);
    }

    #[test]
    fn unmeasured_machines_get_an_exploration_turn_and_are_not_penalised() {
        let known = timed(st(&["m1"], &["m1"], 2, 0), 40.0, 20);
        let fresh = st(&["m1"], &["m1"], 2, 0); // never timed
        let ms = [(m("known", false), known), (m("fresh", false), fresh)];
        // normally the timed machine's number stands in for the fresh one: it is a tie, so the
        // least recently used goes first and nobody is shut out
        let (o, _) = detail(&ms, None, false);
        assert!(o.contains(&"fresh".to_string()));
        // on an exploration turn the fresh machine goes first, whatever its (unknown) speed
        assert_eq!(
            detail(&ms, None, true),
            (vec!["fresh".into(), "known".into()], Why::Explore)
        );
        // once it has MIN_SAMPLES answers, exploration leaves it alone
        let timed_now = timed(st(&["m1"], &["m1"], 2, 0), 40.0, MIN_SAMPLES);
        let known = timed(st(&["m1"], &["m1"], 2, 0), 40.0, 20);
        let ms = [(m("a", false), known), (m("b", false), timed_now)];
        assert_ne!(detail(&ms, None, true).1, Why::Explore);
        // a speed measured on another model does not count for this one
        let mut other = st(&["m1", "m2"], &["m1"], 2, 0);
        other.tps_by_model.insert("m2".into(), (90.0, 30));
        let ms = [
            (m("other", false), other),
            (
                m("known", false),
                timed(st(&["m1"], &["m1"], 2, 0), 40.0, 20),
            ),
        ];
        assert_eq!(detail(&ms, None, true).0[0], "other");
    }

    #[test]
    fn a_machine_nobody_used_for_a_while_is_looked_at_again() {
        let mut quiet = timed(st(&["m1"], &["m1"], 2, 0), 5.0, 50);
        quiet.last_used = 100.0 - STALE_S - 1.0;
        let mut busy = timed(st(&["m1"], &["m1"], 2, 0), 60.0, 50);
        busy.last_used = 99.0;
        let ms = [(m("busy", false), busy), (m("quiet", false), quiet)];
        assert_eq!(detail(&ms, None, false).0[0], "busy");
        assert_eq!(
            detail(&ms, None, true),
            (vec!["quiet".into(), "busy".into()], Why::Explore)
        );
    }

    #[test]
    fn a_request_waits_for_a_much_faster_machine_that_is_about_to_free_up() {
        let refs = |ms: &[(Member, MemberState)]| -> Ranked {
            let v: Vec<(Member, &MemberState)> = ms.iter().map(|(m, s)| (m.clone(), s)).collect();
            rank_detail(
                "m1",
                false,
                &HashSet::new(),
                100.0,
                &v,
                None,
                200.0,
                200.0,
                false,
                Some(0),
            )
        };
        let fast_full = timed(st(&["m1"], &["m1"], 2, 2), 300.0, 9);
        let slow_free = timed(st(&["m1"], &["m1"], 2, 0), 30.0, 9);
        let ms = [(m("fast", false), fast_full), (m("slow", false), slow_free)];
        let r = refs(&ms);
        assert!(r.hold && r.order.is_empty(), "wait for fast: {:?}", r.order);
        // a slightly slower free machine is used at once
        let fast_full = timed(st(&["m1"], &["m1"], 2, 2), 60.0, 9);
        let ok_free = timed(st(&["m1"], &["m1"], 2, 0), 50.0, 9);
        let ms = [(m("fast", false), fast_full), (m("ok", false), ok_free)];
        let r = refs(&ms);
        assert!(!r.hold && r.order == [1]);
        // with a long line already waiting for the fast one, the free slow machine is fine
        let fast_full = timed(st(&["m1"], &["m1"], 2, 2), 300.0, 9);
        let slow_free = timed(st(&["m1"], &["m1"], 2, 0), 30.0, 9);
        let ms = [(m("fast", false), fast_full), (m("slow", false), slow_free)];
        let v: Vec<(Member, &MemberState)> = ms.iter().map(|(m, s)| (m.clone(), s)).collect();
        let r = rank_detail(
            "m1",
            false,
            &HashSet::new(),
            100.0,
            &v,
            None,
            200.0,
            200.0,
            false,
            Some(30),
        );
        assert!(!r.hold);
        // no queue, no waiting: the request must be answered or refused now
        let r = rank_detail(
            "m1",
            false,
            &HashSet::new(),
            100.0,
            &v,
            None,
            200.0,
            200.0,
            false,
            None,
        );
        assert!(!r.hold && r.order == [1]);
    }

    #[test]
    fn a_machine_that_keeps_failing_costs_more() {
        let mut flaky = timed(st(&["m1"], &["m1"], 2, 0), 80.0, 9);
        flaky.err_rate = 0.5; // 3.5x the time
        flaky.last_used = 0.0;
        let steady = timed(st(&["m1"], &["m1"], 2, 0), 40.0, 9);
        let ms = [(m("flaky", false), flaky), (m("steady", false), steady)];
        assert_eq!(detail(&ms, None, false).0, ["steady", "flaky"]);
        let mut once = timed(st(&["m1"], &["m1"], 2, 0), 80.0, 9);
        once.err_rate = 0.04; // one old failure fading away: still the faster machine
        let steady = timed(st(&["m1"], &["m1"], 2, 0), 40.0, 9);
        let ms = [(m("once", false), once), (m("steady", false), steady)];
        assert_eq!(detail(&ms, None, false).0[0], "once");
    }

    #[test]
    fn a_lone_machine_is_the_only_reason_and_a_short_answer_changes_nothing_about_order() {
        let ms = [(m("a", false), timed(st(&["m1"], &["m1"], 2, 0), 40.0, 9))];
        assert_eq!(detail(&ms, None, false), (vec!["a".into()], Why::Only));
        assert!(Why::Fastest.text().contains("fastest"));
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
            check_quota(&key(0, 0), 1_000_000, 1_000_000, 0).is_ok(),
            "0 means unlimited"
        );
        assert!(check_quota(&key(0, 2), 0, 1, 0).is_ok());
        assert!(
            check_quota(&key(0, 2), 0, 2, 0)
                .unwrap_err()
                .contains("request quota")
        );
        assert!(check_quota(&key(15, 0), 11, 1, 0).is_ok());
        assert!(
            check_quota(&key(15, 0), 22, 2, 0)
                .unwrap_err()
                .contains("token quota")
        );
    }

    #[test]
    fn bought_limit_raises_the_token_quota_and_nothing_else() {
        // 15 tokens a day and 10 bought: 25 in all
        assert!(check_quota(&key(15, 0), 24, 1, 10).is_ok());
        assert!(
            check_quota(&key(15, 0), 25, 1, 10)
                .unwrap_err()
                .contains("token quota")
        );
        // the request quota is not for sale
        assert!(
            check_quota(&key(0, 2), 0, 2, 10)
                .unwrap_err()
                .contains("request quota")
        );
        // a key with no token limit has nothing to raise
        assert!(check_quota(&key(0, 0), 1_000_000, 1, 10).is_ok());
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

    // ---- points in the answer path ----------------------------------------
    use crate::db::NewKey;
    use crate::points::{Book, Event, KeyKind, StoreError};

    /// A pool database with members ann (key "ann", a member's), studio (own machine) and
    /// a machine without a key; keys: ann's, the owner's and a guest key.
    fn people_db() -> (tempfile::TempDir, Arc<Db>, Key, Key, Key) {
        let d = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(&d.path().join("p.db")).unwrap());
        for (name, own) in [("ann-mac", false), ("studio", true), ("keyless", false)] {
            db.upsert_member(&m(name, own)).unwrap();
        }
        let key = |db: &Db, secret: String| db.key_by_secret(&secret).unwrap();
        let ann = key(&db, db.create_key("ann", NewKey::default()).unwrap());
        let person = db.person_of_member("ann-mac").unwrap();
        db.link_key(ann.id, person).unwrap();
        let owner = key(&db, db.reset_key("app", NewKey::default()).unwrap());
        let guest = key(&db, db.create_key("guest", NewKey::default()).unwrap());
        (d, db, ann, owner, guest)
    }

    fn who_of(db: &Db, key: &Key, member: &str) -> Served {
        served_of(db, key, member, 1, Some(1 << 30), 10, 200, false)
    }

    #[test]
    fn served_of_names_who_asked_and_whose_machine_answered() {
        let (_d, db, ann, owner, guest) = people_db();
        let ann_person = db.person_of_member("ann-mac");

        // a guest key asks a member's machine: the member's key can earn
        let s = who_of(&db, &guest, "ann-mac");
        assert_eq!(
            (s.server.key, s.server.person, s.server.owner),
            (Some(ann.id), ann_person, false)
        );
        assert_eq!(
            (s.requester.key, s.requester.person, s.requester.owner),
            (Some(guest.id), None, false)
        );

        // the owner's key is marked, and asks as no member
        let s = who_of(&db, &owner, "ann-mac");
        assert_eq!((s.requester.owner, s.requester.person), (true, None));

        // the member's own key asks the member's machine: same person, same key
        let s = who_of(&db, &ann, "ann-mac");
        assert_eq!(s.requester.person, s.server.person);
        assert_eq!(s.requester.key, s.server.key);

        // an own machine is the owner's: marked, and no member key behind it
        let s = who_of(&db, &guest, "studio");
        assert_eq!((s.server.owner, s.server.key), (true, None));

        // a machine whose member has no key, and a name that is no machine (a sharded model)
        assert_eq!(who_of(&db, &guest, "keyless").server.key, None);
        let s = who_of(&db, &guest, "llama-shard");
        assert_eq!(
            (s.server.key, s.server.person, s.server.owner),
            (None, None, false)
        );

        // the answer's numbers pass through
        assert_eq!(
            (s.completion_tokens, s.status, s.model_bytes),
            (10, 200, Some(1 << 30))
        );
    }

    /// A store that cannot write: reads work, every commit fails.
    struct Broken;

    impl PointsStore for Broken {
        fn book(&self, _key: KeyId, _now: f64) -> Option<Book> {
            Some(Book {
                kind: KeyKind::Member,
                daily_tokens: 0,
                lots: vec![],
                earned_today: HashMap::new(),
                boost_today: 0,
            })
        }
        fn commit(&self, _key: KeyId, _events: &[Event]) -> Result<(), StoreError> {
            Err(StoreError("disk full".into()))
        }
        fn enabled(&self) -> bool {
            true
        }
        fn set_enabled(&self, _on: bool) -> Result<(), StoreError> {
            Ok(())
        }
        fn earned(&self, _usage_id: i64) -> bool {
            false
        }
    }

    fn pool_with(db: Arc<Db>, store: PointsDb) -> Arc<Pool> {
        let id = Identity::generate(&tls::default_sans()).unwrap();
        Pool::with_points(db, id, 5.0, 60.0, Limits::default(), store)
    }

    #[test]
    fn a_store_that_fails_is_counted_and_never_reaches_the_answer() {
        let (_d, db, _ann, _owner, guest) = people_db();
        let p = pool_with(db, Arc::new(Broken));
        p.earn(&guest, "ann-mac", 5, "m1", 100, 200, false);
        let c = p.points_counts();
        assert_eq!((c.earned, c.store_errors), (0, 1));
    }

    #[test]
    fn answers_that_cannot_earn_are_counted_by_reason() {
        let (_d, db, ann, _owner, guest) = people_db();
        db.set_enabled(true).unwrap();
        let p = pool_with(db.clone(), db);
        p.earn(&ann, "ann-mac", 1, "m1", 100, 200, false); // self
        p.earn(&guest, "studio", 2, "m1", 100, 200, false); // the owner's machine
        p.earn(&guest, "ann-mac", 3, "m1", 100, 200, true); // estimated
        p.earn(&guest, "ann-mac", 4, "m1", 100, 502, false); // failed
        p.earn(&guest, "ann-mac", 5, "m1", 100, 200, false); // paid
        let c = p.points_counts();
        let n = |r: &str| c.skipped.iter().find(|(k, _)| *k == r).unwrap().1;
        assert_eq!(
            (
                c.earned,
                n("self_served"),
                n("owner_machine"),
                n("estimated"),
                n("not_served"),
                c.store_errors
            ),
            (1, 1, 1, 1, 1, 0)
        );
    }

    #[test]
    fn the_pool_sweeps_expired_points_once_a_day() {
        use crate::db::DAY;
        use crate::points::{Cmd, expiry_of};
        let (_d, db, ann, _owner, _guest) = people_db();
        db.set_enabled(true).unwrap();
        let p = pool_with(db.clone(), db.clone());
        let grant = Cmd::Grant {
            key: ann.id,
            points: 7,
            note: String::new(),
        };
        p.points().apply(grant, 10.0 * DAY + 5.0).unwrap();
        let expired = || -> i64 {
            db.export_replica(0, 100)
                .points_event
                .iter()
                .filter(|e| e.kind == "expire")
                .map(|e| e.delta)
                .sum()
        };
        let day = expiry_of(10) + 60.0;
        assert!(p.sweep_if_due(day), "the first look of the day sweeps");
        assert_eq!(expired(), -7, "the expiry is written down");
        assert!(!p.sweep_if_due(day + 3600.0), "once a day, not every poll");
        assert!(p.sweep_if_due(day + DAY), "and again the next day");
    }

    // ---- what a member reads about their points ------------------------------
    fn pts(balance: u64, expiring: u64, expiry: u64, today: u64, enabled: bool) -> KeyPoints {
        KeyPoints {
            balance,
            expiring,
            oldest_expiry: (balance > 0).then_some(expiry),
            earned_today: today,
            boost_today: 0,
            enabled,
        }
    }

    #[test]
    fn the_points_line_says_what_a_member_has_and_when_it_goes() {
        // 2027-03-01 00:00 UTC
        let mar1 = 1_803_859_200;
        assert_eq!(
            points_line(&pts(0, 0, 0, 0, true)),
            "You have no points yet. Your machines earn them when they answer other people. \
             Spend them on the Ask tab: priority, or a higher daily limit."
        );
        assert_eq!(
            points_line(&pts(1, 1, mar1, 1, true)),
            "Your points: 1. 1 expires on 2027-03-01. Earned today: 1. \
             Spend them on the Ask tab: priority, or a higher daily limit."
        );
        // several lots: the line speaks of the soonest to expire
        assert_eq!(
            points_line(&pts(120, 30, mar1, 15, true)),
            "Your points: 120. 30 expire on 2027-03-01. Earned today: 15. \
             Spend them on the Ask tab: priority, or a higher daily limit."
        );
        assert!(
            points_line(&pts(120, 30, mar1, 0, false))
                .starts_with("Points are off, nothing is being earned. Your points: 120.")
        );
    }
}
