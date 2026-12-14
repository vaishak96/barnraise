//! The machine tuner on a virtual pod (tuner-11). Nothing here touches the network or a tokio
//! runtime. The parts that decide are the real ones: `Tuner` (`decide` and `gate`), `balance`
//! through `TunerService`, `rank_detail` and `Queue`. Made up: the machines' memory, speed, how
//! Ollama loads and evicts models, and the clock. The constants are in `MODEL_CONSTANTS`.
#![allow(dead_code)]
use barnraise::backend::LoadedModel;
use barnraise::balance::{LoadedFact, MachineView, ModelFact as BalanceModel};
use barnraise::db::Member;
use barnraise::fit::{KvShape, kv_per_token};
use barnraise::pool::{MemberState, rank_detail};
use barnraise::profile::Profile;
use barnraise::queue::{Job, Queue};
use barnraise::tune::{GIB, Hint, Installed, MemFacts, Mode, Os, OwnerState, Sample};
use barnraise::tuner::{Env, MemPs, PsCall, Tuner};
use barnraise::tuner_service::{HintSink, TunerService};
use futures_util::FutureExt;
use rand_chacha::ChaCha8Rng;
use rand_core::{Rng, SeedableRng};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Recorded in the golden file: change one and the golden file must be regenerated and reviewed.
pub const MODEL_CONSTANTS: &str = "20 machines; RAM 8-64 GiB unified; other apps use 30-50% of it; \
Ollama default keep-alive 300 s; a cold load reads 1 GiB/s plus 0.5 s; first token 0.3 s after start; \
requests run at most P_eff (1 on <24 GiB, else 2) at once, the rest queue inside Ollama; \
per-request speed tps/(1+0.35(n-1)); over 97% of RAM (swapping) every request runs at a quarter speed or slower; \
Ollama evicts the least recently used idle model to load another; 200 output tokens, 2048 context; \
tuner tick 10 s busy / 60 s idle; pool poll is the same tick; owner ceiling 4 (2 on 8 GiB)";

const T0: f64 = 1_700_000_000.0;
const OUT_TOKENS: f64 = 200.0;
const CTX: u32 = 2048;
const DEFAULT_KEEP_S: f64 = 300.0;
const LOAD_BPS: f64 = GIB as f64;
const LOAD_FIXED_S: f64 = 0.5;
const FIRST_TOKEN_S: f64 = 0.3;
const BUDGET: f64 = 0.97;
const BUSY_TICK_MS: u64 = 10_000;
const IDLE_TICK_MS: u64 = 60_000;
/// A level of memory use counts as a peak when it lasted this long.
const HOLD_MS: u64 = 30_000;

/// (name, size in bytes, share of requests out of 100 in scenario A and in B). The last is installed nowhere.
const MODELS: [(&str, u64, u64, u64); 9] = [
    ("m0", 4_000_000_000, 40, 5),
    ("m1", 2_000_000_000, 20, 30),
    ("m2", 8_000_000_000, 10, 2),
    ("m3", 1_000_000_000, 8, 25),
    ("m4", 14_000_000_000, 5, 3),
    ("m5", 4_500_000_000, 7, 3),
    ("m6", 700_000_000, 5, 30),
    ("m7", 5_000_000_000, 3, 1),
    ("ghost", 0, 2, 1),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scenario {
    /// Mixed popularity, bursts and long pauses.
    A,
    /// A third of the machines hold a big idle model; bursts of small-model requests.
    B,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Policy {
    /// Today: every machine runs at its ceiling, Ollama's own keep-alive.
    NoTuner,
    /// Every machine in Auto, the pool sending hints.
    Tuner,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub requests: u32,
    pub served: u32,
    pub unservable: u32,
    /// From arrival to the first token.
    pub wait_p50_ms: u64,
    pub wait_p95_ms: u64,
    /// From arrival to the last token.
    pub latency_p95_ms: u64,
    pub req_per_min_x100: u64,
    /// Memory the loaded models and their context use, summed over the pool, time-weighted.
    pub mem_mean_mib: u64,
    /// The highest share of one machine's RAM in use for 30 s or more (other apps included), per mille.
    pub mem_peak_permille: u64,
    /// Machine-seconds past 97% of RAM.
    pub thrash_s: u64,
    pub cold_loads: u32,
    pub tuner_reloads: u32,
    pub tuner_unloads: u32,
    pub tuner_preloads: u32,
    pub over_ceiling: u32,
    pub unlisted_runs: u32,
    pub unload_in_flight: u32,
    pub unload_gap_violations: u32,
    pub end_ms: u64,
}

impl Summary {
    pub fn hash(&self) -> u64 {
        format!("{self:?}")
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
            })
    }
}

