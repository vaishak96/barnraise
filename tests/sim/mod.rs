//! A pool of 20 machines on a virtual clock. Nothing here touches the network or a tokio runtime;
//! the pieces that decide things are the real ones: `rank_detail` (placement), `Queue` (waiting),
//! `PodService` and `advise` (suggestions). Only the machines, the owner and the time are made up.
#![allow(dead_code)]
use barnraise::db::Member;
use barnraise::pod::{BackendKind, MachineFacts, ModelFact, Pulling, Wait, WaitKind};
use barnraise::pod_service::{Clock, LoadError, PodService, Puller, SuggestStore};
use barnraise::pool::{MemberState, rank_detail};
use barnraise::profile::Profile;
use barnraise::queue::{Job, Queue};
use futures_util::FutureExt;
use rand_chacha::ChaCha8Rng;
use rand_core::{Rng, SeedableRng};
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const GIB: u64 = 1 << 30;
/// Virtual time starts here (seconds since the epoch, as `util::now_ts`).
const T0: f64 = 1_700_000_000.0;
const OUT_TOKENS: f64 = 200.0;
/// Seconds before the owner clicks, and download speed in bytes per second.
const OWNER_DELAY_MS: u64 = 30_000;
const PULL_BYTES_PER_S: u64 = 40_000_000;
const TICK_MS: u64 = 10_000;

/// (name, size in bytes, share of requests out of 100). The last one is installed nowhere.
const MODELS: [(&str, u64, u64); 9] = [
    ("m0", 4_000_000_000, 40),
    ("m1", 2_000_000_000, 20),
    ("m2", 8_000_000_000, 10),
    ("m3", 1_000_000_000, 8),
    ("m4", 14_000_000_000, 5),
    ("m5", 4_500_000_000, 7),
    ("m6", 700_000_000, 5),
    ("m7", 5_000_000_000, 3),
    ("ghost", 0, 2),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Owner {
    /// Clicks "Load it" 30 s after a suggestion appears.
    Obedient,
    /// Never clicks.
    Ignores,
    /// Clicks "Not now" 30 s after a suggestion appears.
    Declines,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub at_ms: u64,
    pub machine: String,
    pub model: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub requests: u32,
    pub served: u32,
    /// Requests for a model no machine can serve (404).
    pub unservable: u32,
    pub wait_p50_ms: u64,
    pub wait_p95_ms: u64,
    pub wait_p99_ms: u64,
    pub wait_mean_ms: u64,
    pub suggestions: u32,
    pub loads: u32,
    pub hides: u32,
    pub end_ms: u64,
    /// Requests placed on each machine.
    pub placements: Vec<u32>,
    pub shown: Vec<Shown>,
    /// (when, machine, model) of every "Not now".
    pub hidden: Vec<(u64, String, String)>,
}

impl Summary {
    /// FNV-1a over the whole summary: equal hashes mean byte-identical runs.
    pub fn hash(&self) -> u64 {
        format!("{self:?}")
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
            })
    }
}

struct SimClock(Mutex<f64>);
impl Clock for SimClock {
    fn now(&self) -> f64 {
        *self.0.lock().unwrap()
    }
}

#[derive(Default)]
struct MemStore(Mutex<Vec<barnraise::pod::Seen>>);
impl SuggestStore for MemStore {
    fn load(&self) -> Vec<barnraise::pod::Seen> {
        self.0.lock().unwrap().clone()
    }
    fn save(&self, s: &barnraise::pod::Seen) {
        let mut v = self.0.lock().unwrap();
        v.retain(|x| !(x.machine == s.machine && x.model == s.model));
        v.push(s.clone());
    }
}

/// Accepts every download at once; the simulation finishes it after the download time.
#[derive(Default)]
struct SimPuller(Mutex<Vec<(String, String, u64)>>);
impl Puller for SimPuller {
    async fn pull(&self, machine: &str, model: &str, bytes: u64) -> Result<(), LoadError> {
        self.0
            .lock()
            .unwrap()
            .push((machine.into(), model.into(), bytes));
        Ok(())
    }
}

struct Mach {
    name: String,
    tps: f64,
    can_pull: bool,
    other_backend: bool,
    state: MemberState,
    pulling: Option<(String, u64)>,
}

enum Ev {
    Arrive(usize),
    Done(usize),
    PullDone(usize, String),
    Accept(String),
}

