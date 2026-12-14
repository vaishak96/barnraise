//! Pool-level balancing for the machine tuner (spec 16, module 2): how much room a machine has.
//! Pure: no I/O, no clock.

use crate::fit::{Fit, fits};
use crate::fit::{KvShape, kv_per_token};
use crate::tune::{Hint, HintKind, MemFacts, Mode};

/// What the pool knows about one installed model on a machine.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelFact {
    pub name: String,
    /// Size on disk, bytes.
    pub bytes: Option<u64>,
    pub shape: Option<KvShape>,
}

/// A model loaded on a machine, as the pool last heard.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedFact {
    pub name: String,
    pub size: u64,
    pub in_flight: u32,
    /// Seconds since the epoch of the last request this machine answered for it, if the pool saw one.
    pub last_request: Option<f64>,
}

/// One machine as the pool sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct MachineView {
    pub name: String,
    pub mode: Mode,
    /// Requests at once it takes now (the parallel limit).
    pub limit: usize,
    pub in_flight: u32,
    pub mem: MemFacts,
    /// Models loaded now (only for a machine whose tuner is not Off).
    pub loaded: Vec<LoadedFact>,
    pub models: Vec<ModelFact>,
}

/// How much one model is asked for across the pool.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelDemand {
    pub model: String,
    /// Requests per minute over the last 10 minutes.
    pub per_min_10: f64,
    /// Mean seconds a request takes.
    pub mean_service_s: f64,
    /// When the pool last saw a request for it.
    pub last_request: Option<f64>,
    /// A request or queue entry is waiting for it now.
    pub waiting: bool,
}

#[derive(Debug, Clone)]
pub struct BalanceCfg {
    /// Hints stay valid this long (seconds) unless repeated.
    pub hint_secs: f64,
    /// Share of the limit a machine is expected to keep busy.
    pub target_load: f64,
    pub max_copies: usize,
    /// A model nobody asked for in this long is released (seconds).
    pub cold_secs: f64,
    /// A loaded model counts as cold for freeing memory after this long without a request.
    pub idle_cold_secs: f64,
    /// Context a new request is assumed to need when sizing a cold load.
    pub ctx_tokens: u32,
    pub reserve_min: u64,
    pub reserve_frac: f64,
}

impl Default for BalanceCfg {
    fn default() -> Self {
        Self {
            hint_secs: 60.0,
            target_load: 0.7,
            max_copies: 3,
            cold_secs: 1800.0,
            idle_cold_secs: 600.0,
            ctx_tokens: 4096,
            reserve_min: 2 << 30,
            reserve_frac: 0.15,
        }
    }
}

/// How much more work a machine could take for `model` right now, 0.0 to 1.0:
/// free request slots, weighted by memory that is not needed by what is loaded.
pub fn spare(m: &MachineView, model: &str, cfg: &BalanceCfg) -> f64 {
    let limit = m.limit.max(1) as f64;
    let slot_spare = ((limit - f64::from(m.in_flight)).max(0.0) / limit).clamp(0.0, 1.0);
    slot_spare * (0.5 + 0.5 * mem_spare(m, model, cfg))
}

/// 1.0 when the model is loaded (it needs no new memory); else the share of the machine's memory
/// left after loading it and the reserve; 0.5 when the pool cannot tell.
fn mem_spare(m: &MachineView, model: &str, cfg: &BalanceCfg) -> f64 {
    if m.loaded.iter().any(|l| l.name == model) {
        return 1.0;
    }
    let weights = m
        .models
        .iter()
        .find(|f| f.name == model)
        .and_then(|f| f.bytes.map(|b| (b, f.shape)));
    let (Some(free), Some(total), Some((bytes, shape))) = (m.mem.free, m.mem.total, weights) else {
        return 0.5;
    };
    let kv = kv_per_token(shape).saturating_mul(u64::from(cfg.ctx_tokens));
    let reserve = cfg
        .reserve_min
        .max((total as f64 * cfg.reserve_frac) as u64);
    let left = free as f64 - bytes.saturating_add(kv) as f64 - reserve as f64;
    (left / total.max(1) as f64).clamp(0.0, 1.0)
}

/// How many machines should hold `d.model` loaded: its load over what a machine takes, 1 to 3.
fn copies_wanted(d: &ModelDemand, mean_limit: f64, cfg: &BalanceCfg) -> usize {
    let load = d.per_min_10 * d.mean_service_s / 60.0 / (cfg.target_load * mean_limit.max(1.0));
    (load.ceil().max(1.0) as usize).min(cfg.max_copies)
}