#[derive(Default)]
struct Sink(Mutex<Vec<(String, Vec<Hint>)>>);
impl HintSink for Sink {
    async fn send(&self, machine: &str, hints: &[Hint]) -> Result<(), String> {
        self.0
            .lock()
            .unwrap()
            .push((machine.into(), hints.to_vec()));
        Ok(())
    }
}

struct Loaded {
    ready_at: f64,
    expires_at: f64,
    last_use: f64,
    /// The tuner pre-loaded or unloaded this: counted in its stats, not here.
    active: u32,
}

struct Req {
    model: usize,
    arrived_ms: u64,
    arrived_machine_ms: u64,
    remaining: f64,
    go_at_ms: u64,
    in_flight_at_start: u32,
    wait_s: f64,
    first_token_ms: u64,
}

struct Mach {
    name: String,
    ram: u64,
    bg: u64,
    tps: f64,
    peff: usize,
    ceiling: usize,
    installed: Vec<usize>,
    loaded: BTreeMap<usize, Loaded>,
    running: Vec<Req>,
    waiting: VecDeque<Req>,
    last_adv_ms: u64,
    stamp: u64,
    state: MemberState,
    tuner: Tuner<MemPs>,
    seen_calls: usize,
    hints: Vec<Hint>,
    last_unload_s: f64,
    last_by_model: HashMap<String, f64>,
    /// Extra memory the other programs take during a spike (scenario B).
    spike: u64,
}

enum Ev {
    Arrive(usize),
    Check(usize, u64),
    Ready(usize),
    Expire(usize),
    Poll,
    /// The member's other programs grow (true) or shrink (false) on machine `.0`.
    Spike(usize, bool),
}

fn shape_of(size: u64) -> KvShape {
    KvShape {
        layers: ((32.0 * size as f64 / 4e9).round() as u32).clamp(16, 80),
        kv_heads: 8,
        head_dim: 128,
    }
}

fn kv_bytes(model: usize) -> u64 {
    kv_per_token(Some(shape_of(MODELS[model].1))) * u64::from(CTX)
}

fn below(rng: &mut ChaCha8Rng, n: u64) -> u64 {
    rng.next_u64() % n
}

struct Sim {
    rng: ChaCha8Rng,
    scenario: Scenario,
    policy: Policy,
    machines: Vec<Mach>,
    queue: Queue<usize>,
    base: Instant,
    now_ms: u64,
    events: BTreeMap<(u64, u64), Ev>,
    seq: u64,
    svc: TunerService,
    sink: Sink,
    // measures
    waits_ms: Vec<u64>,
    latencies_ms: Vec<u64>,
    requests: u32,
    unservable: u32,
    in_system: u32,
    busy_ms: u64,
    last_event_ms: u64,
    last_done_ms: u64,
    mem_ms_sum: f64,
    peak_permille: u64,
    /// Per machine: (time, per mille of RAM in use) at each event of the last HOLD_MS.
    recent: Vec<VecDeque<(u64, u64)>>,
    thrash_ms: f64,
    cold_loads: u32,
    over_ceiling: u32,
    unlisted_runs: u32,
    unload_in_flight: u32,
    unload_gap_violations: u32,
    pending_polls: u32,
}

