//! The virtual pod's brain: a pure function from what the pool knows to placement suggestions
//! (spec 14, module 2). No I/O, no clock reads, no randomness; `now` is seconds since the Unix
//! epoch, as everywhere else in the code (`util::now_ts`).

use crate::fit::{Fit, KvShape, fits};
use std::collections::BTreeMap;

const GIB: u64 = 1 << 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    Ollama,
    Other,
}

/// A download in progress on a machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pulling {
    pub model: String,
    pub completed: u64,
    pub total: u64,
}

#[derive(Debug, Clone)]
pub struct ModelFact {
    pub name: String,
    pub bytes: u64,
    pub kv: Option<KvShape>,
}

/// What the pool knows about one machine right now. `None` means hidden or unreadable.
#[derive(Debug, Clone)]
pub struct MachineFacts {
    pub name: String,
    pub backend: BackendKind,
    pub healthy: bool,
    pub accepting: bool,
    pub in_flight: u32,
    pub models: Vec<ModelFact>,
    pub loaded: Vec<String>,
    pub free_mem: Option<u64>,
    pub total_mem: Option<u64>,
    pub free_disk: Option<u64>,
    pub can_pull: bool,
    pub pulling: Option<Pulling>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitKind {
    Queued,
    /// No machine that lists the model can fit it (the 404 or long-wait path).
    NoMachine,
}

#[derive(Debug, Clone)]
pub struct Wait {
    pub model: String,
    pub waited_s: f64,
    pub at: f64,
    pub kind: WaitKind,
}

/// What the owner and the clock already settled about one (machine, model) pair.
#[derive(Debug, Clone, PartialEq)]
pub struct Seen {
    pub machine: String,
    pub model: String,
    pub first_shown: f64,
    pub last_shown: f64,
    pub hidden_until: f64,
    pub loaded_at: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct Cfg {
    pub wait_trigger_s: f64,
    pub window_s: f64,
    pub per_machine_gap_s: f64,
    pub hide_s: f64,
    pub suggest_ctx: u32,
    pub max_shown: usize,
}

impl Default for Cfg {
    fn default() -> Self {
        Self {
            wait_trigger_s: 10.0,
            window_s: 600.0,
            per_machine_gap_s: 3600.0,
            hide_s: 604_800.0,
            suggest_ctx: 4096,
            max_shown: 3,
        }
    }
}

pub struct Input<'a> {
    pub machines: &'a [MachineFacts],
    pub waits: &'a [Wait],
    pub memory: &'a [Seen],
    pub cfg: &'a Cfg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Waited,
    NoMachine,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    pub id: String,
    pub machine: String,
    pub model: String,
    pub bytes: u64,
    pub reason: Reason,
    /// Free disk the machine would need, when it hides its own.
    pub needs_disk: Option<u64>,
    /// Free memory the model would need, when the machine hides its own.
    pub needs_mem: Option<u64>,
    /// Waits in the window that asked for this model, and the longest of them in seconds.
    pub waits: u32,
    pub longest_s: f64,
}

/// Can `m` be asked to download `model`? `Some((needs_disk, needs_mem))` says what a machine that
/// hides its disk or memory would need; `None` rules it out.
fn candidate(
    m: &MachineFacts,
    model: &str,
    fact: &ModelFact,
    cfg: &Cfg,
) -> Option<(Option<u64>, Option<u64>)> {
    if !(m.healthy
        && m.accepting
        && m.can_pull
        && m.pulling.is_none()
        && m.backend == BackendKind::Ollama)
        || m.models.iter().any(|f| f.name == model)
    {
        return None;
    }
    let disk = u64::try_from(u128::from(fact.bytes) * 11 / 10)
        .unwrap_or(u64::MAX)
        .saturating_add(GIB);
    let needs_disk = match m.free_disk {
        Some(free) if free < disk => return None,
        Some(_) => None,
        None => Some(disk),
    };
    let needs_mem = match fits(fact.bytes, fact.kv, cfg.suggest_ctx, m.free_mem) {
        Fit::No { .. } => return None,
        Fit::Yes => None,
        // a download alone does not need the memory: say what loading it later would take
        Fit::Unknown => match fits(fact.bytes, fact.kv, cfg.suggest_ctx, Some(0)) {
            Fit::No { need, .. } => Some(need.saturating_add(need.div_ceil(4))),
            _ => None,
        },
    };
    Some((needs_disk, needs_mem))
}

/// Waits that count: longer than the trigger, or a `NoMachine` wait at any length.
struct Demand {
    seconds: f64,
    longest_s: f64,
    waits: u32,
    no_machine: bool,
}

pub fn advise(input: &Input, now: f64) -> Vec<Suggestion> {
    let cfg = input.cfg;
    let mut demand: BTreeMap<&str, Demand> = BTreeMap::new();
    for w in input.waits.iter().filter(|w| w.at >= now - cfg.window_s) {
        let no_machine = w.kind == WaitKind::NoMachine;
        if no_machine || w.waited_s > cfg.wait_trigger_s {
            let d = demand.entry(&w.model).or_insert(Demand {
                seconds: 0.0,
                longest_s: 0.0,
                waits: 0,
                no_machine: false,
            });
            d.seconds += w.waited_s;
            d.longest_s = d.longest_s.max(w.waited_s);
            d.waits += 1;
            d.no_machine |= no_machine;
        }
    }
    let holders = |model: &str| {
        input
            .machines
            .iter()
            .filter(|m| m.models.iter().any(|f| f.name == model))
            .count()
    };
    // least covered first: most waiting, then fewest machines that already have it, then name
    let mut ranked: Vec<_> = demand.into_iter().collect();
    ranked.sort_by(|(an, a), (bn, b)| {
        b.seconds
            .total_cmp(&a.seconds)
            .then(holders(an).cmp(&holders(bn)))
            .then(an.cmp(bn))
    });
    // machines: most free memory (unknown last), fewest in flight, then name
    let mut machines: Vec<&MachineFacts> = input.machines.iter().collect();
    machines.sort_by(|a, b| {
        b.free_mem
            .unwrap_or(0)
            .cmp(&a.free_mem.unwrap_or(0))
            .then(a.in_flight.cmp(&b.in_flight))
            .then(a.name.cmp(&b.name))
    });
    let held_back = |machine: &str, model: &str| {
        input.memory.iter().any(|s| {
            s.machine == machine
                && ((s.model == model && s.hidden_until > now)
                    // another suggestion was shown to this machine within the hour
                    || (s.model != model && s.last_shown + cfg.per_machine_gap_s > now))
        })
    };
    let mut out: Vec<Suggestion> = vec![];
    for (model, d) in ranked {
        if out.len() >= cfg.max_shown {
            break;
        }
        // the size is known only from a machine that has the model
        let Some(fact) = input
            .machines
            .iter()
            .flat_map(|m| m.models.iter())
            .filter(|f| f.name == model && f.bytes > 0)
            .max_by_key(|f| f.bytes)
        else {
            continue;
        };
        // a suggestion already shown keeps its machine, so a card does not flip between views
        let shown_here = |m: &MachineFacts| {
            input
                .memory
                .iter()
                .any(|s| s.machine == m.name && s.model == model)
        };
        let Some((m, needs_disk, needs_mem)) = machines
            .iter()
            .filter(|m| shown_here(m))
            .chain(machines.iter().filter(|m| !shown_here(m)))
            .filter(|m| !out.iter().any(|s| s.machine == m.name) && !held_back(&m.name, model))
            .find_map(|m| candidate(m, model, fact, cfg).map(|(d, n)| (m, d, n)))
        else {
            continue;
        };
        out.push(Suggestion {
            id: id_of(&m.name, model),
            machine: m.name.clone(),
            model: model.to_string(),
            bytes: fact.bytes,
            reason: if d.no_machine {
                Reason::NoMachine
            } else {
                Reason::Waited
            },
            needs_disk,
            needs_mem,
            waits: d.waits,
            longest_s: d.longest_s,
        });
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodModel {
    pub name: String,
    /// Machines that have it.
    pub machines: usize,
    /// Machines that have it in memory now.
    pub loaded: usize,
}

/// The pool seen as one computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodCard {
    pub machines: usize,
    /// Summed over the machines that share both total and free memory.
    pub total_mem: u64,
    pub free_mem: u64,
    /// Machines left out of the two sums because they hide memory.
    pub hiding_memory: usize,
    pub models: Vec<PodModel>,
    pub queue_depth: usize,
}

pub fn card(machines: &[MachineFacts], queue_depth: usize) -> PodCard {
    let mut models: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    let (mut total_mem, mut free_mem, mut hiding_memory) = (0u64, 0u64, 0);
    for m in machines {
        match (m.total_mem, m.free_mem) {
            (Some(t), Some(f)) => {
                total_mem = total_mem.saturating_add(t);
                free_mem = free_mem.saturating_add(f);
            }
            _ => hiding_memory += 1,
        }
        for f in &m.models {
            let e = models.entry(&f.name).or_default();
            e.0 += 1;
            e.1 += usize::from(m.loaded.contains(&f.name));
        }
    }
    PodCard {
        machines: machines.len(),
        total_mem,
        free_mem,
        hiding_memory,
        models: models
            .into_iter()
            .map(|(name, (machines, loaded))| PodModel {
                name: name.into(),
                machines,
                loaded,
            })
            .collect(),
        queue_depth,
    }
}

/// A suggestion became visible.
pub fn shown(s: &Suggestion, now: f64) -> Seen {
    Seen {
        machine: s.machine.clone(),
        model: s.model.clone(),
        first_shown: now,
        last_shown: now,
        hidden_until: 0.0,
        loaded_at: None,
    }
}

/// "Not now": the pair stays hidden for `cfg.hide_s`.
pub fn dismissed(s: &Suggestion, now: f64, cfg: &Cfg) -> Seen {
    Seen {
        hidden_until: now + cfg.hide_s,
        ..shown(s, now)
    }
}

/// Stable across runs and builds (FNV-1a), so a stale click can be matched to its suggestion.
fn id_of(machine: &str, model: &str) -> String {
    let h = machine
        .bytes()
        .chain([0])
        .chain(model.bytes())
        .fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        });
    format!("{h:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_000_000.0;

    fn machine(name: &str) -> MachineFacts {
        MachineFacts {
            name: name.into(),
            backend: BackendKind::Ollama,
            healthy: true,
            accepting: true,
            in_flight: 0,
            models: vec![],
            loaded: vec![],
            free_mem: Some(16 * GIB),
            total_mem: Some(32 * GIB),
            free_disk: Some(500 * GIB),
            can_pull: true,
            pulling: None,
        }
    }

    /// A machine that already has `model` of `bytes` (and so makes its size known to the pod).
    fn holder(name: &str, model: &str, bytes: u64) -> MachineFacts {
        MachineFacts {
            models: vec![ModelFact {
                name: model.into(),
                bytes,
                kv: None,
            }],
            ..machine(name)
        }
    }

    fn wait(model: &str, waited_s: f64) -> Wait {
        Wait {
            model: model.into(),
            waited_s,
            at: NOW - 60.0,
            kind: WaitKind::Queued,
        }
    }

    fn advise_with(machines: &[MachineFacts], waits: &[Wait], memory: &[Seen]) -> Vec<Suggestion> {
        let cfg = Cfg::default();
        advise(
            &Input {
                machines,
                waits,
                memory,
                cfg: &cfg,
            },
            NOW,
        )
    }

    /// (machine, model) of each suggestion.
    fn pairs(s: &[Suggestion]) -> Vec<(&str, &str)> {
        s.iter()
            .map(|x| (x.machine.as_str(), x.model.as_str()))
            .collect()
    }

    const FOUR_GB: u64 = 4_000_000_000;

    #[test]
    fn a_wait_of_exactly_10_s_gives_no_suggestion_and_a_hair_more_does() {
        let ms = [holder("big", "q:4b", FOUR_GB), machine("small")];
        assert!(advise_with(&ms, &[wait("q:4b", 10.0)], &[]).is_empty());
        let got = advise_with(&ms, &[wait("q:4b", 10.001)], &[]);
        assert_eq!(pairs(&got), [("small", "q:4b")]);
        assert_eq!((got[0].bytes, got[0].waits), (FOUR_GB, 1));
    }

    #[test]
    fn a_no_machine_wait_counts_at_any_length() {
        let ms = [holder("big", "q:4b", FOUR_GB), machine("small")];
        let w = Wait {
            kind: WaitKind::NoMachine,
            ..wait("q:4b", 0.0)
        };
        let got = advise_with(&ms, &[w], &[]);
        assert_eq!(pairs(&got), [("small", "q:4b")]);
        assert_eq!(got[0].reason, Reason::NoMachine);
    }

    #[test]
    fn a_model_no_machine_lists_has_no_known_size_and_is_never_suggested() {
        let ms = [machine("a"), machine("b")];
        assert!(advise_with(&ms, &[wait("ghost", 60.0)], &[]).is_empty());
    }

    fn one_candidate(small: MachineFacts) -> Vec<Suggestion> {
        let ms = [holder("big", "q:4b", FOUR_GB), small];
        advise_with(&ms, &[wait("q:4b", 30.0)], &[])
    }

    #[test]
    fn only_a_healthy_accepting_ollama_machine_that_may_pull_is_a_candidate() {
        type Flaw = (&'static str, fn(&mut MachineFacts));
        let flaws: [Flaw; 6] = [
            ("unhealthy", |m| m.healthy = false),
            ("not accepting", |m| m.accepting = false),
            ("llama-server", |m| m.backend = BackendKind::Other),
            ("pull not allowed", |m| m.can_pull = false),
            ("already pulling", |m| {
                m.pulling = Some(Pulling {
                    model: "x".into(),
                    completed: 0,
                    total: 1,
                })
            }),
            ("already has it", |m| {
                m.models = vec![ModelFact {
                    name: "q:4b".into(),
                    bytes: FOUR_GB,
                    kv: None,
                }]
            }),
        ];
        assert_eq!(pairs(&one_candidate(machine("small"))), [("small", "q:4b")]);
        for (why, flaw) in flaws {
            let mut m = machine("small");
            flaw(&mut m);
            assert!(one_candidate(m).is_empty(), "{why}");
        }
    }

    #[test]
    fn known_free_memory_must_fit_the_model_and_a_hidden_one_keeps_the_machine_with_a_need() {
        // 4 GB weights + 4096 x 128 KiB cache = 4_536_870_912; at 0.8 of free: 5_671_088_640 free
        let with_mem = |free| MachineFacts {
            free_mem: free,
            ..machine("small")
        };
        let ok = one_candidate(with_mem(Some(5_671_088_640)));
        assert_eq!(
            (pairs(&ok), ok[0].needs_mem),
            ([("small", "q:4b")].to_vec(), None)
        );
        assert!(one_candidate(with_mem(Some(5_671_088_639))).is_empty());
        let hidden = one_candidate(with_mem(None));
        assert_eq!(hidden[0].needs_mem, Some(5_671_088_640));
    }

    #[test]
    fn a_shown_suggestion_keeps_its_machine_while_the_ranking_moves() {
        let ws = [wait("q:4b", 30.0)];
        let mut ms = vec![
            holder("big", "q:4b", FOUR_GB),
            MachineFacts {
                in_flight: 0,
                ..machine("a")
            },
            MachineFacts {
                in_flight: 1,
                ..machine("b")
            },
        ];
        let first = advise_with(&ms, &ws, &[]);
        assert_eq!(pairs(&first), [("a", "q:4b")]);
        let seen = [shown(&first[0], NOW - 5.0)];
        // a gets busier and b freer: the ranking now prefers b, the card stays on a
        (ms[1].in_flight, ms[2].in_flight) = (3, 0);
        assert_eq!(pairs(&advise_with(&ms, &ws, &[])), [("b", "q:4b")]);
        assert_eq!(pairs(&advise_with(&ms, &ws, &seen)), [("a", "q:4b")]);
        // when a cannot take it any more the ranking decides again
        ms[1].can_pull = false;
        assert_eq!(pairs(&advise_with(&ms, &ws, &seen)), [("b", "q:4b")]);
    }

    #[test]
    fn free_disk_must_hold_one_point_one_times_the_download_plus_a_gib() {
        // 4_000_000_000 x 1.1 + 2^30 = 5_473_741_824
        let with_disk = |free| MachineFacts {
            free_disk: free,
            ..machine("small")
        };
        let ok = one_candidate(with_disk(Some(5_473_741_824)));
        assert_eq!(
            (pairs(&ok), ok[0].needs_disk),
            ([("small", "q:4b")].to_vec(), None)
        );
        assert!(one_candidate(with_disk(Some(5_473_741_823))).is_empty());
        let hidden = one_candidate(with_disk(None));
        assert_eq!(hidden[0].needs_disk, Some(5_473_741_824));
    }

    /// Three models in demand (c-big 100 s, a and b 30 s each); a has two holders, b one.
    fn crowd() -> (Vec<MachineFacts>, Vec<Wait>) {
        let h = |name: &str, models: &[&str]| MachineFacts {
            can_pull: false,
            models: models
                .iter()
                .map(|n| ModelFact {
                    name: (*n).into(),
                    bytes: FOUR_GB,
                    kv: None,
                })
                .collect(),
            ..machine(name)
        };
        let ms = vec![
            h("h1", &["c-big", "a", "b"]),
            h("h2", &["a"]),
            MachineFacts {
                free_mem: Some(32 * GIB),
                ..machine("m32")
            },
            machine("x"),
            MachineFacts {
                in_flight: 1,
                ..machine("y")
            },
        ];
        let ws = vec![wait("a", 30.0), wait("b", 30.0), wait("c-big", 100.0)];
        (ms, ws)
    }

    #[test]
    fn models_go_by_demand_then_fewer_holders_and_machines_by_memory_then_load_then_name() {
        let (ms, ws) = crowd();
        let got = advise_with(&ms, &ws, &[]);
        assert_eq!(pairs(&got), [("m32", "c-big"), ("x", "b"), ("y", "a")]);
        // input order does not matter
        let (mut ms2, mut ws2) = crowd();
        ms2.reverse();
        ws2.reverse();
        assert_eq!(advise_with(&ms2, &ws2, &[]), got);
        let ids: std::collections::HashSet<_> = got.iter().map(|s| &s.id).collect();
        assert_eq!(ids.len(), 3, "ids differ per (machine, model)");
    }

    #[test]
    fn at_most_max_shown_suggestions_and_one_per_machine() {
        let (ms, ws) = crowd();
        let cfg = Cfg {
            max_shown: 2,
            ..Cfg::default()
        };
        let got = advise(
            &Input {
                machines: &ms,
                waits: &ws,
                memory: &[],
                cfg: &cfg,
            },
            NOW,
        );
        assert_eq!(pairs(&got), [("m32", "c-big"), ("x", "b")]);
        // one candidate, two models in demand: only the one in more demand
        let keeps = |m| MachineFacts {
            can_pull: false,
            ..m
        };
        let ms = [
            keeps(holder("big", "q:4b", FOUR_GB)),
            keeps(holder("big2", "r:4b", FOUR_GB)),
            machine("small"),
        ];
        let got = advise_with(&ms, &[wait("q:4b", 20.0), wait("r:4b", 50.0)], &[]);
        assert_eq!(pairs(&got), [("small", "r:4b")]);
    }

    #[test]
    fn a_machine_that_was_shown_a_suggestion_within_the_hour_gets_no_new_one() {
        let (ms, ws) = crowd();
        let first = advise_with(&ms, &ws, &[]);
        let seen: Vec<Seen> = first.iter().map(|s| shown(s, NOW - 1800.0)).collect();
        assert_eq!(
            seen[0],
            Seen {
                machine: "m32".into(),
                model: "c-big".into(),
                first_shown: NOW - 1800.0,
                last_shown: NOW - 1800.0,
                hidden_until: 0.0,
                loaded_at: None
            }
        );
        // the same three stay visible; nothing new appears on those machines
        assert_eq!(advise_with(&ms, &ws, &seen), first);
        // a different model for a machine shown something 30 minutes ago is held back,
        let one = [Seen {
            model: "other".into(),
            ..seen[0].clone()
        }];
        assert!(!pairs(&advise_with(&ms, &ws, &one)).contains(&("m32", "c-big")));
        // and allowed again after an hour
        let old = [Seen {
            last_shown: NOW - 3601.0,
            ..one[0].clone()
        }];
        assert!(pairs(&advise_with(&ms, &ws, &old)).contains(&("m32", "c-big")));
    }

    #[test]
    fn not_now_hides_the_pair_for_seven_days() {
        let (ms, ws) = crowd();
        let s = advise_with(&ms, &ws, &[]).remove(0);
        let hidden = dismissed(&s, NOW, &Cfg::default());
        assert_eq!(hidden.hidden_until, 1_604_800.0);
        assert!(
            !pairs(&advise_with(&ms, &ws, std::slice::from_ref(&hidden)))
                .contains(&("m32", "c-big"))
        );
        // the very instant it ends, it may come back
        let ends = Seen {
            hidden_until: NOW,
            ..hidden
        };
        assert!(pairs(&advise_with(&ms, &ws, &[ends])).contains(&("m32", "c-big")));
    }

    #[test]
    fn the_card_adds_up_memory_only_over_machines_that_share_it() {
        let hides = MachineFacts {
            total_mem: None,
            free_mem: None,
            ..machine("shy")
        };
        let ms = [
            MachineFacts {
                loaded: vec!["q:4b".into()],
                ..holder("a", "q:4b", FOUR_GB)
            },
            holder("b", "q:4b", FOUR_GB),
            hides,
        ];
        let c = card(&ms, 2);
        assert_eq!(
            (
                c.machines,
                c.total_mem,
                c.free_mem,
                c.hiding_memory,
                c.queue_depth
            ),
            (3, 64 * GIB, 32 * GIB, 1, 2)
        );
        assert_eq!(
            c.models,
            [PodModel {
                name: "q:4b".into(),
                machines: 2,
                loaded: 1
            }]
        );
    }
}