struct Sim {
    rng: ChaCha8Rng,
    owner: Owner,
    machines: Vec<Mach>,
    queue: Queue<usize>,
    base: Instant,
    now_ms: u64,
    clock: Arc<SimClock>,
    pod: PodService,
    puller: SimPuller,
    events: BTreeMap<(u64, u64), Ev>,
    seq: u64,
    last_tick_ms: u64,
    visible: HashSet<String>,
    waits_ms: Vec<u64>,
    requests: u32,
    unservable: u32,
    loads: u32,
    hides: u32,
    shown: Vec<Shown>,
    hidden: Vec<(u64, String, String)>,
    placements: Vec<u32>,
}

fn below(rng: &mut ChaCha8Rng, n: u64) -> u64 {
    rng.next_u64() % n
}

impl Sim {
    fn new(seed: [u8; 32], owner: Owner) -> Sim {
        let mut rng = ChaCha8Rng::from_seed(seed);
        let mut machines = vec![];
        for i in 0..20usize {
            let ram = [8.0, 16.0, 16.0, 24.0, 32.0, 32.0, 64.0][below(&mut rng, 7) as usize];
            let (ram, tps, cap) = if i < 2 {
                (16.0, 10.0, 1) // the two slow machines that hold the popular model
            } else {
                (
                    ram,
                    8.0 + below(&mut rng, 48) as f64,
                    1 + below(&mut rng, 2) as usize,
                )
            };
            let mut state = MemberState {
                healthy: true,
                ..Default::default()
            };
            state.info.accepting = true;
            state.info.max_concurrent = cap;
            state.info.backend = "ollama".into();
            state.info.allow_pull = i >= 2 && i % 5 != 4;
            state.info.profile = Some(Profile {
                ram_gb: Some(ram),
                free_gb: Some(ram * 0.7),
                ..Default::default()
            });
            machines.push(Mach {
                name: format!("machine-{i:02}"),
                tps,
                can_pull: state.info.allow_pull,
                other_backend: i == 19,
                state,
                pulling: None,
            });
        }
        let mut sim = Sim {
            rng,
            owner,
            machines,
            queue: Queue::default(),
            base: Instant::now(),
            now_ms: 0,
            clock: Arc::new(SimClock(Mutex::new(T0))),
            pod: PodService::new(
                Arc::new(MemStore::default()),
                Arc::new(SimClock(Mutex::new(T0))),
            ),
            puller: SimPuller::default(),
            events: BTreeMap::new(),
            seq: 0,
            last_tick_ms: 0,
            visible: HashSet::new(),
            waits_ms: vec![],
            requests: 0,
            unservable: 0,
            loads: 0,
            hides: 0,
            shown: vec![],
            hidden: vec![],
            placements: vec![0; 20],
        };
        // the pod reads time from the same clock the simulation moves
        sim.pod = PodService::new(Arc::new(MemStore::default()), sim.clock.clone());
        sim.install_models();
        sim.schedule_arrivals();
        sim
    }

    fn install(&mut self, m: usize, model: usize) {
        let (name, bytes, _) = MODELS[model];
        let mach = &mut self.machines[m];
        if !mach.state.info.models.iter().any(|x| x == name) {
            mach.state.info.models.push(name.into());
            mach.state.info.loaded.push(name.into());
            mach.state.info.model_bytes.insert(name.into(), bytes);
            mach.state.tps_by_model.insert(name.into(), (mach.tps, 5));
        }
    }

    fn fits_there(&self, m: usize, model: usize) -> bool {
        let free = self.machines[m]
            .state
            .info
            .profile
            .as_ref()
            .and_then(|p| p.free_gb)
            .unwrap_or(0.0);
        MODELS[model].1 as f64 * 1.25 + 0.2 * GIB as f64 <= free * GIB as f64
    }

    #[allow(clippy::needless_range_loop)] // the index is the model id the other helpers take
    fn install_models(&mut self) {
        self.install(0, 0);
        self.install(1, 0);
        for model in 1..8 {
            let want = 2 + below(&mut self.rng, 2) as usize;
            for _ in 0..40 {
                let held = self
                    .machines
                    .iter()
                    .filter(|m| m.state.info.models.iter().any(|x| x == MODELS[model].0))
                    .count();
                if held >= want {
                    break;
                }
                let m = below(&mut self.rng, 20) as usize;
                if self.fits_there(m, model) {
                    self.install(m, model);
                }
            }
        }
    }