impl Sim {
    fn new(seed: [u8; 32], scenario: Scenario, policy: Policy) -> Sim {
        let mut rng = ChaCha8Rng::from_seed(seed);
        let mut machines = vec![];
        for i in 0..20usize {
            let ram_gb = [8u64, 16, 16, 24, 32, 32, 64][below(&mut rng, 7) as usize];
            let (ram_gb, tps) = if i < 2 {
                (16, 10.0)
            } else {
                (ram_gb, 8.0 + below(&mut rng, 48) as f64)
            };
            let ram = ram_gb * GIB;
            let bg = (ram as f64 * (0.30 + 0.20 * below(&mut rng, 100) as f64 / 100.0)) as u64;
            let mut state = MemberState {
                healthy: true,
                ..Default::default()
            };
            state.info.accepting = true;
            state.info.backend = "ollama".into();
            machines.push(Mach {
                name: format!("machine-{i:02}"),
                ram,
                bg,
                tps,
                peff: if ram_gb >= 24 { 2 } else { 1 },
                ceiling: if ram_gb >= 16 { 4 } else { 2 },
                installed: vec![],
                loaded: BTreeMap::new(),
                running: vec![],
                waiting: VecDeque::new(),
                last_adv_ms: 0,
                stamp: 0,
                state,
                tuner: Tuner::new(MemPs::default()),
                seen_calls: 0,
                hints: vec![],
                last_unload_s: f64::NEG_INFINITY,
                last_by_model: HashMap::new(),
                spike: 0,
            });
        }
        let mut sim = Sim {
            rng,
            scenario,
            policy,
            machines,
            queue: Queue::default(),
            base: Instant::now(),
            now_ms: 0,
            events: BTreeMap::new(),
            seq: 0,
            svc: TunerService::default(),
            sink: Sink::default(),
            waits_ms: vec![],
            latencies_ms: vec![],
            requests: 0,
            unservable: 0,
            in_system: 0,
            busy_ms: 0,
            last_event_ms: 0,
            last_done_ms: 0,
            mem_ms_sum: 0.0,
            peak_permille: 0,
            recent: vec![VecDeque::new(); 20],
            thrash_ms: 0.0,
            cold_loads: 0,
            over_ceiling: 0,
            unlisted_runs: 0,
            unload_in_flight: 0,
            unload_gap_violations: 0,
            pending_polls: 0,
        };
        sim.install_models();
        if scenario == Scenario::B {
            sim.squat();
        }
        sim.schedule_arrivals();
        sim.refresh_infos();
        sim.at(0, Ev::Poll);
        sim
    }

    fn install_models(&mut self) {
        let put = |s: &mut Sim, m: usize, model: usize| {
            if !s.machines[m].installed.contains(&model) {
                s.machines[m].installed.push(model);
            }
        };
        put(self, 0, 0);
        put(self, 1, 0);
        #[allow(clippy::needless_range_loop)] // the index is the model id
        for model in 1..8 {
            let want = 2 + below(&mut self.rng, 2) as usize;
            for _ in 0..40 {
                let held = self
                    .machines
                    .iter()
                    .filter(|m| m.installed.contains(&model))
                    .count();
                if held >= want {
                    break;
                }
                let m = below(&mut self.rng, 20) as usize;
                let fits = MODELS[model].1 as f64 * 1.25
                    <= (self.machines[m].ram - self.machines[m].bg) as f64 * 0.8;
                if fits {
                    put(self, m, model);
                }
            }
        }
    }

    /// Scenario B: a third of the machines hold their biggest model, idle. Every 4 minutes the
    /// member's other programs grow for 2 minutes until the machine is at 97% of RAM with that
    /// model loaded and nothing else (a browser, a video call).
    fn squat(&mut self) {
        for m in (0..20).step_by(3) {
            let (ram, bg) = (self.machines[m].ram, self.machines[m].bg);
            let room = (self.budget(m) - bg).saturating_sub(GIB);
            let big = self.machines[m]
                .installed
                .iter()
                .copied()
                .filter(|&i| MODELS[i].1 <= (ram / 2).min(room))
                .max_by_key(|&i| MODELS[i].1);
            let Some(model) = big else { continue };
            self.machines[m].spike = self.budget(m) - bg - MODELS[model].1;
            self.machines[m].loaded.insert(
                model,
                Loaded {
                    ready_at: 0.0,
                    expires_at: DEFAULT_KEEP_S,
                    last_use: 0.0,
                    active: 0,
                },
            );
            // it was loaded by a request barnraise served, so the tuner may unload it
            self.machines[m].tuner.begin(MODELS[model].0, T0);
            self.machines[m].tuner.end(MODELS[model].0, T0);
            self.at((DEFAULT_KEEP_S * 1000.0) as u64, Ev::Expire(m));
            let phase = below(&mut self.rng, 240_000);
            for k in 0..30u64 {
                self.at(phase + k * 240_000, Ev::Spike(m, true));
                self.at(phase + k * 240_000 + 120_000, Ev::Spike(m, false));
            }
        }
    }

    fn at(&mut self, ms: u64, ev: Ev) {
        self.seq += 1;
        self.events.insert((ms, self.seq), ev);
    }

    fn now_s(&self) -> f64 {
        self.now_ms as f64 / 1000.0
    }

    fn epoch(&self) -> f64 {
        T0 + self.now_s()
    }

