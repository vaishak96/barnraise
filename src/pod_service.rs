//! The shell around `pod`: remembers waits and what the owner settled, snapshots the machines,
//! and starts a download when the owner says "Load it" (spec 14, module 3).

use crate::link;
use crate::pod::Reason;
use crate::pod::{
    BackendKind, Cfg, Input, MachineFacts, ModelFact, PodCard, Pulling, Seen, Suggestion, Wait,
    advise, card, dismissed, shown,
};
use crate::pool::Pool;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Seconds since the Unix epoch, as everywhere else (`util::now_ts`).
pub trait Clock: Send + Sync {
    fn now(&self) -> f64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> f64 {
        crate::util::now_ts()
    }
}

pub trait SuggestStore: Send + Sync {
    fn load(&self) -> Vec<Seen>;
    fn save(&self, s: &Seen);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    /// The card is stale: the pod no longer makes this suggestion.
    UnknownSuggestion,
    MachineGone,
    /// The machine said no (not allowed, busy, disk).
    Refused(String),
    Unreachable,
}

/// Start a download on one machine. Production: the pool's link to the agent.
pub trait Puller {
    fn pull(
        &self,
        machine: &str,
        model: &str,
        bytes: u64,
    ) -> impl std::future::Future<Output = Result<(), LoadError>> + Send;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loading {
    pub machine: String,
    pub model: String,
    pub completed: u64,
    pub total: u64,
}

#[derive(Debug, Clone)]
pub struct PodView {
    pub card: PodCard,
    pub suggestions: Vec<Suggestion>,
    pub loading: Vec<Loading>,
    /// Machines whose member has not allowed downloads.
    pub cannot_load: Vec<String>,
}

impl LoadError {
    /// What the owner reads when "Load it" does not work.
    pub fn message(&self) -> String {
        match self {
            LoadError::UnknownSuggestion => {
                "That suggestion is out of date: the pool no longer makes it. Look at the card again.".into()
            }
            LoadError::MachineGone => "That machine has left the pool.".into(),
            LoadError::Refused(why) => format!("The machine said no: {why}"),
            LoadError::Unreachable => "The machine did not answer.".into(),
        }
    }
}

impl PodView {
    /// The Pod card as JSON for the app. Members get the card without suggestions or progress.
    pub fn to_json(&self, address: &str, with_suggestions: bool) -> serde_json::Value {
        use serde_json::json;
        let gib = |b: u64| (b as f64 / GIB * 10.0).round() / 10.0;
        let gb = |b: u64| format!("{:.1} GB", b as f64 / 1e9);
        let c = &self.card;
        let mut j = json!({
            "address": address, "machines": c.machines,
            "total_mem_gb": gib(c.total_mem), "free_mem_gb": gib(c.free_mem),
            "memory_note": match c.hiding_memory {
                0 => String::new(),
                1 => "1 machine hides memory".to_string(),
                n => format!("{n} machines hide memory"),
            },
            "models": c.models.iter().map(|m| json!({"name": m.name, "machines": m.machines, "loaded": m.loaded})).collect::<Vec<_>>(),
            "queue_depth": c.queue_depth, "cannot_load": self.cannot_load,
        });
        if with_suggestions {
            j["suggestions"] = self
                .suggestions
                .iter()
                .map(|s| {
                    let mut text = format!("Load {} on {}? ", s.model, s.machine);
                    text += &match s.reason {
                        Reason::NoMachine => "No machine can serve it now.".to_string(),
                        Reason::Waited => format!(
                            "{} for it waited up to {} s in the last 10 minutes.",
                            if s.waits == 1 {
                                "1 request".to_string()
                            } else {
                                format!("{} requests", s.waits)
                            },
                            s.longest_s.round()
                        ),
                    };
                    text += &format!(" Download {}.", gb(s.bytes));
                    if let Some(d) = s.needs_disk {
                        text += &format!(" Needs about {} of free disk space.", gb(d));
                    }
                    if let Some(m) = s.needs_mem {
                        text += &format!(" Needs about {} of free memory.", gb(m));
                    }
                    json!({"id": s.id, "machine": s.machine, "model": s.model, "text": text})
                })
                .collect();
            j["loading"] = self
                .loading
                .iter()
                .map(|l| {
                    json!({"machine": l.machine, "model": l.model,
                                "pct": (l.completed * 100).checked_div(l.total).unwrap_or(0)})
                })
                .collect();
        }
        j
    }
}

pub struct PodService {
    cfg: Mutex<Cfg>,
    store: Arc<dyn SuggestStore>,
    clock: Arc<dyn Clock>,
    waits: Mutex<VecDeque<Wait>>,
    seen: Mutex<Vec<Seen>>,
    /// machine -> (model, bytes, since): loads that were accepted and have not shown up yet.
    loading: Mutex<Vec<(String, String, u64, f64)>>,
    /// The address members use to reach the pool; shown on the Pod card.
    address: Mutex<String>,
    shown: AtomicU64,
    loaded: AtomicU64,
    hidden: AtomicU64,
}

impl PodService {
    pub fn new(store: Arc<dyn SuggestStore>, clock: Arc<dyn Clock>) -> Self {
        let seen = store.load();
        Self {
            cfg: Mutex::new(Cfg::default()),
            store,
            clock,
            waits: Mutex::default(),
            seen: Mutex::new(seen),
            loading: Mutex::default(),
            address: Mutex::default(),
            shown: AtomicU64::new(0),
            loaded: AtomicU64::new(0),
            hidden: AtomicU64::new(0),
        }
    }

