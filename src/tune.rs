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
    pub size_vram: u64,
    pub context_length: Option<u32>,
    pub expires_at: Option<f64>,
    pub in_flight: u32,
    pub last_used: Option<f64>,
    pub served_by_barnraise: bool,
}

impl Loaded {
    /// Part of the model runs on the CPU: under `frac` of it is in GPU memory.
    fn spills(&self, frac: f64) -> bool {
        (self.size_vram as f64) < self.size as f64 * frac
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

/// Recent finished requests, newest last.
#[derive(Debug, Clone, Default)]
pub struct History {
    samples: VecDeque<Sample>,
}

impl History {
    pub fn push(&mut self, s: Sample) {
        self.samples.push_back(s);
    }
    pub fn samples(&self) -> impl Iterator<Item = &Sample> {
        self.samples.iter()
    }
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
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
            os: Os::default(),
        }
    }
}

pub struct TuneInput<'a> {
    pub mem: MemFacts,
    pub loaded: &'a [Loaded],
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

pub struct Plan {
    pub apply: Decision,
    pub advise: Vec<Advice>,
}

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
        a.spills(i.cfg.spill_frac)
            && i.loaded
                .iter()
                .any(|b| b.in_flight == 0 && b.name != a.name)
    });
    free < line || spill
}

/// The largest number of requests at once that did not queue inside Ollama, if the history shows
/// where they started to (`None`: no evidence, so the ceiling stands).
fn p_eff(h: &History, cfg: &TuneCfg) -> Option<usize> {
    let ttfb_at = |n: u32| -> Vec<f64> {
        h.samples()
            .filter(|s| s.in_flight == n)
            .map(|s| s.ttfb)
            .collect()
    };
    let mut alone = ttfb_at(1);
    if alone.len() < cfg.peff_min_samples {
        return None;
    }
    let limit = median(&mut alone) * cfg.peff_ratio + cfg.peff_slack_s;
    let top = h.samples().map(|s| s.in_flight).max().unwrap_or(1);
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

fn slot_ctx(i: &TuneInput) -> u32 {
    let mut ctx: Vec<u32> = i.history.samples().map(|s| s.ctx_tokens).collect();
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

fn parallel_command(os: Os, n: usize) -> String {
    match os {
        Os::Mac => {
            format!("launchctl setenv OLLAMA_NUM_PARALLEL {n}   (then quit and reopen Ollama)")
        }
        Os::Linux => format!(
            "sudo systemctl edit ollama.service   (add Environment=\"OLLAMA_NUM_PARALLEL={n}\")  then  sudo systemctl restart ollama"
        ),
        Os::Other => format!("OLLAMA_NUM_PARALLEL={n} ollama serve"),
    }
}

fn hidden_memory(limit: usize) -> Decision {
    Decision {
        limit,
        keep_alive: vec![],
        unload: vec![],
        preload: vec![],
        advice: vec![Advice {
            id: "memory-hidden".into(),
            text: "Your free memory is hidden, so the tuner cannot size the parallel limit or unload models.".into(),
            command: None,
            action: None,
        }],
        tight: false,
    }
}

pub fn decide(i: &TuneInput, now: f64) -> Decision {
    let ceiling = i.ceiling.max(1);
    let current = i.current_limit.clamp(1, ceiling);
    let Some(free) = i.mem.free else {
        return hidden_memory(current);
    };
    let reserve = reserve(&i.mem, i.cfg);
    let tight = is_tight(i, free, reserve);

    let per_token = i
        .loaded
        .iter()
        .map(|m| kv_per_token(i.shapes.get(&m.name).copied()))
        .max()
        .unwrap_or(KV_BYTES_PER_TOKEN);
    let slot_kv = per_token.saturating_mul(u64::from(slot_ctx(i))).max(1);
    let mem_slots = 1 + (free.saturating_sub(reserve) / slot_kv) as usize;
    let evidence = p_eff(i.history, i.cfg);

    let limit = if tight {
        1
    } else if i.history.is_empty() {
        current
    } else {
        let want = mem_slots.min(evidence.unwrap_or(ceiling)).clamp(1, ceiling);
        match want.cmp(&current) {
            std::cmp::Ordering::Greater => current + 1,
            std::cmp::Ordering::Less => current - 1,
            std::cmp::Ordering::Equal => current,
        }
    };

    let mut advice = vec![];
    if let Some(p) = evidence {
        let waited = i
            .history
            .samples()
            .any(|s| s.at >= now - i.cfg.slot_wait_window_s && s.wait_s > i.cfg.slot_wait_advice_s);
        let n = mem_slots.min(i.cfg.parallel_advice_max);
        if n > p && waited {
            advice.push(Advice {
                id: format!("ollama-parallel-{n}"),
                text: format!(
                    "Memory allows {n} requests at once but Ollama runs only {p}. Set OLLAMA_NUM_PARALLEL={n} and restart Ollama."
                ),
                command: Some(parallel_command(i.cfg.os, n)),
                action: None,
            });
        }
    }
    Decision {
        limit,
        keep_alive: vec![],
        unload: vec![],
        preload: vec![],
        advice,
        tight,
    }
}

fn idle(ceiling: usize, advice: Vec<Advice>) -> Decision {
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
                self.history.push(Sample {
                    model: "m".into(),
                    at: 900.0 + k as f64,
                    ctx_tokens: 1000,
                    ttfb,
                    tps: 20.0,
                    in_flight: inflight,
                    wait_s,
                });
            }
        }
        fn decide(&self) -> Decision {
            decide(
                &TuneInput {
                    mem: self.mem,
                    loaded: &self.loaded,
                    shapes: &self.shapes,
                    history: &self.history,
                    ceiling: self.ceiling,
                    current_limit: self.current,
                    was_tight: self.was_tight,
                    hints: &[],
                    cfg: &self.cfg,
                },
                1000.0,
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
            size_vram: vram,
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
            size_vram: GIB,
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
        old.history.push(Sample {
            model: "m".into(),
            at: 100.0,
            ctx_tokens: 1000,
            ttfb: 0.9,
            tps: 20.0,
            in_flight: 2,
            wait_s: 9.0,
        });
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
}
