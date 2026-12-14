//! The pool's side of the machine tuner (spec 16, module 3): remembers what is asked for, runs
//! `balance::plan` every poll and hands the hints to the machines through a `HintSink`.
//! A hint is only a request: the agent applies it through its own `decide` and `gate`, or ignores it.

use crate::balance::{BalanceCfg, MachineView, ModelDemand, plan};
use crate::tune::{Hint, HintKind};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;

/// How long requests are remembered, seconds.
const KEEP_S: f64 = 1800.0;
/// A hint for one model on one machine goes out at most this often, seconds (spec 16, safety rule 3).
const HINT_EVERY_S: f64 = 60.0;
/// The window of "requests a minute", seconds.
const RATE_WINDOW_S: f64 = 600.0;

#[allow(async_fn_in_trait)]
pub trait HintSink {
    /// Send the hints for one machine (an empty list is never sent).
    async fn send(&self, machine: &str, hints: &[Hint]) -> Result<(), String>;
}

#[derive(Default)]
pub struct TunerService {
    cfg: BalanceCfg,
    /// (when, model, seconds it took) for the last 30 minutes.
    requests: Mutex<VecDeque<(f64, String, f64)>>,
    sent: Mutex<HashMap<&'static str, u64>>,
    /// When a hint last went out, by (machine, model).
    last_hint: Mutex<HashMap<(String, String), f64>>,
}

impl TunerService {
    pub fn new(cfg: BalanceCfg) -> Self {
        Self {
            cfg,
            ..Self::default()
        }
    }

    /// One answered request, at pool-clock time `now`.
    pub fn record(&self, now: f64, model: &str, service_s: f64) {
        let mut q = self.requests.lock().unwrap_or_else(|e| e.into_inner());
        q.push_back((now, model.to_string(), service_s));
        while q.front().is_some_and(|f| f.0 < now - KEEP_S) {
            q.pop_front();
        }
    }

    /// What each model was asked for, newest knowledge first; `waiting` names models with a request waiting.
    pub fn demand(&self, now: f64, waiting: &HashSet<String>) -> Vec<ModelDemand> {
        let q = self.requests.lock().unwrap_or_else(|e| e.into_inner());
        let mut models: Vec<&String> = q.iter().map(|r| &r.1).chain(waiting.iter()).collect();
        models.sort();
        models.dedup();
        models
            .into_iter()
            .map(|m| {
                let mine: Vec<&(f64, String, f64)> = q.iter().filter(|r| &r.1 == m).collect();
                let recent: Vec<&&(f64, String, f64)> =
                    mine.iter().filter(|r| r.0 >= now - RATE_WINDOW_S).collect();
                let mean = if mine.is_empty() {
                    0.0
                } else {
                    mine.iter().map(|r| r.2).sum::<f64>() / mine.len() as f64
                };
                ModelDemand {
                    model: m.clone(),
                    per_min_10: recent.len() as f64 / (RATE_WINDOW_S / 60.0),
                    mean_service_s: mean,
                    last_request: mine
                        .iter()
                        .map(|r| r.0)
                        .fold(None, |a: Option<f64>, t| Some(a.map_or(t, |a| a.max(t)))),
                    waiting: waiting.contains(m),
                }
            })
            .collect()
    }

    /// Plan and send. Returns how many hints went out. A machine that cannot be reached is skipped.
    pub async fn run(
        &self,
        views: &[MachineView],
        waiting: &HashSet<String>,
        sink: &impl HintSink,
        now: f64,
    ) -> usize {
        let mut hints = plan(views, &self.demand(now, waiting), &self.cfg, now);
        {
            let mut last = self.last_hint.lock().unwrap_or_else(|e| e.into_inner());
            last.retain(|_, t| now - *t < HINT_EVERY_S);
            hints.retain(|h| !last.contains_key(&(h.machine.clone(), h.model.clone())));
        }
        let mut sent = 0;
        let mut machines: Vec<&str> = hints.iter().map(|h| h.machine.as_str()).collect();
        machines.dedup();
        for m in machines {
            let mine: Vec<Hint> = hints.iter().filter(|h| h.machine == m).cloned().collect();
            if sink.send(m, &mine).await.is_ok() {
                let mut c = self.sent.lock().unwrap_or_else(|e| e.into_inner());
                let mut last = self.last_hint.lock().unwrap_or_else(|e| e.into_inner());
                for h in &mine {
                    *c.entry(kind_name(h.kind)).or_default() += 1;
                    last.insert((h.machine.clone(), h.model.clone()), now);
                }
                sent += mine.len();
            }
        }
        sent
    }