    /// Keep a wait for the length of the pod's window. Never touches the queue or SQLite.
    pub fn record_wait(&self, w: Wait) {
        let window = lock(&self.cfg).window_s;
        let now = self.clock.now();
        let mut q = lock(&self.waits);
        q.push_back(w);
        q.retain(|w| w.at >= now - window);
    }

    /// The waits still inside the window.
    pub fn waits(&self) -> Vec<Wait> {
        let window = lock(&self.cfg).window_s;
        let now = self.clock.now();
        let mut q = lock(&self.waits);
        q.retain(|w| w.at >= now - window);
        q.iter().cloned().collect()
    }

    pub fn set_address(&self, url: &str) {
        *lock(&self.address) = url.to_string();
    }

    pub fn set_cfg(&self, cfg: Cfg) {
        *lock(&self.cfg) = cfg;
    }

    /// (shown, loaded, hidden) suggestions since the pool started.
    pub fn counts(&self) -> (u64, u64, u64) {
        let n = |c: &AtomicU64| c.load(Ordering::SeqCst);
        (n(&self.shown), n(&self.loaded), n(&self.hidden))
    }

    /// The machines as the pod sees them: a load that was accepted counts as pulling until the
    /// agent reports it or the model is listed (or ten minutes pass).
    fn with_loading(&self, facts: &[MachineFacts], now: f64) -> Vec<MachineFacts> {
        let mut facts = facts.to_vec();
        let mut loading = lock(&self.loading);
        loading.retain(|(machine, model, _, since)| {
            now - since < 600.0
                && facts
                    .iter()
                    .any(|m| &m.name == machine && !m.models.iter().any(|f| &f.name == model))
        });
        for (machine, model, bytes, _) in loading.iter() {
            if let Some(m) = facts.iter_mut().find(|m| &m.name == machine)
                && m.pulling.is_none()
            {
                m.pulling = Some(Pulling {
                    model: model.clone(),
                    completed: 0,
                    total: *bytes,
                });
            }
        }
        facts
    }

    fn suggest(&self, facts: &[MachineFacts], queued: &[Wait], now: f64) -> Vec<Suggestion> {
        let (mut waits, seen, cfg) = (
            self.waits(),
            lock(&self.seen).clone(),
            lock(&self.cfg).clone(),
        );
        waits.extend_from_slice(queued);
        advise(
            &Input {
                machines: facts,
                waits: &waits,
                memory: &seen,
                cfg: &cfg,
            },
            now,
        )
    }

