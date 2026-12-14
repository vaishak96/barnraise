//! The machine tuner's per-machine decision (spec 16, module 1): pure, no I/O, no clock reads.
//! `decide` says what would fit this machine; `gate` says what the tuner's mode and the owner allow.

use crate::fit::{KV_BYTES_PER_TOKEN, KvShape, kv_per_token};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

pub const GIB: u64 = 1 << 30;

/// The member's choice for one machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Off,
    #[default]
    Suggest,
    Auto,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Suggest => "suggest",
            Mode::Auto => "auto",
        }
    }
}

/// Memory of the place models live in: VRAM on a discrete GPU, else system memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemFacts {
    pub total: Option<u64>,
    pub free: Option<u64>,
    pub unified: bool,
    pub discrete_gpu: bool,
}

/// A loaded model as the tuner sees it: what `/api/ps` says plus what the agent knows.
#[derive(Debug, Clone, PartialEq)]
pub struct Loaded {
    pub name: String,
    pub size: u64,
    /// `None` when Ollama did not report it.
    pub size_vram: Option<u64>,
    pub context_length: Option<u32>,
    pub expires_at: Option<f64>,
    pub in_flight: u32,
    pub last_used: Option<f64>,
    pub served_by_barnraise: bool,
}

impl Loaded {
    /// Part of the model runs on the CPU: under `frac` of it is in GPU memory. Only meaningful
    /// on a machine with a GPU and when Ollama reported `size_vram`; otherwise nothing spills.
    fn spills(&self, frac: f64, has_gpu: bool) -> bool {
        has_gpu
            && self
                .size_vram
                .is_some_and(|v| (v as f64) < self.size as f64 * frac)
    }
}

/// One finished request.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub model: String,
    pub at: f64,
    /// Prompt plus output tokens.
    pub ctx_tokens: u32,
    pub ttfb: f64,
    pub tps: f64,
    /// Requests running when this one ran, itself included (1 = alone).
    pub in_flight: u32,
    /// Seconds it waited for a slot before it started.
    pub wait_s: f64,
}

/// What the pool would like for a model on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintKind {
    KeepHot,
    Release,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hint {
    pub machine: String,
    pub model: String,
    pub kind: HintKind,
    pub until: f64,
}

/// Finished requests kept: the last 200 within the last 60 minutes.
pub const HISTORY_MAX: usize = 200;
pub const HISTORY_SECS: f64 = 3600.0;

/// Recent finished requests, newest last.
#[derive(Debug, Clone, Default)]
pub struct History {
    samples: VecDeque<Sample>,
}

impl History {
    /// Add a finished request; entries beyond 200 or older than 60 minutes drop out.
    pub fn push(&mut self, s: Sample, now: f64) {
        self.samples.push_back(s);
        while self.samples.len() > HISTORY_MAX
            || self
                .samples
                .front()
                .is_some_and(|f| f.at < now - HISTORY_SECS)
        {
            self.samples.pop_front();
        }
    }
    /// The requests of the last 60 minutes before `now`.
    pub fn recent(&self, now: f64) -> Vec<&Sample> {
        self.samples
            .iter()
            .filter(|s| s.at >= now - HISTORY_SECS)
            .collect()
    }
    pub fn len(&self) -> usize {
        self.samples.len()
    }
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
}

/// A model this machine shares and has installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub name: String,
    pub size: u64,
}

/// Which OS the advice commands are written for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Os {
    #[default]
    Mac,
    Linux,
    Other,
}

/// Every number the rules use (spec 16, "Decisions and their rules").
#[derive(Debug, Clone)]
pub struct TuneCfg {
    pub reserve_min_unified: u64,
    pub reserve_frac_unified: f64,
    pub reserve_min_discrete: u64,
    pub reserve_frac_discrete: f64,
    pub hysteresis: f64,
    pub spill_frac: f64,
    pub default_slot_ctx: u32,
    pub slot_ctx_min_samples: usize,
    pub peff_min_samples: usize,
    pub peff_ratio: f64,
    pub peff_slack_s: f64,
    pub slot_wait_advice_s: f64,
    pub slot_wait_window_s: f64,
    pub parallel_advice_max: usize,
    pub keep_alive_min_s: f64,
    pub keep_alive_max_s: f64,
    pub keep_alive_tight_s: f64,
    /// Above this share of memory in use, keep-alive is never lengthened (the tight value applies).
    pub busy_mem_frac: f64,
    /// Above this share of memory in use the machine swaps.
    pub swap_mem_frac: f64,
    pub keep_hot_s: f64,
    pub keep_alive_min_requests: usize,
    pub idle_unload_s: f64,
    pub ctx_advice_above: u32,
    pub ctx_advice_ratio: f64,
    pub os: Os,
}

impl Default for TuneCfg {
    fn default() -> Self {
        Self {
            reserve_min_unified: 2 * GIB,
            reserve_frac_unified: 0.15,
            reserve_min_discrete: GIB,
            reserve_frac_discrete: 0.10,
            hysteresis: 1.25,
            spill_frac: 0.95,
            default_slot_ctx: 4096,
            slot_ctx_min_samples: 10,
            peff_min_samples: 5,
            peff_ratio: 1.5,
            peff_slack_s: 0.5,
            slot_wait_advice_s: 5.0,
            slot_wait_window_s: 600.0,
            parallel_advice_max: 4,
            keep_alive_min_s: 300.0,
            keep_alive_max_s: 3600.0,
            keep_alive_tight_s: 120.0,
            busy_mem_frac: 0.9,
            swap_mem_frac: 0.97,
            keep_hot_s: 1800.0,
            keep_alive_min_requests: 3,
            idle_unload_s: 60.0,
            ctx_advice_above: 4096,
            ctx_advice_ratio: 1.5,
            os: Os::default(),
        }
    }
}

pub struct TuneInput<'a> {
    pub mem: MemFacts,
    pub loaded: &'a [Loaded],
    /// Models installed here and shared (in the owner's list): the only ones that may be pre-loaded.
    pub installed: &'a [Installed],
    pub shapes: &'a HashMap<String, KvShape>,
    pub history: &'a History,
    /// The owner's most requests at once.
    pub ceiling: usize,
    /// The limit in force now.
    pub current_limit: usize,
    /// Whether the last decision found memory tight (for the hysteresis).
    pub was_tight: bool,
    pub hints: &'a [Hint],
    pub cfg: &'a TuneCfg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepAlive {
    Default,
    /// Seconds, never above 3600.
    Secs(u32),
}

/// What the tuner could do. There is no field for a model option, on purpose (ADR 0003).
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub limit: usize,
    pub keep_alive: Vec<(String, KeepAlive)>,
    pub unload: Vec<String>,
    pub preload: Vec<String>,
    pub advice: Vec<Advice>,
    pub tight: bool,
}

/// An action a person can approve with "Do it".
#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    KeepAlive(String, KeepAlive),
    Unload(String),
    Preload(String),
}