    fn at(&mut self, ms: u64, ev: Ev) {
        self.seq += 1;
        self.events.insert((ms, self.seq), ev);
    }

    /// 500 arrivals: mostly bursts a second apart, now and then a pause of 10 minutes to 12 hours.
    fn schedule_arrivals(&mut self) {
        let mut t = 0u64;
        for _ in 0..500 {
            let gap = if below(&mut self.rng, 100) < 92 {
                200 + below(&mut self.rng, 1800)
            } else {
                600_000 + below(&mut self.rng, 42_600_000)
            };
            t += gap;
            let mut r = below(&mut self.rng, 100);
            let model = MODELS
                .iter()
                .position(|(_, _, w)| {
                    let hit = r < *w;
                    r = r.saturating_sub(*w);
                    hit
                })
                .unwrap_or(8);
            self.at(t, Ev::Arrive(model));
        }
    }

    fn now_s(&self) -> f64 {
        self.now_ms as f64 / 1000.0
    }

    fn epoch(&self) -> f64 {
        T0 + self.now_s()
    }

    /// The scheduler's answer for `model`: the machine it would use now, and whether any can.
    fn place(&self, model: &str) -> (Option<usize>, bool) {
        let members: Vec<(Member, &MemberState)> = self
            .machines
            .iter()
            .map(|m| {
                (
                    Member {
                        name: m.name.clone(),
                        url: String::new(),
                        token: String::new(),
                        own: false,
                        fp: String::new(),
                    },
                    &m.state,
                )
            })
            .collect();
        let r = rank_detail(
            model,
            false,
            &HashSet::new(),
            self.now_s(),
            &members,
            None,
            OUT_TOKENS,
            OUT_TOKENS,
            false,
            None,
        );
        (r.order.first().copied(), r.listed)
    }

    fn facts(&self) -> Vec<MachineFacts> {
        self.machines
            .iter()
            .map(|m| {
                let i = &m.state.info;
                let p = i.profile.as_ref().unwrap();
                MachineFacts {
                    name: m.name.clone(),
                    backend: if m.other_backend {
                        BackendKind::Other
                    } else {
                        BackendKind::Ollama
                    },
                    healthy: true,
                    accepting: true,
                    in_flight: m.state.in_flight as u32,
                    models: i
                        .models
                        .iter()
                        .map(|n| ModelFact {
                            name: n.clone(),
                            bytes: i.model_bytes[n],
                            kv: None,
                        })
                        .collect(),
                    loaded: i.loaded.clone(),
                    free_mem: Some((p.free_gb.unwrap() * GIB as f64) as u64),
                    total_mem: Some((p.ram_gb.unwrap() * GIB as f64) as u64),
                    free_disk: Some(300 * GIB),
                    can_pull: m.can_pull,
                    pulling: m.pulling.as_ref().map(|(model, bytes)| Pulling {
                        model: model.clone(),
                        completed: 0,
                        total: *bytes,
                    }),
                }
            })
            .collect()
    }

    fn start(&mut self, m: usize, model: &str, waited_ms: u64) {
        self.machines[m].state.in_flight += 1;
        self.placements[m] += 1;
        self.waits_ms.push(waited_ms);
        if waited_ms > 0 {
            self.pod.record_wait(Wait {
                model: model.into(),
                waited_s: waited_ms as f64 / 1000.0,
                at: self.epoch(),
                kind: WaitKind::Queued,
            });
        }
        let ms = (OUT_TOKENS / self.machines[m].tps * 1000.0) as u64;
        self.at(self.now_ms + ms, Ev::Done(m));
    }

    fn dispatch(&mut self) {
        let mut q = std::mem::take(&mut self.queue);
        while let Some((w, m)) = q.grant_next(|j| self.place(j.model()).0) {
            let waited = self.now_ms - w.since.duration_since(self.base).as_millis() as u64;
            self.start(m, w.job.model(), waited);
        }
        self.queue = q;
    }