    /// The Pod card and the suggestions to show. A suggestion seen for the first time is
    /// marked shown and remembered.
    pub fn view(&self, facts: &[MachineFacts], queue_depth: usize, queued: &[Wait]) -> PodView {
        let now = self.clock.now();
        let facts = self.with_loading(facts, now);
        let suggestions = self.suggest(&facts, queued, now);
        {
            let mut seen = lock(&self.seen);
            for s in &suggestions {
                match seen
                    .iter_mut()
                    .find(|e| e.machine == s.machine && e.model == s.model)
                {
                    Some(e) => {
                        e.last_shown = now;
                        self.store.save(e);
                    }
                    None => {
                        let e = shown(s, now);
                        self.store.save(&e);
                        seen.push(e);
                        self.shown.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
        }
        PodView {
            card: card(&facts, queue_depth),
            suggestions,
            loading: facts
                .iter()
                .filter_map(|m| {
                    let p = m.pulling.as_ref()?;
                    Some(Loading {
                        machine: m.name.clone(),
                        model: p.model.clone(),
                        completed: p.completed,
                        total: p.total,
                    })
                })
                .collect(),
            cannot_load: facts
                .iter()
                .filter(|m| !m.can_pull)
                .map(|m| m.name.clone())
                .collect(),
        }
    }

    fn find(
        &self,
        id: &str,
        facts: &[MachineFacts],
        queued: &[Wait],
        now: f64,
    ) -> Result<Suggestion, LoadError> {
        let facts = self.with_loading(facts, now);
        self.suggest(&facts, queued, now)
            .into_iter()
            .find(|s| s.id == id)
            .ok_or(LoadError::UnknownSuggestion)
    }

    fn remember(&self, e: Seen) {
        self.store.save(&e);
        let mut seen = lock(&self.seen);
        seen.retain(|x| !(x.machine == e.machine && x.model == e.model));
        seen.push(e);
    }

    /// "Load it": ask the machine to download the model. The suggestion is re-made first, so a
    /// stale card is refused.
    pub async fn load(
        &self,
        id: &str,
        facts: &[MachineFacts],
        queued: &[Wait],
        puller: &impl Puller,
    ) -> Result<(), LoadError> {
        let now = self.clock.now();
        let s = self.find(id, facts, queued, now)?;
        puller.pull(&s.machine, &s.model, s.bytes).await?;
        let prior = lock(&self.seen)
            .iter()
            .find(|e| e.machine == s.machine && e.model == s.model)
            .cloned();
        self.remember(Seen {
            loaded_at: Some(now),
            ..prior.unwrap_or_else(|| shown(&s, now))
        });
        lock(&self.loading).push((s.machine, s.model, s.bytes, now));
        self.loaded.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// "Not now": hide the suggestion for seven days.
    pub fn hide(&self, id: &str, facts: &[MachineFacts], queued: &[Wait]) -> Result<(), LoadError> {
        let now = self.clock.now();
        let s = self.find(id, facts, queued, now)?;
        let cfg = lock(&self.cfg).clone();
        self.remember(dismissed(&s, now, &cfg));
        self.hidden.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

const GIB: f64 = 1_073_741_824.0;

/// What the pod sees of every machine: the only code that reads `Info` for the pod.
pub fn facts(pool: &Pool) -> Vec<MachineFacts> {
    let members = pool.db.members();
    let inner = lock(&pool.inner);
    members
        .iter()
        .map(|m| {
            let default = Default::default();
            let s = inner.state.get(&m.name).unwrap_or(&default);
            let i = &s.info;
            let bytes = |gb: Option<f64>| gb.map(|g| (g * GIB) as u64);
            let p = i.profile.as_ref();
            MachineFacts {
                name: m.name.clone(),
                backend: if i.backend == "ollama" {
                    BackendKind::Ollama
                } else {
                    BackendKind::Other
                },
                healthy: s.healthy,
                accepting: i.accepting,
                in_flight: s.in_flight.max(i.in_flight) as u32,
                models: i
                    .models
                    .iter()
                    .map(|n| ModelFact {
                        name: n.clone(),
                        bytes: i.model_bytes.get(n).copied().unwrap_or(0),
                        kv: i.model_shapes.get(n).copied(),
                    })
                    .collect(),
                loaded: i.loaded.clone(),
                free_mem: bytes(p.and_then(|p| p.free_gb)),
                total_mem: bytes(p.and_then(|p| p.vram_gb.or(p.ram_gb))),
                free_disk: bytes(p.and_then(|p| p.free_disk_gb)),
                can_pull: i.allow_pull,
                pulling: (i.pull.state == "pulling").then(|| Pulling {
                    model: i.pull.model.clone(),
                    completed: i.pull.completed,
                    total: i.pull.total,
                }),
            }
        })
        .collect()
}

/// Production puller: `POST /barnraise/pull` over the pool's link to the agent.
pub struct PoolPuller<'a>(pub &'a Pool);

impl Puller for PoolPuller<'_> {
    async fn pull(&self, machine: &str, model: &str, bytes: u64) -> Result<(), LoadError> {
        let m = self.0.db.member(machine).ok_or(LoadError::MachineGone)?;
        let body = serde_json::json!({"model": model, "bytes": bytes}).to_string();
        let r = self
            .0
            .call(
                &m,
                hyper::Method::POST,
                "/barnraise/pull",
                link::full(body.into()),
            )
            .await
            .map_err(|_| LoadError::Unreachable)?;
        match r.status() {
            202 => Ok(()),
            code => {
                let text = r.bytes().await.unwrap_or_default();
                let said = serde_json::from_slice::<serde_json::Value>(&text)
                    .ok()
                    .and_then(|v| {
                        v["error"]["message"]
                            .as_str()
                            .or(v["error"].as_str())
                            .map(String::from)
                    })
                    .unwrap_or_else(|| format!("the machine answered {code}"));
                Err(LoadError::Refused(said))
            }
        }
    }
}

impl Pool {
    pub fn pod_view(&self) -> PodView {
        self.pod
            .view(&facts(self), self.queue_depth(), &self.queued_waits())
    }

    /// The Pod card for member screens: no suggestions, and nothing is marked shown.
    pub fn pod_card_json(&self) -> serde_json::Value {
        let facts = facts(self);
        PodView {
            card: card(&facts, self.queue_depth()),
            suggestions: vec![],
            loading: vec![],
            cannot_load: vec![],
        }
        .to_json(&lock(&self.pod.address).clone(), false)
    }

    pub async fn pod_load(&self, id: &str) -> Result<(), LoadError> {
        self.pod
            .load(id, &facts(self), &self.queued_waits(), &PoolPuller(self))
            .await
    }

    pub fn pod_hide(&self, id: &str) -> Result<(), LoadError> {
        self.pod.hide(id, &facts(self), &self.queued_waits())
    }

    /// "Stop" on a download: the agent closes the connection to its backend.
    pub async fn pod_stop(&self, machine: &str) -> Result<(), LoadError> {
        let m = self.db.member(machine).ok_or(LoadError::MachineGone)?;
        self.call(&m, hyper::Method::DELETE, "/barnraise/pull", link::empty())
            .await
            .map(|_| ())
            .map_err(|_| LoadError::Unreachable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pod::WaitKind;

    const GIB: u64 = 1 << 30;
    const FOUR_GB: u64 = 4_000_000_000;

    struct ManualClock(Mutex<f64>);
    impl Clock for ManualClock {
        fn now(&self) -> f64 {
            *self.0.lock().unwrap()
        }
    }
    impl ManualClock {
        fn advance(&self, s: f64) {
            *self.0.lock().unwrap() += s;
        }
    }

    #[derive(Default)]
    struct MemStore(Mutex<Vec<Seen>>);
    impl SuggestStore for MemStore {
        fn load(&self) -> Vec<Seen> {
            self.0.lock().unwrap().clone()
        }
        fn save(&self, s: &Seen) {
            let mut v = self.0.lock().unwrap();
            v.retain(|x| !(x.machine == s.machine && x.model == s.model));
            v.push(s.clone());
        }
    }

    struct FakePuller(
        Mutex<Result<(), LoadError>>,
        Mutex<Vec<(String, String, u64)>>,
    );
    impl FakePuller {
        fn answering(r: Result<(), LoadError>) -> Self {
            Self(Mutex::new(r), Mutex::default())
        }
    }
    impl Puller for FakePuller {
        async fn pull(&self, machine: &str, model: &str, bytes: u64) -> Result<(), LoadError> {
            self.1
                .lock()
                .unwrap()
                .push((machine.into(), model.into(), bytes));
            self.0.lock().unwrap().clone()
        }
    }

    fn machine(name: &str, models: &[&str]) -> MachineFacts {
        MachineFacts {
            name: name.into(),
            backend: BackendKind::Ollama,
            healthy: true,
            accepting: true,
            in_flight: 0,
            models: models
                .iter()
                .map(|m| ModelFact {
                    name: (*m).into(),
                    bytes: FOUR_GB,
                    kv: None,
                })
                .collect(),
            loaded: vec![],
            free_mem: Some(16 * GIB),
            total_mem: Some(32 * GIB),
            free_disk: Some(500 * GIB),
            can_pull: true,
            pulling: None,
        }
    }

    const T0: f64 = 1_000_000.0;

    fn svc() -> (PodService, Arc<ManualClock>, Arc<MemStore>) {
        let (clock, store) = (
            Arc::new(ManualClock(Mutex::new(T0))),
            Arc::new(MemStore::default()),
        );
        (PodService::new(store.clone(), clock.clone()), clock, store)
    }

    fn slow(svc: &PodService, clock: &ManualClock) {
        svc.record_wait(Wait {
            model: "q:4b".into(),
            waited_s: 30.0,
            at: clock.now() - 5.0,
            kind: WaitKind::Queued,
        });
    }

    /// "big" has the model, "small" lacks it.
    fn pair() -> Vec<MachineFacts> {
        vec![machine("big", &["q:4b"]), machine("small", &[])]
    }

    #[test]
    fn only_the_last_ten_minutes_of_waits_are_kept() {
        let (s, clock, _) = svc();
        let w = |ago: f64| Wait {
            model: "q:4b".into(),
            waited_s: 1.0,
            at: T0 - ago,
            kind: WaitKind::Queued,
        };
        s.record_wait(w(601.0));
        s.record_wait(w(100.0));
        assert_eq!(s.waits().len(), 1);
        clock.advance(500.0);
        assert_eq!(s.waits().len(), 1);
        clock.advance(101.0);
        assert!(s.waits().is_empty());
    }

    #[test]
    fn the_view_makes_a_suggestion_marks_it_shown_and_remembers_that() {
        let (s, clock, store) = svc();
        slow(&s, &clock);
        let v = s.view(&pair(), 3, &[]);
        assert_eq!(v.card.queue_depth, 3);
        assert_eq!(
            v.suggestions
                .iter()
                .map(|x| (x.machine.as_str(), x.model.as_str()))
                .collect::<Vec<_>>(),
            [("small", "q:4b")]
        );
        assert_eq!(store.load().len(), 1, "persisted");
        assert_eq!(
            s.view(&pair(), 0, &[]).suggestions.len(),
            1,
            "still visible"
        );
        assert_eq!(s.counts(), (1, 0, 0), "counted once");
    }

    #[test]
    fn not_now_survives_a_restart_and_ends_after_seven_days() {
        let (s, clock, store) = svc();
        slow(&s, &clock);
        let id = s.view(&pair(), 0, &[]).suggestions[0].id.clone();
        s.hide(&id, &pair(), &[]).unwrap();
        assert!(s.view(&pair(), 0, &[]).suggestions.is_empty());
        // a new service over the same store (the pool restarted)
        let again = PodService::new(store.clone(), clock.clone());
        slow(&again, &clock);
        assert!(again.view(&pair(), 0, &[]).suggestions.is_empty());
        clock.advance(604_801.0);
        slow(&again, &clock);
        assert_eq!(again.view(&pair(), 0, &[]).suggestions.len(), 1);
        assert_eq!(s.counts(), (1, 0, 1));
    }

    #[tokio::test]
    async fn load_refuses_a_stale_card_and_maps_what_the_machine_says() {
        let (s, clock, _) = svc();
        slow(&s, &clock);
        let ok = FakePuller::answering(Ok(()));
        assert_eq!(
            s.load("nope", &pair(), &[], &ok).await,
            Err(LoadError::UnknownSuggestion)
        );
        assert!(ok.1.lock().unwrap().is_empty());
        let id = s.view(&pair(), 0, &[]).suggestions[0].id.clone();
        for answer in [
            LoadError::Refused("not allowed".into()),
            LoadError::Unreachable,
            LoadError::MachineGone,
        ] {
            let p = FakePuller::answering(Err(answer.clone()));
            assert_eq!(s.load(&id, &pair(), &[], &p).await, Err(answer));
        }
        // a hidden suggestion is stale too
        s.hide(&id, &pair(), &[]).unwrap();
        assert_eq!(
            s.load(&id, &pair(), &[], &ok).await,
            Err(LoadError::UnknownSuggestion)
        );
    }

    #[tokio::test]
    async fn a_successful_load_shows_the_machine_pulling_until_the_model_is_listed() {
        let (s, clock, store) = svc();
        slow(&s, &clock);
        let id = s.view(&pair(), 0, &[]).suggestions[0].id.clone();
        let p = FakePuller::answering(Ok(()));
        s.load(&id, &pair(), &[], &p).await.unwrap();
        assert_eq!(
            p.1.lock().unwrap().clone(),
            [("small".to_string(), "q:4b".to_string(), FOUR_GB)]
        );
        assert!(store.load()[0].loaded_at.is_some());
        let v = s.view(&pair(), 0, &[]);
        assert!(
            v.suggestions.is_empty(),
            "no second suggestion for a machine that is pulling"
        );
        assert_eq!(
            v.loading,
            [Loading {
                machine: "small".into(),
                model: "q:4b".into(),
                completed: 0,
                total: FOUR_GB
            }]
        );
        // the agent's own progress takes over
        let mut ms = pair();
        ms[1].pulling = Some(Pulling {
            model: "q:4b".into(),
            completed: 1_000_000_000,
            total: FOUR_GB,
        });
        assert_eq!(s.view(&ms, 0, &[]).loading[0].completed, 1_000_000_000);
        // done: the machine lists the model
        let done = vec![machine("big", &["q:4b"]), machine("small", &["q:4b"])];
        assert!(s.view(&done, 0, &[]).loading.is_empty());
        assert_eq!(s.counts(), (1, 1, 0));
    }

    #[test]
    fn the_view_names_machines_that_may_not_download() {
        let (s, _, _) = svc();
        let mut ms = pair();
        ms[1].can_pull = false;
        assert_eq!(s.view(&ms, 0, &[]).cannot_load, ["small"]);
    }

    #[test]
    fn the_json_says_it_in_plain_words_and_members_get_no_suggestions() {
        let (s, clock, _) = svc();
        s.record_wait(Wait {
            model: "q:4b".into(),
            waited_s: 38.0,
            at: clock.now() - 5.0,
            kind: WaitKind::Queued,
        });
        let hides = |name: &str, can_pull: bool| MachineFacts {
            free_mem: None,
            total_mem: None,
            free_disk: None,
            can_pull,
            ..machine(name, &[])
        };
        let ms = vec![
            machine("big", &["q:4b"]),
            hides("small", true),
            hides("shy", false),
        ];
        let v = s.view(&ms, 2, &[]);
        let j = v.to_json("https://pool:8740", true);
        assert_eq!(j["address"], "https://pool:8740");
        assert_eq!(
            (j["machines"].as_u64(), j["queue_depth"].as_u64()),
            (Some(3), Some(2))
        );
        assert_eq!(
            (j["total_mem_gb"].as_f64(), j["free_mem_gb"].as_f64()),
            (Some(32.0), Some(16.0))
        );
        assert_eq!(j["memory_note"], "2 machines hide memory");
        assert_eq!(j["cannot_load"], serde_json::json!(["shy"]));
        assert_eq!(
            j["models"],
            serde_json::json!([{"name": "q:4b", "machines": 1, "loaded": 0}])
        );
        assert_eq!(
            j["suggestions"][0]["text"],
            "Load q:4b on small? 1 request for it waited up to 38 s in the last 10 minutes. \
             Download 4.0 GB. Needs about 5.5 GB of free disk space. Needs about 5.7 GB of free memory."
        );
        assert_eq!(j["suggestions"][0]["machine"], "small");
        let member = v.to_json("https://pool:8740", false);
        assert!(member.get("suggestions").is_none() && member.get("loading").is_none());
        assert_eq!(member["machines"], 3);
    }

    #[test]
    fn a_request_still_waiting_already_counts_as_a_wait() {
        let (s, clock, _) = svc();
        let still_waiting = [Wait {
            model: "q:4b".into(),
            waited_s: 30.0,
            at: clock.now(),
            kind: WaitKind::Queued,
        }];
        assert_eq!(s.view(&pair(), 1, &still_waiting).suggestions.len(), 1);
        assert!(
            s.view(&pair(), 0, &[]).suggestions.is_empty(),
            "nothing finished, nothing waiting"
        );
    }

    #[test]
    fn the_hourly_gap_is_still_measured_from_the_last_showing_after_a_restart() {
        let (s, clock, store) = svc();
        slow(&s, &clock);
        assert_eq!(s.view(&pair(), 0, &[]).suggestions.len(), 1); // shown to "small" at T0
        clock.advance(3000.0);
        slow(&s, &clock);
        assert_eq!(s.view(&pair(), 0, &[]).suggestions.len(), 1); // still showing at T0 + 3000
        clock.advance(700.0); // an hour after the first showing, 700 s after the last
        let again = PodService::new(store.clone(), clock.clone());
        let ms = vec![machine("big", &["q:4b", "r:4b"]), machine("small", &[])];
        again.record_wait(Wait {
            model: "r:4b".into(),
            waited_s: 30.0,
            at: clock.now() - 5.0,
            kind: WaitKind::Queued,
        });
        assert!(
            again.view(&ms, 0, &[]).suggestions.is_empty(),
            "small was shown a suggestion 700 s ago"
        );
    }
}