fn lists(m: &MachineView, model: &str) -> bool {
    m.models.iter().any(|f| f.name == model)
}

fn holds(m: &MachineView, model: &str) -> bool {
    m.loaded.iter().any(|l| l.name == model)
}

/// What the pool would like each machine to do about its loaded models. Pure; the order of the
/// output is total. Never a hint for a machine whose tuner is Off, for a model it does not list,
/// and never a download (a hint names a model the machine already has).
pub fn plan(pool: &[MachineView], demand: &[ModelDemand], cfg: &BalanceCfg, now: f64) -> Vec<Hint> {
    let until = now + cfg.hint_secs;
    let live: Vec<&MachineView> = pool.iter().filter(|m| m.mode != Mode::Off).collect();
    let mean_limit = if live.is_empty() {
        1.0
    } else {
        live.iter().map(|m| m.limit as f64).sum::<f64>() / live.len() as f64
    };
    let mut out: Vec<Hint> = vec![];
    let mut hint = |m: &MachineView, model: &str, kind: HintKind| {
        out.push(Hint {
            machine: m.name.clone(),
            model: model.into(),
            kind,
            until,
        });
    };
    // a model that is loaded but that nobody has asked for is as cold as it gets
    let mut all: Vec<ModelDemand> = demand.to_vec();
    for l in live.iter().flat_map(|m| m.loaded.iter()) {
        if !all.iter().any(|d| d.model == l.name) {
            all.push(ModelDemand {
                model: l.name.clone(),
                per_min_10: 0.0,
                mean_service_s: 0.0,
                last_request: None,
                waiting: false,
            });
        }
    }
    for d in &all {
        let holders: Vec<&&MachineView> = live.iter().filter(|m| holds(m, &d.model)).collect();
        // popular: keep it loaded where it is, and ask one more machine to take it
        if d.per_min_10 > 0.0 && !holders.is_empty() {
            let wanted = copies_wanted(d, mean_limit, cfg);
            if holders.len() < wanted {
                for m in &holders {
                    hint(m, &d.model, HintKind::KeepHot);
                }
                let next = live
                    .iter()
                    .filter(|m| m.mode == Mode::Auto && lists(m, &d.model) && !holds(m, &d.model))
                    .max_by(|a, b| {
                        spare(a, &d.model, cfg)
                            .total_cmp(&spare(b, &d.model, cfg))
                            .then(b.name.cmp(&a.name))
                    });
                if let Some(m) = next {
                    hint(m, &d.model, HintKind::KeepHot);
                }
            }
        }
        // nobody asked for a long time: give the memory back
        let cold = d.last_request.is_none_or(|t| now - t >= cfg.cold_secs);
        if cold {
            for m in holders.iter().filter(|m| m.mode == Mode::Auto) {
                // this machine's own view counts too: never a model with work in flight or answered lately
                let quiet = m.loaded.iter().any(|l| {
                    l.name == d.model
                        && l.in_flight == 0
                        && l.last_request.is_none_or(|t| now - t >= cfg.cold_secs)
                });
                if quiet {
                    hint(m, &d.model, HintKind::Release);
                }
            }
        }
        // asked for now, installed somewhere but without room: free what is idle and cold there
        if d.waiting {
            for m in live
                .iter()
                .filter(|m| lists(m, &d.model) && !holds(m, &d.model))
            {
                let Some(f) = m.models.iter().find(|f| f.name == d.model) else {
                    continue;
                };
                let (Some(bytes), Some(free)) = (f.bytes, m.mem.free) else {
                    continue;
                };
                if fits(bytes, f.shape, cfg.ctx_tokens, Some(free)).may_fit() {
                    continue;
                }
                let idle_cold: Vec<&LoadedFact> = m
                    .loaded
                    .iter()
                    .filter(|l| {
                        l.in_flight == 0
                            && l.last_request.is_none_or(|t| now - t >= cfg.idle_cold_secs)
                    })
                    .collect();
                let freed: u64 = idle_cold.iter().map(|l| l.size).sum();
                if matches!(
                    fits(
                        bytes,
                        f.shape,
                        cfg.ctx_tokens,
                        Some(free.saturating_add(freed))
                    ),
                    Fit::Yes
                ) {
                    for l in idle_cold {
                        hint(m, &l.name, HintKind::Release);
                    }
                }
            }
        }
    }
    let kind = |k: HintKind| u8::from(k == HintKind::Release);
    out.sort_by(|a, b| {
        (&a.machine, &a.model, kind(a.kind)).cmp(&(&b.machine, &b.model, kind(b.kind)))
    });
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    fn fact(name: &str, size: u64, in_flight: u32, last_request: Option<f64>) -> LoadedFact {
        LoadedFact {
            name: name.into(),
            size,
            in_flight,
            last_request,
        }
    }

    fn view(limit: usize, in_flight: u32, free: Option<u64>, loaded: &[&str]) -> MachineView {
        MachineView {
            name: "m".into(),
            mode: Mode::Suggest,
            limit,
            in_flight,
            mem: MemFacts {
                total: Some(16 * GIB),
                free,
                unified: true,
                discrete_gpu: false,
            },
            loaded: loaded.iter().map(|s| fact(s, GIB, 0, None)).collect(),
            models: vec![ModelFact {
                name: "q".into(),
                bytes: Some(4 * GIB),
                shape: None,
            }],
        }
    }

    #[test]
    fn spare_range() {
        let cfg = BalanceCfg::default();
        for limit in [0, 1, 2, 8] {
            for in_flight in [0, 1, 2, 9] {
                for free in [None, Some(0), Some(GIB), Some(40 * GIB)] {
                    for loaded in [&[][..], &["q"][..]] {
                        let s = spare(&view(limit, in_flight, free, loaded), "q", &cfg);
                        assert!(
                            (0.0..=1.0).contains(&s),
                            "{limit} {in_flight} {free:?} {loaded:?}: {s}"
                        );
                    }
                }
            }
        }
        // idle with room is the top, full is zero
        assert!(spare(&view(2, 0, Some(15 * GIB), &["q"]), "q", &cfg) > 0.99);
        assert_eq!(spare(&view(2, 2, Some(15 * GIB), &["q"]), "q", &cfg), 0.0);
        // more free slots, more spare
        assert!(
            spare(&view(4, 1, None, &[]), "q", &cfg) > spare(&view(2, 1, None, &[]), "q", &cfg)
        );
    }

    #[test]
    fn spare_loaded_vs_cold() {
        let cfg = BalanceCfg::default();
        let cold = spare(&view(2, 0, Some(10 * GIB), &[]), "q", &cfg);
        let warm = spare(&view(2, 0, Some(10 * GIB), &["q"]), "q", &cfg);
        assert!(warm > cold, "warm {warm} cold {cold}");
        assert_eq!(warm, 1.0, "a loaded model needs no new memory");
        // a cold load that leaves less room has less spare; one that does not fit is the floor of 0.5 x slots
        let roomy = spare(&view(2, 0, Some(15 * GIB), &[]), "q", &cfg);
        let tight = spare(&view(2, 0, Some(7 * GIB), &[]), "q", &cfg);
        assert!(roomy > tight);
        assert_eq!(spare(&view(2, 0, Some(GIB), &[]), "q", &cfg), 0.5);
    }

    #[test]
    fn spare_unknown_memory() {
        let cfg = BalanceCfg::default();
        // free memory hidden: the memory part is 0.5, so spare = slots x 0.75
        assert!((spare(&view(2, 0, None, &[]), "q", &cfg) - 0.75).abs() < 1e-9);
        // model size unknown: the same
        let mut v = view(2, 0, Some(10 * GIB), &[]);
        v.models.clear();
        assert!((spare(&v, "q", &cfg) - 0.75).abs() < 1e-9);
    }

    // ---- plan -----------------------------------------------------------------------

    fn machine(
        name: &str,
        mode: Mode,
        limit: usize,
        free: u64,
        loaded: Vec<LoadedFact>,
        listed: &[(&str, u64)],
    ) -> MachineView {
        MachineView {
            name: name.into(),
            mode,
            limit,
            in_flight: 0,
            mem: MemFacts {
                total: Some(16 * GIB),
                free: Some(free),
                unified: true,
                discrete_gpu: false,
            },
            loaded,
            models: listed
                .iter()
                .map(|(n, b)| ModelFact {
                    name: (*n).into(),
                    bytes: Some(*b),
                    shape: None,
                })
                .collect(),
        }
    }

    fn demand(
        model: &str,
        per_min: f64,
        service: f64,
        last: Option<f64>,
        waiting: bool,
    ) -> ModelDemand {
        ModelDemand {
            model: model.into(),
            per_min_10: per_min,
            mean_service_s: service,
            last_request: last,
            waiting,
        }
    }

    fn kinds(h: &[Hint]) -> Vec<(String, String, HintKind)> {
        h.iter()
            .map(|h| (h.machine.clone(), h.model.clone(), h.kind))
            .collect()
    }

    const NOW: f64 = 10_000.0;

    #[test]
    fn copies_wanted_is_clamped_load_over_capacity() {
        let cfg = BalanceCfg::default();
        // 6 a minute x 20 s = 2 busy slots; machines take 2 at 70%: 1.43 -> 2
        assert_eq!(
            copies_wanted(&demand("q", 6.0, 20.0, None, false), 2.0, &cfg),
            2
        );
        assert_eq!(
            copies_wanted(&demand("q", 0.1, 2.0, None, false), 2.0, &cfg),
            1,
            "at least one"
        );
        assert_eq!(
            copies_wanted(&demand("q", 600.0, 20.0, None, false), 2.0, &cfg),
            3,
            "at most three"
        );
    }

    #[test]
    fn keep_hot_goes_to_holders_and_one_more_machine_in_auto() {
        let cfg = BalanceCfg::default();
        let pool = [
            machine(
                "a",
                Mode::Auto,
                2,
                8 * GIB,
                vec![fact("q", GIB, 0, Some(NOW - 5.0))],
                &[("q", 4 * GIB)],
            ),
            machine("b", Mode::Auto, 2, 12 * GIB, vec![], &[("q", 4 * GIB)]),
            machine("c", Mode::Auto, 2, 6 * GIB, vec![], &[("q", 4 * GIB)]),
            machine("d", Mode::Suggest, 2, 14 * GIB, vec![], &[("q", 4 * GIB)]),
            machine("e", Mode::Auto, 2, 14 * GIB, vec![], &[("other", 4 * GIB)]),
        ];
        let h = plan(
            &pool,
            &[demand("q", 6.0, 20.0, Some(NOW - 5.0), false)],
            &cfg,
            NOW,
        );
        assert_eq!(
            kinds(&h),
            vec![
                ("a".into(), "q".into(), HintKind::KeepHot),
                ("b".into(), "q".into(), HintKind::KeepHot), // most spare among those that list it
            ],
            "d is only suggested to (not a pre-load), e does not list q"
        );
        assert!(
            h.iter().all(|h| h.until == NOW + 60.0),
            "hints last a minute"
        );
        // enough copies already: no hint at all
        let two = [
            pool[0].clone(),
            machine(
                "b2",
                Mode::Auto,
                2,
                8 * GIB,
                vec![fact("q", GIB, 0, None)],
                &[("q", 4 * GIB)],
            ),
        ];
        assert!(
            plan(
                &two,
                &[demand("q", 6.0, 20.0, Some(NOW - 5.0), false)],
                &cfg,
                NOW
            )
            .is_empty()
        );
        // nobody holds it: nothing to keep, and the plan does not load a model nobody asked for
        let none = [pool[1].clone(), pool[2].clone()];
        assert!(
            plan(
                &none,
                &[demand("q", 6.0, 20.0, Some(NOW - 5.0), false)],
                &cfg,
                NOW
            )
            .is_empty()
        );
    }

    #[test]
    fn no_hint_for_off_machines_or_unlisted_models() {
        let cfg = BalanceCfg::default();
        let pool = [
            machine(
                "off",
                Mode::Off,
                2,
                8 * GIB,
                vec![fact("q", GIB, 0, None)],
                &[("q", 4 * GIB)],
            ),
            machine(
                "auto",
                Mode::Auto,
                2,
                8 * GIB,
                vec![fact("q", GIB, 0, None)],
                &[("q", 4 * GIB)],
            ),
        ];
        let h = plan(
            &pool,
            &[
                demand("q", 6.0, 20.0, Some(NOW - 5.0), true),
                demand("ghost", 5.0, 5.0, None, true),
            ],
            &cfg,
            NOW,
        );
        assert!(h.iter().all(|h| h.machine != "off"), "{h:?}");
        assert!(
            h.iter().all(|h| h.model != "ghost"),
            "a model nobody lists or holds gets nothing: {h:?}"
        );
    }

    #[test]
    fn cold_models_on_auto_machines_are_released() {
        let cfg = BalanceCfg::default();
        let pool = [
            machine(
                "auto",
                Mode::Auto,
                2,
                8 * GIB,
                vec![fact("old", GIB, 0, None)],
                &[("old", GIB)],
            ),
            machine(
                "sug",
                Mode::Suggest,
                2,
                8 * GIB,
                vec![fact("old", GIB, 0, None)],
                &[("old", GIB)],
            ),
        ];
        let long_ago = Some(NOW - 1801.0);
        let h = plan(
            &pool,
            &[demand("old", 0.0, 5.0, long_ago, false)],
            &cfg,
            NOW,
        );
        assert_eq!(
            kinds(&h),
            vec![("auto".into(), "old".into(), HintKind::Release)]
        );
        // asked 29 minutes ago: not cold yet
        let h = plan(
            &pool,
            &[demand("old", 0.0, 5.0, Some(NOW - 1740.0), false)],
            &cfg,
            NOW,
        );
        assert!(h.is_empty());
        // never seen by the pool at all: cold
        assert_eq!(
            plan(&pool, &[demand("old", 0.0, 5.0, None, false)], &cfg, NOW).len(),
            1
        );
    }

    #[test]
    fn a_loaded_model_nobody_asked_for_is_released() {
        let cfg = BalanceCfg::default();
        let pool = [machine(
            "auto",
            Mode::Auto,
            2,
            8 * GIB,
            vec![fact("forgotten", GIB, 0, None)],
            &[("forgotten", GIB)],
        )];
        let h = plan(&pool, &[], &cfg, NOW);
        assert_eq!(
            kinds(&h),
            vec![("auto".into(), "forgotten".into(), HintKind::Release)]
        );
    }

    #[test]
    fn a_waiting_model_that_does_not_fit_frees_idle_cold_models_only() {
        let cfg = BalanceCfg::default();
        // 16 GiB machine, 6 GiB free, wants an 8 GiB model (needs 8.5 GiB with context, at 80% of free); holds an idle cold 6 GiB and a busy 6 GiB one
        let loaded = vec![
            fact("idle-cold", 6 * GIB, 0, Some(NOW - 900.0)),
            fact("busy", 6 * GIB, 1, Some(NOW - 900.0)),
            fact("warm", GIB, 0, Some(NOW - 30.0)),
        ];
        let pool = [machine(
            "m",
            Mode::Auto,
            2,
            6 * GIB,
            loaded.clone(),
            &[("big", 8 * GIB)],
        )];
        let h = plan(
            &pool,
            &[demand("big", 1.0, 30.0, Some(NOW - 5.0), true)],
            &cfg,
            NOW,
        );
        assert_eq!(
            kinds(&h),
            vec![("m".into(), "idle-cold".into(), HintKind::Release)]
        );
        // freeing the idle cold model would still not make it fit: no hint (nothing is freed in vain)
        let pool = [machine(
            "m",
            Mode::Auto,
            2,
            GIB / 2,
            loaded.clone(),
            &[("big", 14 * GIB)],
        )];
        assert!(
            plan(
                &pool,
                &[demand("big", 1.0, 30.0, Some(NOW - 5.0), true)],
                &cfg,
                NOW
            )
            .is_empty()
        );
        // it already fits: nothing to free
        let pool = [machine(
            "m",
            Mode::Auto,
            2,
            14 * GIB,
            loaded,
            &[("big", 8 * GIB)],
        )];
        assert!(
            plan(
                &pool,
                &[demand("big", 1.0, 30.0, Some(NOW - 5.0), true)],
                &cfg,
                NOW
            )
            .is_empty()
        );
    }

    #[test]
    fn hints_are_deterministic_and_expire() {
        let cfg = BalanceCfg::default();
        let pool = [
            machine("b", Mode::Auto, 2, 12 * GIB, vec![], &[("q", 4 * GIB)]),
            machine(
                "a",
                Mode::Auto,
                2,
                8 * GIB,
                vec![fact("q", GIB, 0, None)],
                &[("q", 4 * GIB)],
            ),
        ];
        let d = [demand("q", 6.0, 20.0, Some(NOW - 5.0), false)];
        let first = plan(&pool, &d, &cfg, NOW);
        let reversed = [pool[1].clone(), pool[0].clone()];
        assert_eq!(
            first,
            plan(&reversed, &d, &cfg, NOW),
            "input order does not matter"
        );
        assert_eq!(first.len(), 2);
        // a repeated plan replaces, it does not add: same keys, later expiry
        let later = plan(&pool, &d, &cfg, NOW + 30.0);
        assert_eq!(kinds(&first), kinds(&later));
        assert!(
            later
                .iter()
                .zip(&first)
                .all(|(l, f)| l.until == f.until + 30.0)
        );
    }
}