    /// Hints sent since the pool started, by kind.
    pub fn sent(&self, kind: HintKind) -> u64 {
        self.sent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(kind_name(kind))
            .copied()
            .unwrap_or(0)
    }
}

pub fn kind_name(k: HintKind) -> &'static str {
    match k {
        HintKind::KeepHot => "keep_hot",
        HintKind::Release => "release",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::balance::{LoadedFact, ModelFact};
    use crate::tune::{MemFacts, Mode};

    #[derive(Default)]
    struct MemSink(Mutex<Vec<(String, Vec<Hint>)>>);
    impl HintSink for MemSink {
        async fn send(&self, machine: &str, hints: &[Hint]) -> Result<(), String> {
            self.0
                .lock()
                .unwrap()
                .push((machine.into(), hints.to_vec()));
            Ok(())
        }
    }

    fn view(name: &str, mode: Mode, loaded: bool) -> MachineView {
        MachineView {
            name: name.into(),
            mode,
            limit: 2,
            in_flight: 0,
            mem: MemFacts {
                total: Some(16 << 30),
                free: Some(8 << 30),
                unified: true,
                discrete_gpu: false,
            },
            loaded: if loaded {
                vec![LoadedFact {
                    name: "q".into(),
                    size: 1 << 30,
                    in_flight: 0,
                    last_request: None,
                }]
            } else {
                vec![]
            },
            models: vec![ModelFact {
                name: "q".into(),
                bytes: Some(4 << 30),
                shape: None,
            }],
        }
    }

    #[tokio::test]
    async fn one_message_per_machine_and_none_for_off() {
        let svc = TunerService::default();
        let sink = MemSink::default();
        // q was last asked an hour ago: cold, so loaded copies are released on Auto machines
        let views = [
            view("auto", Mode::Auto, true),
            view("off", Mode::Off, true),
            view("sug", Mode::Suggest, true),
        ];
        let n = svc.run(&views, &HashSet::new(), &sink, 10_000.0).await;
        let got = sink.0.lock().unwrap();
        assert_eq!(n, 1);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "auto");
        assert_eq!(got[0].1[0].kind, HintKind::Release);
        assert_eq!(svc.sent(HintKind::Release), 1);
        assert_eq!(svc.sent(HintKind::KeepHot), 0);
    }

    #[tokio::test]
    async fn a_hint_goes_out_once_a_minute_per_model_and_machine() {
        let svc = TunerService::default();
        let sink = MemSink::default();
        let views = [view("auto", Mode::Auto, true)];
        let none = HashSet::new();
        assert_eq!(svc.run(&views, &none, &sink, 10_000.0).await, 1);
        assert_eq!(
            svc.run(&views, &none, &sink, 10_003.0).await,
            0,
            "polls every 3 s"
        );
        assert_eq!(svc.run(&views, &none, &sink, 10_059.0).await, 0);
        assert_eq!(
            svc.run(&views, &none, &sink, 10_060.0).await,
            1,
            "as the first one expires"
        );
        assert_eq!(sink.0.lock().unwrap().len(), 2);
    }

    #[test]
    fn demand_counts_the_last_ten_minutes_and_remembers_half_an_hour() {
        let svc = TunerService::default();
        for t in [100.0, 900.0, 950.0, 990.0] {
            svc.record(t, "q", 20.0);
        }
        let d = svc.demand(1000.0, &HashSet::from(["w".to_string()]));
        let q = d.iter().find(|d| d.model == "q").unwrap();
        assert_eq!(q.per_min_10, 0.3, "three in the last ten minutes");
        assert_eq!(q.mean_service_s, 20.0);
        assert_eq!(q.last_request, Some(990.0));
        let w = d.iter().find(|d| d.model == "w").unwrap();
        assert!(w.waiting && w.last_request.is_none());
        svc.record(5000.0, "q", 1.0);
        assert_eq!(
            svc.demand(5000.0, &HashSet::new())[0].last_request,
            Some(5000.0)
        );
        assert_eq!(
            svc.requests.lock().unwrap().len(),
            1,
            "older than 30 minutes is forgotten"
        );
    }
}