/// A recommendation a person carries out (or approves).
#[derive(Debug, Clone, PartialEq)]
pub struct Advice {
    /// Stable, so "Not now" can hide it.
    pub id: String,
    pub text: String,
    /// A command to copy, for settings that need a restart.
    pub command: Option<String>,
    /// What "Do it" runs; `None` for text-only advice.
    pub action: Option<Act>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub apply: Decision,
    pub advise: Vec<Advice>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OwnerState {
    pub paused: bool,
    pub idle_blocked: bool,
    pub off_schedule: bool,
    /// The owner's model list; `"*"` means every model.
    pub models: Vec<String>,
    /// The owner ceiling.
    pub ceiling: usize,
}

/// The model list allows this name (`"*"` allows every model).
fn listed(models: &[String], name: &str) -> bool {
    models.iter().any(|m| m == "*" || m == name)
}

fn reserve(mem: &MemFacts, cfg: &TuneCfg) -> u64 {
    let (floor, frac) = if mem.discrete_gpu {
        (cfg.reserve_min_discrete, cfg.reserve_frac_discrete)
    } else {
        (cfg.reserve_min_unified, cfg.reserve_frac_unified)
    };
    floor.max((mem.total.unwrap_or(0) as f64 * frac) as u64)
}

/// More than `swap_mem_frac` of memory is in use: the machine is swapping, every request runs far
/// slower, and an idle model goes at once rather than after a minute.
pub fn swapping(mem: &MemFacts, cfg: &TuneCfg) -> bool {
    match (mem.total, mem.free) {
        (Some(t), Some(f)) if t > 0 => 1.0 - f as f64 / t as f64 > cfg.swap_mem_frac,
        _ => false,
    }
}

/// More than `busy_mem_frac` of the memory models live in is in use.
fn busy_memory(i: &TuneInput, free: u64) -> bool {
    i.mem
        .total
        .is_some_and(|t| t > 0 && 1.0 - free as f64 / t as f64 > i.cfg.busy_mem_frac)
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// The 95th percentile (nearest rank).
fn p95(v: &mut [u32]) -> u32 {
    v.sort_unstable();
    v[(v.len() * 95).div_ceil(100).max(1) - 1]
}

/// Memory is short: below the reserve (until 1.25 x the reserve once it was), or a model runs
/// partly on the CPU while another idle model could give its memory back.
fn is_tight(i: &TuneInput, free: u64, reserve: u64) -> bool {
    let line = if i.was_tight {
        (reserve as f64 * i.cfg.hysteresis) as u64
    } else {
        reserve
    };
    let spill = i.loaded.iter().any(|a| {
        a.spills(i.cfg.spill_frac, i.mem.unified || i.mem.discrete_gpu)
            && i.loaded
                .iter()
                .any(|b| b.in_flight == 0 && b.name != a.name)
    });
    free < line || spill
}

/// The largest number of requests at once that did not queue inside Ollama, if the history shows
/// where they started to (`None`: no evidence, so the ceiling stands).
fn p_eff(h: &[&Sample], cfg: &TuneCfg) -> Option<usize> {
    let ttfb_at = |n: u32| -> Vec<f64> {
        h.iter()
            .filter(|s| s.in_flight == n)
            .map(|s| s.ttfb)
            .collect()
    };
    let mut alone = ttfb_at(1);
    if alone.len() < cfg.peff_min_samples {
        return None;
    }
    let limit = median(&mut alone) * cfg.peff_ratio + cfg.peff_slack_s;
    let top = h.iter().map(|s| s.in_flight).max().unwrap_or(1);
    let mut found = None;
    for n in 2..=top {
        let mut at = ttfb_at(n);
        if at.len() < cfg.peff_min_samples {
            continue;
        }
        if median(&mut at) > limit {
            return Some(n as usize - 1);
        }
        found = Some(n as usize);
    }
    found
}

fn slot_ctx(i: &TuneInput, recent: &[&Sample]) -> u32 {
    let mut ctx: Vec<u32> = recent.iter().map(|s| s.ctx_tokens).collect();
    let want = if ctx.len() < i.cfg.slot_ctx_min_samples {
        i.cfg.default_slot_ctx
    } else {
        p95(&mut ctx)
    };
    match i.loaded.iter().filter_map(|m| m.context_length).max() {
        Some(cap) => want.min(cap),
        None => want,
    }
    .max(1)
}

/// The command that sets Ollama server variables on this OS (they need a restart of Ollama).
fn env_command(os: Os, vars: &[(&str, String)]) -> String {
    match os {
        Os::Mac => {
            let set: Vec<String> = vars
                .iter()
                .map(|(k, v)| format!("launchctl setenv {k} {v}"))
                .collect();
            format!("{}   (then quit and reopen Ollama)", set.join("; "))
        }
        Os::Linux => {
            let lines: Vec<String> = vars
                .iter()
                .map(|(k, v)| format!("Environment=\"{k}={v}\""))
                .collect();
            format!(
                "sudo systemctl edit ollama.service   (add {})  then  sudo systemctl restart ollama",
                lines.join(" ")
            )
        }
        Os::Other => {
            let set: Vec<String> = vars.iter().map(|(k, v)| format!("{k}={v}")).collect();
            format!("{} ollama serve", set.join(" "))
        }
    }
}

fn advice(id: String, text: String, command: Option<String>) -> Advice {
    Advice {
        id,
        text,
        command,
        action: None,
    }
}

/// Keep-alive in seconds from the gaps between a model's requests: 2 x p90, 300 to 3600 s.
/// `None` under 3 requests (Ollama's own default applies).
fn keep_alive_from_gaps(at: &mut [f64], cfg: &TuneCfg) -> Option<f64> {
    if at.len() < cfg.keep_alive_min_requests {
        return None;
    }
    at.sort_by(f64::total_cmp);
    let mut gaps: Vec<f64> = at.windows(2).map(|w| w[1] - w[0]).collect();
    gaps.sort_by(f64::total_cmp);
    let p90 = gaps[(gaps.len() * 9).div_ceil(10).max(1) - 1];
    Some((2.0 * p90).clamp(cfg.keep_alive_min_s, cfg.keep_alive_max_s))
}

/// Per-request keep-alive for each model barnraise serves: from its gaps, shorter when memory is
/// tight or the pool wants the memory back, longer when the pool wants it kept hot.
fn keep_alives(
    i: &TuneInput,
    recent: &[&Sample],
    now: f64,
    tight: bool,
    preload: &[String],
) -> Vec<(String, KeepAlive)> {
    let cfg = i.cfg;
    let hinted = |m: &str, kind| {
        i.hints
            .iter()
            .any(|h| h.model == m && h.kind == kind && h.until > now)
    };
    let mut models: Vec<&str> = recent.iter().map(|s| s.model.as_str()).collect();
    models.extend(
        i.loaded
            .iter()
            .filter(|m| m.served_by_barnraise)
            .map(|m| m.name.as_str()),
    );
    models.extend(preload.iter().map(String::as_str));
    models.sort_unstable();
    models.dedup();
    let mut out = vec![];
    for m in models {
        let mut at: Vec<f64> = recent
            .iter()
            .filter(|s| s.model == m)
            .map(|s| s.at)
            .collect();
        let mut v = keep_alive_from_gaps(&mut at, cfg).unwrap_or(cfg.keep_alive_min_s);
        if tight || hinted(m, HintKind::Release) {
            v = v.min(cfg.keep_alive_tight_s);
        } else if hinted(m, HintKind::KeepHot) {
            v = v.max(cfg.keep_hot_s);
        }
        let v = v.min(cfg.keep_alive_max_s);
        if (v - cfg.keep_alive_min_s).abs() > f64::EPSILON {
            out.push((m.to_string(), KeepAlive::Secs(v.round() as u32)));
        }
    }
    out
}

/// The one idle model to unload when memory is tight: least recently used, then the largest, among
/// those whose memory brings `free` back over the reserve with the hysteresis margin (a smaller one
/// would only be reloaded for nothing, and be unloaded again at the next tick).
fn unload_choice(i: &TuneInput, now: f64, free: u64, reserve: u64) -> Option<String> {
    let kept = |m: &str| {
        i.hints
            .iter()
            .any(|h| h.model == m && h.kind == HintKind::KeepHot && h.until > now)
    };
    i.loaded
        .iter()
        .filter(|m| m.in_flight == 0 && m.served_by_barnraise && !kept(&m.name))
        .filter(|m| free.saturating_add(m.size) as f64 >= reserve as f64 * i.cfg.hysteresis)
        .filter_map(|m| Some((m, m.last_used?)))
        .filter(|(_, used)| swapping(&i.mem, i.cfg) || now - used >= i.cfg.idle_unload_s)
        .min_by(|(a, ua), (b, ub)| {
            ua.total_cmp(ub)
                .then(b.size.cmp(&a.size))
                .then(a.name.cmp(&b.name))
        })
        .map(|(m, _)| m.name.clone())
}

/// One installed model the pool wants hot but that is not loaded, when it fits with the reserve to spare.
fn preload_choice(
    i: &TuneInput,
    now: f64,
    free: u64,
    reserve: u64,
    slot_ctx: u32,
) -> Option<String> {
    i.installed
        .iter()
        .filter(|m| {
            i.hints
                .iter()
                .any(|h| h.model == m.name && h.kind == HintKind::KeepHot && h.until > now)
                && !i.loaded.iter().any(|l| l.name == m.name)
        })
        .filter(|m| {
            let kv =
                kv_per_token(i.shapes.get(&m.name).copied()).saturating_mul(u64::from(slot_ctx));
            free.saturating_sub(m.size.saturating_add(kv)) >= reserve
                && free > m.size.saturating_add(kv)
        })
        .map(|m| m.name.clone())
        .min()
}

fn tight_advice(i: &TuneInput, slot_ctx: u32, has_candidate: bool) -> Vec<Advice> {
    let mut out = vec![];
    if !has_candidate {
        out.push(advice(
            "tight-nothing-to-unload".into(),
            "Memory is short and nothing barnraise started can be unloaded; other programs use it."
                .into(),
            None,
        ));
    }
    let loaded_ctx = i
        .loaded
        .iter()
        .filter_map(|m| m.context_length)
        .max()
        .unwrap_or(0);
    if loaded_ctx > i.cfg.ctx_advice_above {
        out.push(advice(
            "ollama-kv-q8".into(),
            "Memory is short and the context is large. Turn on flash attention and an 8-bit cache (about half the cache memory), then restart Ollama.".into(),
            Some(env_command(
                i.cfg.os,
                &[
                    ("OLLAMA_FLASH_ATTENTION", "1".into()),
                    ("OLLAMA_KV_CACHE_TYPE", "q8_0".into()),
                ],
            )),
        ));
    }
    if f64::from(loaded_ctx) > f64::from(slot_ctx) * i.cfg.ctx_advice_ratio {
        let n = slot_ctx.div_ceil(1024) * 1024;
        out.push(advice(
            format!("ollama-context-{n}"),
            format!(
                "Requests need about {slot_ctx} tokens but the loaded context is {loaded_ctx}. Set OLLAMA_CONTEXT_LENGTH={n} and restart Ollama."
            ),
            Some(env_command(i.cfg.os, &[("OLLAMA_CONTEXT_LENGTH", n.to_string())])),
        ));
    }
    out
}

fn hidden_memory_advice() -> Advice {
    advice(
        "memory-hidden".into(),
        "Your free memory is hidden or unreadable, so the tuner does nothing (memory is hidden: no parallel limit, keep-alive, unloading or loading).".into(),
        None,
    )
}

pub fn decide(i: &TuneInput, now: f64) -> Decision {
    let ceiling = i.ceiling.max(1);
    let current = i.current_limit.clamp(1, ceiling);
    let recent = i.history.recent(now);
    let Some(free) = i.mem.free else {
        return Decision {
            limit: current,
            keep_alive: vec![],
            unload: vec![],
            preload: vec![],
            advice: vec![hidden_memory_advice()],
            tight: false,
        };
    };
    let reserve = reserve(&i.mem, i.cfg);
    let tight = is_tight(i, free, reserve);

    let per_token = i
        .loaded
        .iter()
        .map(|m| kv_per_token(i.shapes.get(&m.name).copied()))
        .max()
        .unwrap_or(KV_BYTES_PER_TOKEN);
    let slot_ctx = slot_ctx(i, &recent);
    let slot_kv = per_token.saturating_mul(u64::from(slot_ctx)).max(1);
    let mem_slots = 1 + (free.saturating_sub(reserve) / slot_kv) as usize;
    let evidence = p_eff(&recent, i.cfg);

    let limit = if tight {
        1
    } else if recent.is_empty() {
        current
    } else {
        let want = mem_slots.min(evidence.unwrap_or(ceiling)).clamp(1, ceiling);
        match want.cmp(&current) {
            std::cmp::Ordering::Greater => current + 1,
            std::cmp::Ordering::Less => current - 1,
            std::cmp::Ordering::Equal => current,
        }
    };

    let mut notes = vec![];
    if let Some(p) = evidence {
        let waited = recent
            .iter()
            .any(|s| s.at >= now - i.cfg.slot_wait_window_s && s.wait_s > i.cfg.slot_wait_advice_s);
        let n = mem_slots.min(i.cfg.parallel_advice_max);
        if n > p && waited {
            notes.push(advice(
                format!("ollama-parallel-{n}"),
                format!(
                    "Memory allows {n} requests at once but Ollama runs only {p}. Set OLLAMA_NUM_PARALLEL={n} and restart Ollama."
                ),
                Some(env_command(i.cfg.os, &[("OLLAMA_NUM_PARALLEL", n.to_string())])),
            ));
        }
    }

    let unload: Vec<String> = if tight {
        unload_choice(i, now, free, reserve).into_iter().collect()
    } else {
        vec![]
    };
    if tight {
        notes.extend(tight_advice(i, slot_ctx, !unload.is_empty()));
    }
    let preload: Vec<String> = if tight {
        vec![]
    } else {
        preload_choice(i, now, free, reserve, slot_ctx)
            .into_iter()
            .collect()
    };
    Decision {
        limit,
        keep_alive: keep_alives(i, &recent, now, tight || busy_memory(i, free), &preload),
        unload,
        preload,
        advice: notes,
        tight,
    }
}

pub fn idle(ceiling: usize, advice: Vec<Advice>) -> Decision {
    Decision {
        limit: ceiling,
        keep_alive: vec![],
        unload: vec![],
        preload: vec![],
        advice,
        tight: false,
    }
}

/// The actions of a decision as cards a person can approve (or, when blocked, only read).
fn as_advice(d: &Decision, can_do: bool) -> Vec<Advice> {
    let card = |id: String, text: String, act: Act| Advice {
        id,
        text,
        command: None,
        action: can_do.then_some(act),
    };
    let mut out = vec![];
    for (m, k) in &d.keep_alive {
        if let KeepAlive::Secs(s) = k {
            out.push(card(
                format!("keep-alive:{m}:{s}"),
                format!(
                    "Keep {m} loaded for {} min after its last request.",
                    s.div_ceil(60)
                ),
                Act::KeepAlive(m.clone(), *k),
            ));
        }
    }
    for m in &d.unload {
        out.push(card(
            format!("unload:{m}"),
            format!("Unload {m}: memory is short and it is idle."),
            Act::Unload(m.clone()),
        ));
    }
    for m in &d.preload {
        out.push(card(
            format!("preload:{m}"),
            format!("Load {m} now: the pool would like it ready here and memory allows it."),
            Act::Preload(m.clone()),
        ));
    }
    out
}

impl Plan {
    /// Nothing to apply, nothing to say: the limit is the ceiling.
    pub fn none(ceiling: usize) -> Plan {
        Plan {
            apply: idle(ceiling.max(1), vec![]),
            advise: vec![],
        }
    }
}

pub fn gate(d: Decision, mode: Mode, owner: &OwnerState) -> Plan {
    let ceiling = owner.ceiling.max(1);
    if mode == Mode::Off {
        return Plan {
            apply: idle(ceiling, vec![]),
            advise: vec![],
        };
    }
    let blocked = owner.paused || owner.idle_blocked || owner.off_schedule;
    if mode == Mode::Auto && !blocked {
        let ok = |m: &String| listed(&owner.models, m);
        let apply = Decision {
            limit: d.limit.clamp(1, ceiling),
            keep_alive: d
                .keep_alive
                .iter()
                .filter(|(m, _)| ok(m))
                .cloned()
                .collect(),
            unload: d.unload.iter().filter(|m| ok(m)).cloned().collect(),
            preload: d.preload.iter().filter(|m| ok(m)).cloned().collect(),
            advice: vec![],
            tight: d.tight,
        };
        return Plan {
            apply,
            advise: d.advice,
        };
    }
    let mut advise = d.advice.clone();
    if d.limit < ceiling {
        advise.push(advice(
            format!("limit:{}", d.limit),
            format!(
                "Memory and Ollama's speed fit {} requests at once; your ceiling is {ceiling}. In Auto the tuner would keep to {}.",
                d.limit, d.limit
            ),
            None,
        ));
    }
    advise.extend(as_advice(&d, !blocked));
    Plan {
        apply: idle(ceiling, vec![]),
        advise,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MEM16: u64 = 16 * GIB;

    struct Rig {
        mem: MemFacts,
        loaded: Vec<Loaded>,
        installed: Vec<Installed>,
        hints: Vec<Hint>,
        shapes: HashMap<String, KvShape>,
        history: History,
        ceiling: usize,
        current: usize,
        was_tight: bool,
        cfg: TuneCfg,
    }

    impl Rig {
        /// 16 GiB unified Mac, ceiling 8, limit 4, with enough history to count as evidence.
        fn new(free: u64) -> Rig {
            let mut r = Rig {
                mem: MemFacts {
                    total: Some(MEM16),
                    free: Some(free),
                    unified: true,
                    discrete_gpu: false,
                },
                loaded: vec![],
                installed: vec![],
                hints: vec![],
                shapes: HashMap::new(),
                history: History::default(),
                ceiling: 8,
                current: 4,
                was_tight: false,
                cfg: TuneCfg::default(),
            };
            r.samples(1, 5, 0.5, 0.0); // some evidence, all fast
            r
        }
        /// `n` requests that ran with `inflight` at once, with this time to first token.
        fn samples(&mut self, inflight: u32, n: usize, ttfb: f64, wait_s: f64) {
            for k in 0..n {
                self.history.push(
                    Sample {
                        model: "m".into(),
                        at: 900.0 + k as f64,
                        ctx_tokens: 1000,
                        ttfb,
                        tps: 20.0,
                        in_flight: inflight,
                        wait_s,
                    },
                    1000.0,
                );
            }
        }
        fn decide(&self) -> Decision {
            self.decide_at(1000.0)
        }
        fn decide_at(&self, now: f64) -> Decision {
            decide(
                &TuneInput {
                    mem: self.mem,
                    loaded: &self.loaded,
                    installed: &self.installed,
                    shapes: &self.shapes,
                    history: &self.history,
                    ceiling: self.ceiling,
                    current_limit: self.current,
                    was_tight: self.was_tight,
                    hints: &self.hints,
                    cfg: &self.cfg,
                },
                now,
            )
        }
    }

    fn owner() -> OwnerState {
        OwnerState {
            paused: false,
            idle_blocked: false,
            off_schedule: false,
            models: vec!["*".into()],
            ceiling: 8,
        }
    }

    #[test]
    fn tight_edges_and_hysteresis() {
        // reserve on 16 GiB unified = max(2 GiB, 15%) = 2.4 GiB
        let reserve = (MEM16 as f64 * 0.15) as u64;
        let mut r = Rig::new(reserve - 1);
        assert!(r.decide().tight, "one byte below the reserve is tight");
        r.mem.free = Some(reserve);
        assert!(!r.decide().tight, "at the reserve is not tight");
        r.was_tight = true;
        r.mem.free = Some((reserve as f64 * 1.25) as u64 - 1);
        assert!(r.decide().tight, "stays tight below 1.25 x reserve");
        r.mem.free = Some((reserve as f64 * 1.25) as u64 + 1);
        assert!(!r.decide().tight, "relaxes at 1.25 x reserve");
        // small machine: the 2 GiB floor wins over 15%
        let mut s = Rig::new(2 * GIB - 1);
        s.mem.total = Some(8 * GIB);
        assert!(s.decide().tight);
        s.mem.free = Some(2 * GIB);
        assert!(!s.decide().tight);
        // discrete GPU: max(1 GiB, 10% of VRAM) = 2.4 GiB on 24 GiB
        let mut g = Rig::new(2 * GIB);
        g.mem = MemFacts {
            total: Some(24 * GIB),
            free: Some(2 * GIB),
            unified: false,
            discrete_gpu: true,
        };
        assert!(g.decide().tight);
        g.mem.free = Some(3 * GIB);
        assert!(!g.decide().tight);
        // a spilling model with another idle model counts as tight too
        let mut sp = Rig::new(10 * GIB);
        let m = |n: &str, vram| Loaded {
            name: n.into(),
            size: 100,
            size_vram: Some(vram),
            context_length: None,
            expires_at: None,
            in_flight: 0,
            last_used: Some(0.0),
            served_by_barnraise: true,
        };
        sp.loaded = vec![m("a", 94), m("b", 100)];
        assert!(sp.decide().tight);
        sp.loaded = vec![m("a", 94)];
        assert!(!sp.decide().tight, "no other idle model, nothing to free");
    }

    #[test]
    fn cpu_only_machine_is_not_spilling() {
        let m = |n: &str, vram| Loaded {
            name: n.into(),
            size: 100,
            size_vram: vram,
            context_length: None,
            expires_at: None,
            in_flight: 0,
            last_used: Some(0.0),
            served_by_barnraise: true,
        };
        // no GPU at all: size_vram 0 is how Ollama reports a model that lives in system memory
        let mut c = Rig::new(10 * GIB);
        c.mem.unified = false;
        c.loaded = vec![m("a", Some(0)), m("b", Some(0))];
        assert!(!c.decide().tight, "CPU-only is not spilling");
        // a GPU machine whose Ollama did not report size_vram: unknown is not a spill
        let mut u = Rig::new(10 * GIB);
        u.loaded = vec![m("a", None), m("b", None)];
        assert!(!u.decide().tight, "unreported size_vram is not a spill");
        // a GPU machine with a reported partial offload still is
        let mut g = Rig::new(10 * GIB);
        g.loaded = vec![m("a", Some(94)), m("b", Some(100))];
        assert!(g.decide().tight);
    }

    #[test]
    fn mem_slots_table() {
        // 512 MiB a slot (fallback KV 131072 x 4096 tokens), reserve 2.4 GiB
        let reserve = (MEM16 as f64 * 0.15) as u64;
        let at = |extra: u64, current: usize| {
            let mut r = Rig::new(reserve + extra);
            r.current = current;
            r.decide().limit
        };
        // current 1 steps up by one toward mem_slots
        assert_eq!(at(0, 1), 1, "mem_slots = 1");
        assert_eq!(at(GIB / 2 - 1, 1), 1, "a bit under a slot is still 1");
        assert_eq!(at(GIB / 2, 1), 2, "mem_slots = 2");
        assert_eq!(at(6 * GIB, 1), 2, "13 slots allowed, one step up");
        // current 6 steps down by one toward mem_slots = 2
        assert_eq!(at(GIB / 2, 6), 5);
        // the context of requests shrinks the slot: p95 ctx 1000 tokens with 10+ samples
        let mut r = Rig::new(reserve + GIB / 2);
        r.current = 1;
        r.samples(1, 10, 0.5, 0.0);
        assert_eq!(
            r.decide().limit,
            2,
            "ctx p95 = 1000 -> slot 125 MiB -> many slots"
        );
        // a known model shape sets KV per token
        let mut r = Rig::new(reserve + GIB / 2);
        r.current = 1;
        r.shapes.insert(
            "big".into(),
            KvShape {
                layers: 80,
                kv_heads: 8,
                head_dim: 128,
            },
        );
        r.loaded = vec![Loaded {
            name: "big".into(),
            size: GIB,
            size_vram: Some(GIB),
            context_length: None,
            expires_at: None,
            in_flight: 1,
            last_used: Some(999.0),
            served_by_barnraise: true,
        }];
        // 4 x 80 x 8 x 128 = 327_680 B/token x 4096 = 1.25 GiB a slot; 0.5 GiB left over: 1 slot
        assert_eq!(r.decide().limit, 1);
    }

    #[test]
    fn p_eff_caps_limit() {
        let reserve = (MEM16 as f64 * 0.15) as u64;
        let mut r = Rig::new(reserve + 8 * GIB); // memory allows many
        r.current = 6;
        r.samples(2, 5, 0.9, 0.0); // 2 at once: 0.9 <= 1.5 x 0.5 + 0.5 = 1.25, fine
        r.samples(3, 5, 1.4, 0.0); // 3 at once: 1.4 > 1.25, queueing inside Ollama
        assert_eq!(
            r.decide().limit,
            5,
            "p_eff = 2, steps down one at a time from 6"
        );
        r.current = 2;
        assert_eq!(r.decide().limit, 2, "holds at p_eff");
        // four samples are not evidence
        let mut r = Rig::new(reserve + 8 * GIB);
        r.current = 2;
        r.samples(3, 4, 5.0, 0.0);
        assert_eq!(
            r.decide().limit,
            3,
            "no evidence at 3: the ceiling rules, one step up"
        );
    }

    #[test]
    fn limit_within_ceiling_one_step() {
        let reserve = (MEM16 as f64 * 0.15) as u64;
        let mut r = Rig::new(reserve + 20 * GIB);
        r.ceiling = 3;
        r.current = 9; // owner lowered the ceiling below the running limit
        assert_eq!(r.decide().limit, 3);
        r.current = 2;
        assert_eq!(r.decide().limit, 3);
        r.current = 3;
        assert_eq!(r.decide().limit, 3, "never above the ceiling");
        // tight drops to 1 at once
        let mut t = Rig::new(reserve - 1);
        t.current = 6;
        assert_eq!(t.decide().limit, 1);
        // a ceiling of 1 stays 1
        let mut one = Rig::new(reserve + 20 * GIB);
        one.ceiling = 1;
        one.current = 1;
        assert_eq!(one.decide().limit, 1);
        // empty history: nothing to learn from, the limit stays
        let mut e = Rig::new(reserve + 20 * GIB);
        e.history = History::default();
        e.current = 4;
        assert_eq!(e.decide().limit, 4);
    }

    #[test]
    fn hidden_memory_no_action() {
        let mut r = Rig::new(0);
        r.mem.free = None;
        r.current = 3;
        let d = r.decide();
        assert_eq!(d.limit, 3);
        assert!(d.keep_alive.is_empty() && d.unload.is_empty() && d.preload.is_empty());
        assert!(!d.tight);
        assert_eq!(d.advice.len(), 1);
        assert!(
            d.advice[0].text.contains("memory is hidden"),
            "{}",
            d.advice[0].text
        );
        assert_eq!(d.advice[0].action, None);
    }

    #[test]
    fn hidden_memory_no_keep_alive_either() {
        let mut r = Rig::new(0);
        r.mem.free = None;
        for k in 0..4 {
            r.history.push(
                Sample {
                    model: "m".into(),
                    at: 100.0 + 400.0 * f64::from(k),
                    ctx_tokens: 100,
                    ttfb: 0.5,
                    tps: 20.0,
                    in_flight: 1,
                    wait_s: 0.0,
                },
                1000.0,
            );
        }
        assert!(
            r.decide().keep_alive.is_empty(),
            "the tuner does nothing on memory it cannot see: {:?}",
            r.decide().keep_alive
        );
    }

    #[test]
    fn busy_memory_never_lengthens_keep_alive() {
        let keep = |free: u64| {
            let mut r = Rig::new(free);
            // a small reserve, so that tight does not already cover it
            (r.cfg.reserve_min_unified, r.cfg.reserve_frac_unified) = (0, 0.01);
            for k in 0..4 {
                r.history.push(
                    Sample {
                        model: "m".into(),
                        at: 100.0 + 400.0 * f64::from(k),
                        ctx_tokens: 100,
                        ttfb: 0.5,
                        tps: 20.0,
                        in_flight: 1,
                        wait_s: 0.0,
                    },
                    1000.0,
                );
            }
            r.decide().keep_alive
        };
        // 16 GiB, 8 GiB free: gaps say 800 s, and that stands
        assert_eq!(keep(8 * GIB), vec![("m".to_string(), KeepAlive::Secs(800))]);
        // 85% used is allowed; 95% used gets the tight value
        assert_eq!(
            keep(MEM16 * 15 / 100),
            vec![("m".to_string(), KeepAlive::Secs(800))]
        );
        assert_eq!(
            keep(MEM16 * 5 / 100),
            vec![("m".to_string(), KeepAlive::Secs(120))]
        );
    }

    #[test]
    fn swapping_frees_an_idle_model_at_once() {
        let m = |n: &str, last| Loaded {
            name: n.into(),
            size: 4 * GIB,
            size_vram: Some(4 * GIB),
            context_length: None,
            expires_at: None,
            in_flight: 0,
            last_used: Some(last),
            served_by_barnraise: true,
        };
        // 1.5% free of 16 GiB: tight and swapping; "a" was used 5 s ago, "b" is running
        let mut r = Rig::new(MEM16 * 15 / 1000);
        let mut b = m("b", 999.0);
        b.in_flight = 1;
        r.loaded = vec![m("a", 995.0), b];
        assert_eq!(r.decide().unload, vec!["a".to_string()]);
        // tight but not swapping (4% free): a model used 5 s ago stays
        let mut t = Rig::new(MEM16 * 4 / 100);
        t.loaded = vec![m("a", 995.0)];
        assert!(t.decide().tight && t.decide().unload.is_empty());
        t.loaded = vec![m("a", 900.0)];
        assert_eq!(t.decide().unload, vec!["a".to_string()]);
    }

    #[test]
    fn advice_parallel_command() {
        let reserve = (MEM16 as f64 * 0.15) as u64;
        let mut r = Rig::new(reserve + 8 * GIB);
        r.samples(2, 5, 0.9, 0.0);
        r.samples(3, 5, 1.4, 0.0); // p_eff = 2
        assert!(r.decide().advice.is_empty(), "nobody waited: no advice");
        r.samples(2, 1, 0.9, 6.0); // a request waited 6 s for a slot
        let d = r.decide();
        assert_eq!(d.advice.len(), 1);
        let a = &d.advice[0];
        assert!(
            a.text.contains("OLLAMA_NUM_PARALLEL=4"),
            "N capped at 4: {}",
            a.text
        );
        let c = a.command.as_deref().unwrap();
        assert!(c.contains("launchctl setenv OLLAMA_NUM_PARALLEL 4"), "{c}");
        r.cfg.os = Os::Linux;
        let c = r.decide().advice[0].command.clone().unwrap();
        assert!(c.contains("systemctl"), "{c}");
        // a wait that is more than 10 minutes old does not count
        r.cfg.os = Os::Mac;
        let mut old = Rig::new(reserve + 8 * GIB);
        old.samples(2, 5, 0.9, 0.0);
        old.samples(3, 5, 1.4, 0.0);
        old.history.push(
            Sample {
                model: "m".into(),
                at: 100.0,
                ctx_tokens: 1000,
                ttfb: 0.9,
                tps: 20.0,
                in_flight: 2,
                wait_s: 9.0,
            },
            1000.0,
        );
        assert!(old.decide().advice.is_empty());
        // memory that allows no more than Ollama runs: nothing to advise
        let mut tight_mem = Rig::new(reserve + GIB / 2); // mem_slots = 2
        tight_mem.cfg.slot_ctx_min_samples = 1000; // keep the 4096-token default slot
        tight_mem.samples(2, 5, 0.9, 6.0);
        tight_mem.samples(3, 5, 1.4, 6.0);
        assert!(tight_mem.decide().advice.is_empty());
    }

    fn sample_decision() -> Decision {
        Decision {
            limit: 2,
            keep_alive: vec![("m".into(), KeepAlive::Secs(600))],
            unload: vec!["old".into()],
            preload: vec!["next".into()],
            advice: vec![Advice {
                id: "x".into(),
                text: "t".into(),
                command: Some("cmd".into()),
                action: None,
            }],
            tight: true,
        }
    }

    #[test]
    fn gate_modes_table() {
        let o = owner();
        let off = gate(sample_decision(), Mode::Off, &o);
        assert_eq!(off.apply.limit, 8, "Off restores the ceiling");
        assert!(
            off.apply.keep_alive.is_empty()
                && off.apply.unload.is_empty()
                && off.apply.preload.is_empty()
        );
        assert!(off.advise.is_empty(), "Off shows nothing");

        let sug = gate(sample_decision(), Mode::Suggest, &o);
        assert_eq!(sug.apply.limit, 8, "Suggest changes nothing");
        assert!(
            sug.apply.keep_alive.is_empty()
                && sug.apply.unload.is_empty()
                && sug.apply.preload.is_empty()
        );
        let ids: Vec<&str> = sug.advise.iter().map(|a| a.id.as_str()).collect();
        assert!(ids.contains(&"x"), "decision advice stays");
        assert!(
            ids.contains(&"limit:2"),
            "a lower limit is advice, not a change: {ids:?}"
        );
        let unload = sug
            .advise
            .iter()
            .find(|a| a.action == Some(Act::Unload("old".into())));
        assert!(unload.is_some(), "an unload becomes a Do it card");
        assert!(
            sug.advise
                .iter()
                .any(|a| a.action == Some(Act::Preload("next".into())))
        );
        assert!(sug.advise.iter().any(
            |a| matches!(&a.action, Some(Act::KeepAlive(m, KeepAlive::Secs(600))) if m == "m")
        ));

        let auto = gate(sample_decision(), Mode::Auto, &o);
        let mut want = sample_decision();
        want.advice.clear(); // advice that needs a person goes to `advise`
        assert_eq!(auto.apply, want);
        assert_eq!(auto.advise.len(), 1, "only the advice that needs a person");
    }

    #[test]
    fn gate_owner_state() {
        for (paused, idle, sched) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let o = OwnerState {
                paused,
                idle_blocked: idle,
                off_schedule: sched,
                ..owner()
            };
            for mode in [Mode::Suggest, Mode::Auto] {
                let p = gate(sample_decision(), mode, &o);
                assert!(
                    p.apply.keep_alive.is_empty()
                        && p.apply.unload.is_empty()
                        && p.apply.preload.is_empty(),
                    "{mode:?}"
                );
                assert_eq!(p.apply.limit, 8);
                assert!(
                    p.advise.iter().all(|a| a.action.is_none()),
                    "no Do it while blocked"
                );
            }
        }
        // models outside the owner's list are never acted on, whatever decide said
        let o = OwnerState {
            models: vec!["m".into(), "next".into()],
            ..owner()
        };
        let p = gate(sample_decision(), Mode::Auto, &o);
        assert!(p.apply.unload.is_empty(), "old is not in the list");
        assert_eq!(p.apply.preload, vec!["next".to_string()]);
    }

    #[test]
    fn decision_has_no_options_field() {
        // Exhaustive destructuring: adding a field (for example a model option) breaks this test.
        let Decision {
            limit: _,
            keep_alive: _,
            unload: _,
            preload: _,
            advice: _,
            tight: _,
        } = sample_decision();
        let Plan {
            apply: _,
            advise: _,
        } = gate(sample_decision(), Mode::Auto, &owner());
        let _ = KV_BYTES_PER_TOKEN;
        let _ = kv_per_token(None);
    }

    // ---- tuner-03: keep-alive, unload, pre-load --------------------------------------

    fn req(model: &str, at: f64) -> Sample {
        Sample {
            model: model.into(),
            at,
            ctx_tokens: 1000,
            ttfb: 0.5,
            tps: 20.0,
            in_flight: 1,
            wait_s: 0.0,
        }
    }

    fn loaded(name: &str, size: u64, last_used: f64, in_flight: u32, served: bool) -> Loaded {
        Loaded {
            name: name.into(),
            size,
            size_vram: Some(size),
            context_length: None,
            expires_at: None,
            in_flight,
            last_used: Some(last_used),
            served_by_barnraise: served,
        }
    }

    fn hint(model: &str, kind: HintKind) -> Hint {
        Hint {
            machine: "me".into(),
            model: model.into(),
            kind,
            until: 5000.0,
        }
    }

    /// A rig with an empty history for one model "a" asked at these times.
    fn rig_with(free: u64, model: &str, at: &[f64]) -> Rig {
        let mut r = Rig::new(free);
        r.history = History::default();
        for t in at {
            r.history.push(req(model, *t), 1000.0);
        }
        r
    }

    fn keep(d: &Decision, m: &str) -> Option<KeepAlive> {
        d.keep_alive.iter().find(|(n, _)| n == m).map(|(_, k)| *k)
    }

    #[test]
    fn keepalive_from_gaps() {
        let ample = 12 * GIB;
        // fewer than 3 requests: Default (nothing to say)
        assert_eq!(
            keep(&rig_with(ample, "a", &[100.0, 700.0]).decide(), "a"),
            None
        );
        // four requests with gaps of 600 s: 2 x p90 = 1200 s
        let mut r = rig_with(ample, "a", &[]);
        for k in 0..4 {
            r.history.push(req("a", 600.0 * f64::from(k)), 1800.0);
        }
        assert_eq!(keep(&r.decide_at(1900.0), "a"), Some(KeepAlive::Secs(1200)));
        // short gaps: 2 x 10 s is under 300 s, which is the default, so no entry
        let mut busy = rig_with(ample, "a", &[]);
        for k in 0..5 {
            busy.history
                .push(req("a", 1800.0 + 10.0 * k as f64), 1850.0);
        }
        assert_eq!(keep(&busy.decide_at(1900.0), "a"), None);
        // a long gap clamps at 3600 s (gaps 300 and 2200: 2 x 2200 is over an hour)
        let mut slow = rig_with(ample, "a", &[]);
        for t in [3000.0, 3300.0, 5500.0] {
            slow.history.push(req("a", t), 5500.0);
        }
        assert_eq!(
            slow.decide_at(6000.0).keep_alive,
            vec![("a".to_string(), KeepAlive::Secs(3600))]
        );
        // requests older than 60 minutes do not count
        assert_eq!(keep(&r.decide_at(1800.0 + 3601.0), "a"), None);
    }

    #[test]
    fn keepalive_tight_and_hints() {
        let reserve = (MEM16 as f64 * 0.15) as u64;
        let mk = |free: u64| {
            let mut r = Rig::new(free);
            r.history = History::default();
            for k in 0..4 {
                r.history.push(req("a", 100.0 + 600.0 * k as f64), 1900.0);
            }
            r.history.push(req("zzz", 1900.0), 1900.0);
            r
        };
        let run = |r: &Rig| r.decide_at(1950.0);
        let base = mk(reserve + 8 * GIB);
        assert_eq!(keep(&run(&base), "a"), Some(KeepAlive::Secs(1200)));
        // tight caps at 120 s
        let tight = mk(reserve - 1);
        assert_eq!(keep(&run(&tight), "a"), Some(KeepAlive::Secs(120)));
        // KeepHot raises to at least 1800 s when not tight
        let mut hot = mk(reserve + 8 * GIB);
        hot.hints = vec![hint("a", HintKind::KeepHot)];
        assert_eq!(keep(&run(&hot), "a"), Some(KeepAlive::Secs(1800)));
        // ... but not when tight
        let mut hot_tight = mk(reserve - 1);
        hot_tight.hints = vec![hint("a", HintKind::KeepHot)];
        assert_eq!(keep(&run(&hot_tight), "a"), Some(KeepAlive::Secs(120)));
        // Release caps at 120 s, also for a model with a long keep-alive
        let mut rel = mk(reserve + 8 * GIB);
        rel.hints = vec![hint("a", HintKind::Release)];
        assert_eq!(keep(&run(&rel), "a"), Some(KeepAlive::Secs(120)));
        // an expired hint is ignored
        let mut old = mk(reserve + 8 * GIB);
        old.hints = vec![Hint {
            until: 1900.0,
            ..hint("a", HintKind::Release)
        }];
        assert_eq!(keep(&run(&old), "a"), Some(KeepAlive::Secs(1200)));
        // never above 3600
        let mut cap = mk(reserve + 8 * GIB);
        cap.hints = vec![hint("a", HintKind::KeepHot)];
        for d in [run(&cap), run(&base), run(&tight)] {
            assert!(
                d.keep_alive
                    .iter()
                    .all(|(_, k)| matches!(k, KeepAlive::Secs(s) if *s <= 3600))
            );
        }
    }

    #[test]
    fn unload_choice_order() {
        let reserve = (MEM16 as f64 * 0.15) as u64;
        let mut r = Rig::new(reserve - 1);
        r.loaded = vec![
            loaded("recent", 4 * GIB, 990.0, 0, true), // used 10 s ago: too fresh
            loaded("old-small", 2 * GIB, 100.0, 0, true),
            loaded("old-big", 6 * GIB, 100.0, 0, true), // ties on use: the largest
            loaded("older", 2 * GIB, 50.0, 0, true),    // least recently used wins over size
        ];
        assert_eq!(r.decide().unload, vec!["older".to_string()]);
        r.loaded.retain(|m| m.name != "older");
        assert_eq!(
            r.decide().unload,
            vec!["old-big".to_string()],
            "tie on last use: largest"
        );
        r.loaded.retain(|m| m.name != "old-big");
        assert_eq!(r.decide().unload, vec!["old-small".to_string()]);
        // one at most, and none while memory is fine
        let mut ok = Rig::new(reserve + 4 * GIB);
        ok.loaded = vec![loaded("old", 4 * GIB, 100.0, 0, true)];
        assert!(ok.decide().unload.is_empty(), "only when tight");
        // the pool wants it hot: skipped
        let mut hot = Rig::new(reserve - 1);
        hot.loaded = vec![
            loaded("old", 4 * GIB, 100.0, 0, true),
            loaded("also", 2 * GIB, 200.0, 0, true),
        ];
        hot.hints = vec![hint("old", HintKind::KeepHot)];
        assert_eq!(hot.decide().unload, vec!["also".to_string()]);
    }

    #[test]
    fn unload_must_relieve() {
        let reserve = (MEM16 as f64 * 0.15) as u64;
        // 1 GiB short of the reserve: a 0.5 GiB model cannot end the squeeze, a 4 GiB one can; one
        // that only just clears the reserve would be tight again at once, so the margin counts
        let mut r = Rig::new(reserve - GIB);
        r.loaded = vec![
            loaded("tiny", GIB / 2, 100.0, 0, true),
            loaded("big", 4 * GIB, 500.0, 0, true),
        ];
        assert_eq!(
            r.decide().unload,
            vec!["big".to_string()],
            "the older tiny model would only be reloaded for nothing"
        );
        r.loaded.retain(|m| m.name != "big");
        let d = r.decide();
        assert!(d.unload.is_empty(), "no single model relieves it: {d:?}");
        assert!(d.advice.iter().any(|a| a.id == "tight-nothing-to-unload"));
    }

    #[test]
    fn unload_never_in_flight() {
        let reserve = (MEM16 as f64 * 0.15) as u64;
        let mut r = Rig::new(reserve - 1);
        r.loaded = vec![
            loaded("busy", 4 * GIB, 100.0, 1, true),
            loaded("fresh", GIB, 960.0, 0, true),
        ];
        let d = r.decide();
        assert!(
            d.unload.is_empty(),
            "a busy model and a model used 40 s ago stay"
        );
        // 60 s exactly is old enough
        r.loaded[1].last_used = Some(940.0);
        assert_eq!(r.decide().unload, vec!["fresh".to_string()]);
    }

    #[test]
    fn unload_never_foreign_model() {
        let reserve = (MEM16 as f64 * 0.15) as u64;
        let mut r = Rig::new(reserve - 1);
        r.loaded = vec![loaded("mine-outside", 8 * GIB, 0.0, 0, false)];
        let d = r.decide();
        assert!(d.unload.is_empty());
        assert!(d.keep_alive.iter().all(|(m, _)| m != "mine-outside"));
        assert!(d.preload.is_empty());
        // keep-alive hints for a model barnraise never served change nothing either
        r.hints = vec![hint("mine-outside", HintKind::Release)];
        assert!(
            r.decide()
                .keep_alive
                .iter()
                .all(|(m, _)| m != "mine-outside")
        );
    }

    #[test]
    fn tight_without_candidate_advises() {
        let reserve = (MEM16 as f64 * 0.15) as u64;
        let mut r = Rig::new(reserve - 1);
        r.loaded = vec![loaded("other-app", 8 * GIB, 0.0, 0, false)];
        let d = r.decide();
        let a = d
            .advice
            .iter()
            .find(|a| a.id == "tight-nothing-to-unload")
            .expect("advice");
        assert!(a.text.contains("other programs"), "{}", a.text);
        // with a candidate there is no such advice
        r.loaded.push(loaded("mine", 2 * GIB, 0.0, 0, true));
        assert!(
            r.decide()
                .advice
                .iter()
                .all(|a| a.id != "tight-nothing-to-unload")
        );
        // a large context while tight: flash attention + q8_0 KV cache, and a lower context length
        let mut big = Rig::new(reserve - 1);
        big.loaded = vec![Loaded {
            context_length: Some(32768),
            ..loaded("mine", 2 * GIB, 0.0, 0, true)
        }];
        let d = big.decide();
        let kv = d
            .advice
            .iter()
            .find(|a| a.id == "ollama-kv-q8")
            .expect("kv advice");
        assert!(
            kv.command
                .as_deref()
                .unwrap()
                .contains("OLLAMA_KV_CACHE_TYPE"),
            "{kv:?}"
        );
        assert!(kv.action.is_none());
        let ctx = d
            .advice
            .iter()
            .find(|a| a.id.starts_with("ollama-context-"))
            .expect("ctx advice");
        assert!(ctx.text.contains("OLLAMA_CONTEXT_LENGTH"), "{}", ctx.text);
        // not tight: neither
        let ok = Rig::new(reserve + 8 * GIB);
        assert!(
            ok.decide()
                .advice
                .iter()
                .all(|a| !a.id.starts_with("ollama-"))
        );
    }

    #[test]
    fn preload_rules() {
        let reserve = (MEM16 as f64 * 0.15) as u64;
        let inst = |n: &str, size| Installed {
            name: n.into(),
            size,
        };
        let mut r = Rig::new(reserve + 6 * GIB);
        r.installed = vec![inst("warm", 3 * GIB), inst("big", 20 * GIB)];
        r.hints = vec![hint("warm", HintKind::KeepHot)];
        // need = 3 GiB + 512 MiB of context; free - need >= reserve
        let d = r.decide();
        assert_eq!(d.preload, vec!["warm".to_string()]);
        assert_eq!(
            keep(&d, "warm"),
            Some(KeepAlive::Secs(1800)),
            "pre-loaded models stay 30 min"
        );
        // not installed here: no
        let mut gone = Rig::new(reserve + 6 * GIB);
        gone.hints = vec![hint("warm", HintKind::KeepHot)];
        assert!(gone.decide().preload.is_empty());
        // already loaded: no
        let mut have = Rig::new(reserve + 6 * GIB);
        have.installed = vec![inst("warm", 3 * GIB)];
        have.loaded = vec![loaded("warm", 3 * GIB, 900.0, 0, true)];
        have.hints = vec![hint("warm", HintKind::KeepHot)];
        assert!(have.decide().preload.is_empty());
        // memory would be tight afterwards: no
        let mut small = Rig::new(reserve + 3 * GIB);
        small.installed = vec![inst("warm", 3 * GIB)];
        small.hints = vec![hint("warm", HintKind::KeepHot)];
        assert!(small.decide().preload.is_empty());
        // tight now: no
        let mut tight = Rig::new(reserve - 1);
        tight.installed = vec![inst("warm", GIB / 4)];
        tight.hints = vec![hint("warm", HintKind::KeepHot)];
        assert!(tight.decide().preload.is_empty());
        // hidden memory: no
        let mut hidden = Rig::new(reserve + 6 * GIB);
        hidden.mem.free = None;
        hidden.installed = vec![inst("warm", GIB)];
        hidden.hints = vec![hint("warm", HintKind::KeepHot)];
        assert!(hidden.decide().preload.is_empty());
        // Release is not a reason to load; neither is a missing hint
        let mut rel = Rig::new(reserve + 6 * GIB);
        rel.installed = vec![inst("warm", GIB)];
        rel.hints = vec![hint("warm", HintKind::Release)];
        assert!(rel.decide().preload.is_empty());
        rel.hints = vec![];
        assert!(rel.decide().preload.is_empty());
        // two hints: one pre-load, the first by name
        let mut two = Rig::new(reserve + 6 * GIB);
        two.installed = vec![inst("b", GIB), inst("a", GIB)];
        two.hints = vec![hint("b", HintKind::KeepHot), hint("a", HintKind::KeepHot)];
        assert_eq!(two.decide().preload, vec!["a".to_string()]);
    }

    #[test]
    fn deterministic_under_shuffle() {
        let reserve = (MEM16 as f64 * 0.15) as u64;
        let mut r = Rig::new(reserve - 1);
        r.history = History::default();
        for (k, m) in ["a", "b", "a", "b", "a", "b", "a"].iter().enumerate() {
            r.history.push(req(m, 100.0 + 400.0 * k as f64), 2900.0);
        }
        r.loaded = vec![
            loaded("x", 2 * GIB, 100.0, 0, true),
            loaded("y", 2 * GIB, 100.0, 0, true),
            loaded("z", 3 * GIB, 100.0, 0, true),
        ];
        r.hints = vec![hint("a", HintKind::Release), hint("b", HintKind::KeepHot)];
        let first = r.decide();
        assert_eq!(first, r.decide(), "same input, same output");
        let mut shuffled = Rig::new(reserve - 1);
        shuffled.history = History::default();
        for (k, m) in ["a", "b", "a", "b", "a", "b", "a"].iter().enumerate().rev() {
            shuffled
                .history
                .push(req(m, 100.0 + 400.0 * k as f64), 2900.0);
        }
        shuffled.loaded = r.loaded.iter().rev().cloned().collect();
        shuffled.hints = r.hints.iter().rev().cloned().collect();
        assert_eq!(first, shuffled.decide(), "input order does not matter");
        assert_eq!(first.unload, vec!["z".to_string()], "largest of the ties");
    }

    #[test]
    fn history_is_a_ring() {
        let mut h = History::default();
        for k in 0..250 {
            h.push(req("a", f64::from(k)), f64::from(k));
        }
        assert_eq!(h.len(), HISTORY_MAX, "200 entries");
        assert_eq!(h.recent(249.0).len(), 200);
        // entries older than 60 minutes drop on the next push
        h.push(req("a", 5000.0), 5000.0);
        assert_eq!(h.len(), 1);
        // recent() applies the window to a later `now` without a push
        let mut g = History::default();
        g.push(req("a", 0.0), 0.0);
        g.push(req("a", 3000.0), 3000.0);
        assert_eq!(g.recent(3500.0).len(), 2);
        assert_eq!(g.recent(3700.0).len(), 1);
    }
}