    /// A: bursts of 25 about a second apart, 7 to 25 minutes between. B: bursts of 15, 40 to 150 s apart.
    fn schedule_arrivals(&mut self) {
        let (burst, pause_lo, pause_span) = match self.scenario {
            Scenario::A => (25, 420_000, 1_080_000),
            Scenario::B => (15, 40_000, 110_000),
        };
        let mut t = 0u64;
        for n in 0..500 {
            t += if n % burst == 0 {
                pause_lo + below(&mut self.rng, pause_span)
            } else {
                200 + below(&mut self.rng, 1800)
            };
            let mut r = below(&mut self.rng, 100);
            let model = MODELS
                .iter()
                .position(|m| {
                    let share = if self.scenario == Scenario::A {
                        m.2
                    } else {
                        m.3
                    };
                    let hit = r < share;
                    r = r.saturating_sub(share);
                    hit
                })
                .unwrap_or(8);
            self.at(t, Ev::Arrive(model));
        }
    }

    // ---- machine physics ------------------------------------------------------------

    fn weights(&self, m: usize) -> u64 {
        self.machines[m].loaded.keys().map(|&i| MODELS[i].1).sum()
    }

    fn models_mem(&self, m: usize) -> u64 {
        self.weights(m)
            + self.machines[m]
                .running
                .iter()
                .map(|r| kv_bytes(r.model))
                .sum::<u64>()
    }

    fn need(&self, m: usize) -> u64 {
        self.machines[m].bg + self.models_mem(m)
    }

    fn budget(&self, m: usize) -> u64 {
        (self.machines[m].ram as f64 * BUDGET) as u64
    }

    fn thrash(&self, m: usize) -> f64 {
        let (need, budget) = (self.need(m) as f64, self.budget(m) as f64);
        if need <= budget {
            1.0
        } else {
            0.25 * (budget / need).powi(3)
        }
    }

    fn rate(&self, m: usize) -> f64 {
        let mach = &self.machines[m];
        let n = mach
            .running
            .iter()
            .filter(|r| r.go_at_ms <= mach.last_adv_ms)
            .count()
            .max(1) as f64;
        mach.tps / (1.0 + 0.35 * (n - 1.0)) * self.thrash(m)
    }

    /// Move machine `m` to the present: running requests make progress.
    fn advance(&mut self, m: usize) {
        let dt = (self.now_ms - self.machines[m].last_adv_ms) as f64 / 1000.0;
        if dt > 0.0 {
            let rate = self.rate(m);
            let from = self.machines[m].last_adv_ms;
            for r in &mut self.machines[m].running {
                if r.go_at_ms <= from {
                    r.remaining -= rate * dt;
                }
            }
        }
        self.machines[m].last_adv_ms = self.now_ms;
    }

    /// The next time something on `m` finishes, given today's rate.
    fn reschedule(&mut self, m: usize) {
        self.machines[m].stamp += 1;
        let rate = self.rate(m);
        let next = self.machines[m]
            .running
            .iter()
            .filter(|r| r.go_at_ms <= self.now_ms)
            .map(|r| (r.remaining.max(0.0) / rate * 1000.0).ceil() as u64 + 1)
            .min();
        if let Some(dt) = next {
            let stamp = self.machines[m].stamp;
            self.at(self.now_ms + dt, Ev::Check(m, stamp));
        }
    }

    /// Make room for `model` and start loading it; the time it is ready.
    fn ensure_loaded(&mut self, m: usize, model: usize) -> f64 {
        let now = self.now_s();
        if let Some(l) = self.machines[m].loaded.get(&model) {
            return l.ready_at.max(now);
        }
        // Ollama frees the least recently used idle model while the new one does not fit
        while self.need(m) + MODELS[model].1 > self.budget(m) {
            let victim = self.machines[m]
                .loaded
                .iter()
                .filter(|(_, l)| l.active == 0 && l.ready_at <= now)
                .min_by(|a, b| a.1.last_use.total_cmp(&b.1.last_use))
                .map(|(&i, _)| i);
            match victim {
                Some(v) => {
                    self.machines[m].loaded.remove(&v);
                }
                None => break,
            }
        }
        self.cold_loads += 1;
        let ready = now + LOAD_FIXED_S + MODELS[model].1 as f64 / LOAD_BPS;
        self.machines[m].loaded.insert(
            model,
            Loaded {
                ready_at: ready,
                expires_at: now + DEFAULT_KEEP_S,
                last_use: now,
                active: 0,
            },
        );
        ready
    }