    fn tick(&mut self) {
        self.last_tick_ms = self.now_ms;
        let v = self.pod.view(&self.facts(), self.queue.len(), &[]);
        let ids: HashSet<String> = v.suggestions.iter().map(|s| s.id.clone()).collect();
        for s in &v.suggestions {
            if self.visible.insert(s.id.clone()) {
                self.shown.push(Shown {
                    at_ms: self.now_ms,
                    machine: s.machine.clone(),
                    model: s.model.clone(),
                    bytes: s.bytes,
                });
                if self.owner != Owner::Ignores {
                    self.at(self.now_ms + OWNER_DELAY_MS, Ev::Accept(s.id.clone()));
                }
            }
        }
        self.visible.retain(|id| ids.contains(id));
    }

    fn handle(&mut self, ev: Ev) {
        match ev {
            Ev::Arrive(model) => {
                self.requests += 1;
                let name = MODELS[model].0;
                match self.place(name) {
                    (Some(m), _) => self.start(m, name, 0),
                    (None, true) => {
                        let job = Job::Chat {
                            model: name.into(),
                            keep_local: false,
                            affinity: None,
                            out_tokens: OUT_TOKENS as u32,
                            ctx_tokens: OUT_TOKENS as u32,
                        };
                        let since = self.base + Duration::from_millis(self.now_ms);
                        let _ = self.queue.push(0, job, 1, since, usize::MAX);
                    }
                    (None, false) => {
                        self.unservable += 1;
                        self.pod.record_wait(Wait {
                            model: name.into(),
                            waited_s: 0.0,
                            at: self.epoch(),
                            kind: WaitKind::NoMachine,
                        });
                    }
                }
            }
            Ev::Done(m) => {
                self.machines[m].state.in_flight -= 1;
                self.dispatch();
            }
            Ev::PullDone(m, model) => {
                let i = MODELS.iter().position(|x| x.0 == model).unwrap();
                self.install(m, i);
                self.machines[m].pulling = None;
                self.dispatch();
            }
            Ev::Accept(id) => {
                let facts = self.facts();
                if self.owner == Owner::Declines {
                    // the suggestion's machine and model, for the log
                    let s = self
                        .pod
                        .view(&facts, 0, &[])
                        .suggestions
                        .into_iter()
                        .find(|s| s.id == id);
                    if self.pod.hide(&id, &facts, &[]).is_ok() {
                        let s = s.expect("hide succeeded, so the suggestion was visible");
                        self.hides += 1;
                        self.hidden.push((self.now_ms, s.machine, s.model));
                    }
                } else if self
                    .pod
                    .load(&id, &facts, &[], &self.puller)
                    .now_or_never()
                    .unwrap()
                    .is_ok()
                {
                    self.loads += 1;
                    let started: Vec<_> = self.puller.0.lock().unwrap().drain(..).collect();
                    for (machine, model, bytes) in started {
                        let m = self
                            .machines
                            .iter()
                            .position(|x| x.name == machine)
                            .unwrap();
                        self.machines[m].pulling = Some((model.clone(), bytes));
                        let ms = bytes * 1000 / PULL_BYTES_PER_S;
                        self.at(self.now_ms + ms, Ev::PullDone(m, model));
                    }
                }
            }
        }
    }

    fn run(mut self) -> Summary {
        while let Some(((ms, _), ev)) = self.events.pop_first() {
            self.now_ms = ms;
            *self.clock.0.lock().unwrap() = self.epoch();
            self.handle(ev);
            if self.now_ms >= self.last_tick_ms + TICK_MS {
                self.tick();
            }
        }
        let mut w = self.waits_ms.clone();
        w.sort_unstable();
        let pct = |p: usize| {
            w.get((w.len() * p / 100).min(w.len().saturating_sub(1)))
                .copied()
                .unwrap_or(0)
        };
        Summary {
            requests: self.requests,
            served: w.len() as u32,
            unservable: self.unservable,
            wait_p50_ms: pct(50),
            wait_p95_ms: pct(95),
            wait_p99_ms: pct(99),
            wait_mean_ms: w.iter().sum::<u64>() / w.len().max(1) as u64,
            suggestions: self.shown.len() as u32,
            loads: self.loads,
            hides: self.hides,
            end_ms: self.now_ms,
            placements: self.placements,
            shown: self.shown,
            hidden: self.hidden,
        }
    }
}

pub fn run(seed: [u8; 32], owner: Owner) -> Summary {
    Sim::new(seed, owner).run()
}