    /// Whether `model` can be loaded now: Ollama frees idle models, but never one in use.
    fn can_load(&self, m: usize, model: usize) -> bool {
        let now = self.now_s();
        if self.machines[m].loaded.contains_key(&model) {
            return true;
        }
        let evictable: u64 = self.machines[m]
            .loaded
            .iter()
            .filter(|(_, l)| l.active == 0 && l.ready_at <= now)
            .map(|(&i, _)| MODELS[i].1)
            .sum();
        self.need(m) - evictable + MODELS[model].1 <= self.budget(m)
    }

    /// Requests waiting inside Ollama take free slots when their model can be loaded.
    fn admit(&mut self, m: usize) {
        while self.machines[m].running.len() < self.machines[m].peff {
            let Some(front) = self.machines[m].waiting.front() else {
                break;
            };
            if !self.can_load(m, front.model) {
                break;
            }
            let req = self.machines[m].waiting.pop_front().unwrap();
            self.run_request(m, req);
        }
    }

    fn set_expiry(&mut self, m: usize, model: usize, secs: f64) {
        let at = self.now_s() + secs;
        if let Some(l) = self.machines[m].loaded.get_mut(&model) {
            l.expires_at = at;
        }
        let ms = self.now_ms + (secs * 1000.0).ceil() as u64;
        self.at(ms, Ev::Expire(m));
    }

    // ---- requests --------------------------------------------------------------------

    fn in_flight(&self, m: usize) -> usize {
        self.machines[m].running.len() + self.machines[m].waiting.len()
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

    fn start(&mut self, m: usize, model: usize, arrived_ms: u64) {
        self.advance(m);
        if !self.machines[m].installed.contains(&model) {
            self.unlisted_runs += 1;
        }
        if self.in_flight(m) + 1 > self.machines[m].ceiling {
            self.over_ceiling += 1;
        }
        let name = MODELS[model].0;
        let now = self.now_s();
        self.machines[m].state.in_flight = self.in_flight(m) + 1;
        let epoch = self.epoch();
        self.machines[m].last_by_model.insert(name.into(), epoch);
        if self.policy == Policy::Tuner {
            self.machines[m].tuner.begin(name, self.epoch());
        }
        let in_flight = self.in_flight(m) as u32 + 1;
        let req = Req {
            model,
            arrived_ms,
            arrived_machine_ms: self.now_ms,
            remaining: OUT_TOKENS,
            go_at_ms: 0,
            in_flight_at_start: in_flight,
            wait_s: 0.0,
            first_token_ms: 0,
        };
        self.machines[m].waiting.push_back(req);
        self.admit(m);
        let _ = now;
        self.reschedule(m);
    }

    /// A request gets a slot inside Ollama: its model loads if needed, then it runs.
    fn run_request(&mut self, m: usize, mut req: Req) {
        let ready = self.ensure_loaded(m, req.model);
        let now = self.now_s();
        let go = ready.max(now) + FIRST_TOKEN_S;
        req.wait_s = (self.now_ms - req.arrived_machine_ms) as f64 / 1000.0;
        req.go_at_ms = self.now_ms + ((go - now) * 1000.0).ceil() as u64;
        req.first_token_ms = req.go_at_ms;
        let l = self.machines[m].loaded.get_mut(&req.model).unwrap();
        l.active += 1;
        l.last_use = now;
        self.at(req.go_at_ms, Ev::Ready(m));
        self.machines[m].running.push(req);
    }

    fn finish(&mut self, m: usize, req: Req) {
        let now = self.now_s();
        let name = MODELS[req.model].0;
        self.waits_ms.push(req.first_token_ms - req.arrived_ms);
        self.latencies_ms.push(self.now_ms - req.arrived_ms);
        self.last_done_ms = self.now_ms;
        self.in_system -= 1;
        self.machines[m].state.in_flight = self.in_flight(m);
        let gen_s = (self.now_ms - req.first_token_ms) as f64 / 1000.0;
        if let Some(l) = self.machines[m].loaded.get_mut(&req.model) {
            l.active -= 1;
            l.last_use = now;
        }
        self.svc.record(
            self.epoch(),
            name,
            (self.now_ms - req.arrived_machine_ms) as f64 / 1000.0,
        );
        let mut keep = DEFAULT_KEEP_S;
        if self.policy == Policy::Tuner {
            let t = &self.machines[m].tuner;
            t.end(name, self.epoch());
            t.record(Sample {
                model: name.into(),
                at: self.epoch(),
                ctx_tokens: CTX,
                ttfb: (req.first_token_ms - req.arrived_machine_ms) as f64 / 1000.0,
                tps: OUT_TOKENS / gen_s.max(0.001),
                in_flight: req.in_flight_at_start,
                wait_s: req.wait_s,
            });
            if let Some(k) = t.keep_alive_for(name) {
                keep = f64::from(k);
            }
        }
        self.set_expiry(m, req.model, keep);
        self.admit(m);
    }

    fn dispatch(&mut self) {
        let mut q = std::mem::take(&mut self.queue);
        while let Some((w, m)) = q.grant_next(|j| self.place(j.model()).0) {
            let arrived = w.since.duration_since(self.base).as_millis() as u64;
            let model = MODELS.iter().position(|x| x.0 == w.job.model()).unwrap();
            self.start(m, model, arrived);
        }
        self.queue = q;
    }

    // ---- the pool's poll and the agents' ticks --------------------------------------------

    fn refresh_infos(&mut self) {
        let epoch = self.epoch();
        for m in 0..self.machines.len() {
            let need = self.need(m);
            let ram = self.machines[m].ram;
            let free = ram.saturating_sub(need);
            let loaded: Vec<usize> = self.machines[m].loaded.keys().copied().collect();
            let tuned = self.policy == Policy::Tuner;
            let ceiling = self.machines[m].ceiling;
            let detail: Vec<LoadedModel> = loaded
                .iter()
                .map(|&i| {
                    let l = &self.machines[m].loaded[&i];
                    LoadedModel {
                        name: MODELS[i].0.into(),
                        size: MODELS[i].1,
                        size_vram: MODELS[i].1,
                        in_flight: l.active,
                        context_length: Some(4096),
                        expires_at: Some(T0 + l.expires_at),
                    }
                })
                .collect();
            let installed = self.machines[m].installed.clone();
            let limit = self.machines[m].tuner.limit(ceiling);
            let mach = &mut self.machines[m];
            let info = &mut mach.state.info;
            info.max_concurrent = ceiling;
            info.models = installed.iter().map(|&i| MODELS[i].0.to_string()).collect();
            info.model_bytes = installed
                .iter()
                .map(|&i| (MODELS[i].0.to_string(), MODELS[i].1))
                .collect();
            info.model_shapes = installed
                .iter()
                .map(|&i| (MODELS[i].0.to_string(), shape_of(MODELS[i].1)))
                .collect();
            info.loaded = loaded.iter().map(|&i| MODELS[i].0.to_string()).collect();
            info.profile = Some(Profile {
                ram_gb: Some(ram as f64 / GIB as f64),
                free_gb: Some(free as f64 / GIB as f64),
                unified_memory: Some(true),
                ..Default::default()
            });
            mach.state.tps_by_model = installed
                .iter()
                .map(|&i| (MODELS[i].0.to_string(), (mach.tps, 5)))
                .collect();
            if tuned {
                info.limit = Some(limit);
                info.tuner_mode = Some(Mode::Auto);
                info.loaded_detail = detail.clone();
                mach.tuner.ps().set_loaded(detail);
            }
        }
        let _ = epoch;
    }

    fn env(&self, m: usize) -> Env {
        let mach = &self.machines[m];
        let free = mach.ram.saturating_sub(self.need(m));
        Env {
            now: self.epoch(),
            mode: Mode::Auto,
            owner: OwnerState {
                paused: false,
                idle_blocked: false,
                off_schedule: false,
                models: vec!["*".into()],
                ceiling: mach.ceiling,
            },
            mem: MemFacts {
                total: Some(mach.ram),
                free: Some(free),
                unified: true,
                discrete_gpu: false,
            },
            shapes: mach
                .installed
                .iter()
                .map(|&i| (MODELS[i].0.to_string(), shape_of(MODELS[i].1)))
                .collect(),
            installed: mach
                .installed
                .iter()
                .map(|&i| Installed {
                    name: MODELS[i].0.into(),
                    size: MODELS[i].1,
                })
                .collect(),
            hints: mach
                .hints
                .iter()
                .filter(|h| h.until > self.epoch())
                .cloned()
                .collect(),
            os: Os::Mac,
        }
    }

    /// What the tuner asked Ollama for since the last look, carried out.
    fn apply_calls(&mut self, m: usize) {
        let calls = self.machines[m].tuner.ps().calls();
        let fresh: Vec<PsCall> = calls[self.machines[m].seen_calls..].to_vec();
        self.machines[m].seen_calls = calls.len();
        for c in fresh {
            self.advance(m);
            match c {
                PsCall::Unload(name) => {
                    let model = MODELS.iter().position(|x| x.0 == name).unwrap();
                    let now = self.now_s();
                    if now - self.machines[m].last_unload_s < 29.999 {
                        self.unload_gap_violations += 1;
                    }
                    self.machines[m].last_unload_s = now;
                    if self.machines[m]
                        .loaded
                        .get(&model)
                        .is_some_and(|l| l.active > 0)
                    {
                        self.unload_in_flight += 1;
                    } else {
                        self.machines[m].loaded.remove(&model);
                    }
                }
                PsCall::Preload(name, secs) => {
                    let model = MODELS.iter().position(|x| x.0 == name).unwrap();
                    self.ensure_loaded(m, model);
                    self.set_expiry(m, model, f64::from(secs));
                }
            }
            self.admit(m);
            self.reschedule(m);
        }
    }

    fn views(&self) -> Vec<MachineView> {
        self.machines
            .iter()
            .enumerate()
            .map(|(m, mach)| MachineView {
                name: mach.name.clone(),
                mode: Mode::Auto,
                limit: mach.tuner.limit(mach.ceiling),
                in_flight: self.in_flight(m) as u32,
                mem: MemFacts {
                    total: Some(mach.ram),
                    free: Some(mach.ram.saturating_sub(self.need(m))),
                    unified: true,
                    discrete_gpu: false,
                },
                loaded: mach
                    .loaded
                    .iter()
                    .map(|(&i, l)| LoadedFact {
                        name: MODELS[i].0.into(),
                        size: MODELS[i].1,
                        in_flight: l.active,
                        last_request: mach.last_by_model.get(MODELS[i].0).copied(),
                    })
                    .collect(),
                models: mach
                    .installed
                    .iter()
                    .map(|&i| BalanceModel {
                        name: MODELS[i].0.into(),
                        bytes: Some(MODELS[i].1),
                        shape: Some(shape_of(MODELS[i].1)),
                    })
                    .collect(),
            })
            .collect()
    }

    fn poll(&mut self) {
        self.refresh_infos();
        if self.policy == Policy::Tuner {
            for m in 0..self.machines.len() {
                let env = self.env(m);
                self.machines[m].tuner.tick(&env).now_or_never().unwrap();
                self.apply_calls(m);
            }
            self.refresh_infos();
            let waiting: HashSet<String> = self
                .queue
                .waiting()
                .map(|w| w.job.model().to_string())
                .collect();
            let views = self.views();
            let epoch = self.epoch();
            self.svc
                .run(&views, &waiting, &self.sink, epoch)
                .now_or_never()
                .unwrap();
            let sent: Vec<(String, Vec<Hint>)> = std::mem::take(&mut *self.sink.0.lock().unwrap());
            for (name, hints) in sent {
                let m = self.machines.iter().position(|x| x.name == name).unwrap();
                let mach = &mut self.machines[m];
                mach.hints.retain(|h| {
                    h.until > epoch && !hints.iter().any(|n| n.model == h.model && n.kind == h.kind)
                });
                mach.hints.extend(hints);
            }
        }
        self.dispatch();
    }

    // ---- the loop ----------------------------------------------------------------------

    fn measure(&mut self, to_ms: u64) {
        let dt = (to_ms - self.last_event_ms) as f64;
        if dt > 0.0 && self.last_done_ms == 0 || self.requests_left() {
            let mem: u64 = (0..self.machines.len()).map(|m| self.models_mem(m)).sum();
            self.mem_ms_sum += mem as f64 * dt;
            if self.in_system > 0 {
                self.busy_ms += to_ms - self.last_event_ms;
            }
            for m in 0..self.machines.len() {
                if self.need(m) > self.budget(m) {
                    self.thrash_ms += dt;
                }
            }
        }
        self.last_event_ms = to_ms;
    }

    fn requests_left(&self) -> bool {
        self.waits_ms.len() as u32 + self.unservable < 500
    }

    /// The highest use of one machine's RAM that lasted at least `HOLD_MS` (a tick can not react to less).
    fn sample_peak(&mut self) {
        for m in 0..self.machines.len() {
            let p = self.need(m) * 1000 / self.machines[m].ram;
            let q = &mut self.recent[m];
            q.push_back((self.now_ms, p));
            while q.len() > 1 && q[1].0 + HOLD_MS <= self.now_ms {
                q.pop_front();
            }
            if q.front().is_some_and(|f| f.0 + HOLD_MS <= self.now_ms + 1) || q.len() > 1 {
                let held = q.iter().map(|x| x.1).min().unwrap_or(0);
                if q.front().is_some_and(|f| f.0 + HOLD_MS <= self.now_ms) {
                    self.peak_permille = self.peak_permille.max(held);
                }
            }
        }
    }

    fn handle(&mut self, ev: Ev) {
        match ev {
            Ev::Arrive(model) => {
                self.requests += 1;
                let name = MODELS[model].0;
                match self.place(name) {
                    (Some(m), _) => {
                        self.in_system += 1;
                        self.start(m, model, self.now_ms);
                    }
                    (None, true) => {
                        self.in_system += 1;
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
                    (None, false) => self.unservable += 1,
                }
            }
            Ev::Ready(m) => {
                self.advance(m);
                self.reschedule(m);
            }
            Ev::Check(m, stamp) => {
                if self.machines[m].stamp != stamp {
                    return;
                }
                self.advance(m);
                let mut i = 0;
                while i < self.machines[m].running.len() {
                    let r = &self.machines[m].running[i];
                    if r.go_at_ms <= self.now_ms && r.remaining <= 1e-6 {
                        let r = self.machines[m].running.remove(i);
                        self.finish(m, r);
                    } else {
                        i += 1;
                    }
                }
                self.reschedule(m);
                self.dispatch();
            }
            Ev::Expire(m) => {
                self.advance(m);
                let now = self.now_s();
                self.machines[m]
                    .loaded
                    .retain(|_, l| l.active > 0 || l.ready_at > now || l.expires_at > now);
                self.admit(m);
                self.reschedule(m);
            }
            Ev::Spike(m, on) => {
                self.advance(m);
                let extra = self.machines[m].spike;
                if on {
                    self.machines[m].bg += extra;
                } else {
                    self.machines[m].bg -= extra;
                }
                self.admit(m);
                self.reschedule(m);
            }
            Ev::Poll => {
                self.poll();
                let busy = self.in_system > 0;
                let more = self.events.values().any(|e| !matches!(e, Ev::Poll));
                if more || busy {
                    let gap = if busy { BUSY_TICK_MS } else { IDLE_TICK_MS };
                    self.at(self.now_ms + gap, Ev::Poll);
                }
            }
        }
    }

    fn run(mut self) -> Summary {
        let mut steps = 0u64;
        while let Some(((ms, _), ev)) = self.events.pop_first() {
            steps += 1;
            assert!(
                steps < 200_000,
                "the simulation does not end: t={ms} ms, {} queued, {} in the system, {} events",
                self.queue.len(),
                self.in_system,
                self.events.len()
            );
            self.measure(ms);
            self.now_ms = ms;
            self.handle(ev);
            self.sample_peak();
        }
        let mut w = self.waits_ms.clone();
        w.sort_unstable();
        let mut l = self.latencies_ms.clone();
        l.sort_unstable();
        let pct = |v: &Vec<u64>, p: usize| {
            v.get((v.len() * p / 100).min(v.len().saturating_sub(1)))
                .copied()
                .unwrap_or(0)
        };
        let mut reloads = 0;
        let mut unloads = 0;
        let mut preloads = 0;
        for m in &self.machines {
            let st = m.tuner.stats(m.ceiling);
            reloads += st.reloads as u32;
            for c in &st.actions {
                match c.kind.as_str() {
                    "unload" => unloads += c.n as u32,
                    "preload" => preloads += c.n as u32,
                    _ => {}
                }
            }
        }
        let busy_min = self.busy_ms as f64 / 60_000.0;
        let active_ms = self.last_done_ms.max(1) as f64;
        Summary {
            requests: self.requests,
            served: w.len() as u32,
            unservable: self.unservable,
            wait_p50_ms: pct(&w, 50),
            wait_p95_ms: pct(&w, 95),
            latency_p95_ms: pct(&l, 95),
            req_per_min_x100: (w.len() as f64 / busy_min.max(1e-9) * 100.0).round() as u64,
            mem_mean_mib: (self.mem_ms_sum / active_ms / (1024.0 * 1024.0)).round() as u64,
            mem_peak_permille: self.peak_permille,
            thrash_s: (self.thrash_ms / 1000.0).round() as u64,
            cold_loads: self.cold_loads,
            tuner_reloads: reloads,
            tuner_unloads: unloads,
            tuner_preloads: preloads,
            over_ceiling: self.over_ceiling,
            unlisted_runs: self.unlisted_runs,
            unload_in_flight: self.unload_in_flight,
            unload_gap_violations: self.unload_gap_violations,
            end_ms: self.now_ms,
        }
    }
}

pub fn run_tuner(seed: [u8; 32], scenario: Scenario, policy: Policy) -> Summary {
    Sim::new(seed, scenario, policy).run()
}
