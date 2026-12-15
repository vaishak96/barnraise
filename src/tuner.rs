//! The machine tuner's shell (spec 16, module 3): every few seconds read what Ollama has loaded,
//! ask `tune::decide` and `tune::gate` what may happen, and do it. Everything it changes is
//! undone by time alone (keep-alive never exceeds an hour), so switching it off needs no cleanup.

use crate::backend::{Backend, LoadedModel};
use crate::fit::KvShape;
use crate::tune::{
    Act, Advice, Hint, History, Installed, KeepAlive, Loaded, MemFacts, Mode, Os, OwnerState, Plan,
    Sample, TuneCfg, TuneInput, decide, gate, swapping,
};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How many actions the log keeps.
pub const LOG_MAX: usize = 50;
/// Seconds a model counts as served by barnraise after its last request.
const SERVED_SECS: f64 = 24.0 * 3600.0;
/// Pre-loaded models stay this long when the decision names no value.
const PRELOAD_DEFAULT_S: u32 = 1800;
/// An idle model is only unloaded after this long without a request.
const UNLOAD_IDLE_S: f64 = 60.0;
/// The same keep-alive value is not sent again to a model within this long.
const KEEP_ALIVE_RESEND_S: f64 = 60.0;
/// A model whose keep-alive the tuner set this recently is not unloaded (unless swapping).
const KEPT_PROTECT_S: f64 = 300.0;
const LIMIT_EVERY_S: f64 = 60.0;
const UNLOAD_EVERY_S: f64 = 30.0;
const PRELOAD_EVERY_S: f64 = 60.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PsError(pub String);

impl std::fmt::Display for PsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What the tuner needs from Ollama: read what is loaded, unload a model, load one or set its keep-alive.
/// Adapters: `OllamaPs` over HTTP and `MemPs` in memory.
#[allow(async_fn_in_trait)]
pub trait Ps: Send + Sync {
    async fn loaded_detail(&self) -> Result<Vec<LoadedModel>, PsError>;
    /// Unload now (`keep_alive` 0 on an empty prompt).
    async fn unload(&self, model: &str) -> Result<(), PsError>;
    /// An empty prompt with `keep_alive`: loads the model when it is not loaded, and sets how
    /// long it stays when it is.
    async fn preload(&self, model: &str, keep_alive_s: u32) -> Result<(), PsError>;
}

/// Ollama over HTTP, on the native endpoints (the OpenAI-compatible route ignores `keep_alive`).
pub struct OllamaPs(pub Arc<Backend>);

impl OllamaPs {
    async fn generate(&self, body: serde_json::Value, secs: u64) -> Result<(), PsError> {
        let r = self
            .0
            .request(reqwest::Method::POST, "/api/generate")
            .timeout(Duration::from_secs(secs))
            .json(&body)
            .send()
            .await
            .map_err(|e| PsError(e.to_string()))?;
        if r.status().is_success() {
            Ok(())
        } else {
            Err(PsError(format!("Ollama answered {}", r.status())))
        }
    }
}

impl Ps for OllamaPs {
    async fn loaded_detail(&self) -> Result<Vec<LoadedModel>, PsError> {
        let d = self
            .0
            .get_json("/api/ps")
            .await
            .ok_or_else(|| PsError("/api/ps did not answer".into()))?;
        Ok(d["models"]
            .as_array()
            .map(|a| a.iter().filter_map(LoadedModel::from_ps).collect())
            .unwrap_or_default())
    }
    async fn unload(&self, model: &str) -> Result<(), PsError> {
        self.generate(json!({"model": model, "prompt": "", "keep_alive": 0}), 10)
            .await
    }
    async fn preload(&self, model: &str, keep_alive_s: u32) -> Result<(), PsError> {
        self.generate(
            json!({"model": model, "prompt": "", "keep_alive": keep_alive_s}),
            120,
        )
        .await
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PsCall {
    Unload(String),
    Preload(String, u32),
}

/// An in-memory Ollama for tests: it lists what it is given and records what it is asked.
#[derive(Default)]
pub struct MemPs {
    loaded: Mutex<Vec<LoadedModel>>,
    calls: Mutex<Vec<PsCall>>,
    failing: std::sync::atomic::AtomicBool,
}

impl MemPs {
    pub fn with_loaded(loaded: Vec<LoadedModel>) -> Self {
        Self {
            loaded: Mutex::new(loaded),
            ..Self::default()
        }
    }
    /// Replace what the fake Ollama says is loaded (a simulation moves it along).
    pub fn set_loaded(&self, loaded: Vec<LoadedModel>) {
        *self.loaded.lock().unwrap_or_else(|e| e.into_inner()) = loaded;
    }
    pub fn calls(&self) -> Vec<PsCall> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    /// Make every call fail, like an Ollama that stopped answering.
    pub fn fail(&self, on: bool) {
        self.failing.store(on, std::sync::atomic::Ordering::SeqCst);
    }
    fn check(&self) -> Result<(), PsError> {
        if self.failing.load(std::sync::atomic::Ordering::SeqCst) {
            Err(PsError("ollama is down".into()))
        } else {
            Ok(())
        }
    }
    fn record(&self, c: PsCall) {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).push(c);
    }
}

impl Ps for MemPs {
    async fn loaded_detail(&self) -> Result<Vec<LoadedModel>, PsError> {
        self.check()?;
        Ok(self
            .loaded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone())
    }
    async fn unload(&self, model: &str) -> Result<(), PsError> {
        self.check()?;
        self.record(PsCall::Unload(model.into()));
        self.loaded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|m| m.name != model);
        Ok(())
    }
    async fn preload(&self, model: &str, keep_alive_s: u32) -> Result<(), PsError> {
        tokio::task::yield_now().await; // a real call takes time: let others run meanwhile
        self.check()?;
        self.record(PsCall::Preload(model.into(), keep_alive_s));
        Ok(())
    }
}

/// What the agent knows at a tick and the tuner cannot find out itself.
#[derive(Debug, Clone)]
pub struct Env {
    pub now: f64,
    pub mode: Mode,
    pub owner: OwnerState,
    pub mem: MemFacts,
    pub shapes: HashMap<String, KvShape>,
    /// Models installed here and shared with the pool.
    pub installed: Vec<Installed>,
    pub hints: Vec<Hint>,
    pub os: Os,
}

/// A call to Ollama a tick decided on.
enum Todo {
    Unload(String),
    Preload(String, u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    Limit,
    KeepAlive,
    Unload,
    Preload,
    /// Something the tuner could not do or did not do, and said so.
    Note,
}

/// What the tuner knows and shows (advice already includes cards a person may hide).
pub struct Snapshot {
    pub advise: Vec<Advice>,
    pub loaded: Vec<LoadedModel>,
    /// Newest first.
    pub log: Vec<Action>,
}

/// One line of "What the tuner did".
#[derive(Debug, Clone, PartialEq)]
pub struct Action {
    pub at: f64,
    pub kind: ActionKind,
    pub mode: Mode,
    pub model: Option<String>,
    pub text: String,
    /// Done by a person pressing "Do it".
    pub manual: bool,
}

/// A counter with its two labels (kind and mode, or advice kind and outcome).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Count {
    pub kind: String,
    pub label: String,
    pub n: u64,
}

/// What the tuner did since the agent started, for the pool's metrics. Counts only, no model names.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TunerStats {
    /// Actions by kind (limit, keep_alive, unload, preload) and the mode they ran in.
    pub actions: Vec<Count>,
    /// Advice cards by kind and outcome (shown, done, hidden).
    pub advice: Vec<Count>,
    /// Models requested again within 10 minutes of the tuner unloading them.
    pub reloads: u64,
    pub limit: usize,
    pub tight: bool,
}

/// A model asked for this soon after the tuner unloaded it was a wrong unload.
const RELOAD_WINDOW_S: f64 = 600.0;

fn kind_label(k: ActionKind) -> Option<&'static str> {
    match k {
        ActionKind::Limit => Some("limit"),
        ActionKind::KeepAlive => Some("keep_alive"),
        ActionKind::Unload => Some("unload"),
        ActionKind::Preload => Some("preload"),
        ActionKind::Note => None,
    }
}

/// "unload:a" is an `unload` card.
fn card_kind(id: &str) -> &str {
    id.split(':').next().unwrap_or(id)
}

impl Action {
    fn new(at: f64, kind: ActionKind, mode: Mode, model: Option<String>, text: String) -> Self {
        Self {
            at,
            kind,
            mode,
            model,
            text,
            manual: false,
        }
    }
}

struct State {
    actions: BTreeMap<(&'static str, &'static str), u64>,
    advice: BTreeMap<(String, &'static str), u64>,
    seen_cards: HashSet<String>,
    unloaded_at: HashMap<String, f64>,
    reloads: u64,
    history: History,
    /// The limit the tuner would run: in force in Auto, only shown in Suggest.
    limit: usize,
    tight: bool,
    last_limit_change: f64,
    last_unload: f64,
    last_preload: f64,
    in_flight: HashMap<String, u32>,
    last_used: HashMap<String, f64>,
    served: HashMap<String, f64>,
    /// Keep-alive seconds to set after a request, per model (Auto only).
    kept: HashMap<String, u32>,
    /// Models with a keep-alive call on its way, and the last value sent to each with its time.
    ka_in_flight: HashSet<String>,
    ka_sent: HashMap<String, (u32, f64)>,
    /// Memory is over the swapping line at the last tick: an idle model may go at once.
    swapping: bool,
    /// The tuner is on (not Off) as of the last tick or mode change.
    active: bool,
    plan: Plan,
    /// What Ollama listed at the last tick.
    loaded_view: Vec<LoadedModel>,
    log: VecDeque<Action>,
    /// Last note, so the same problem is logged once.
    last_note: String,
}

pub struct Tuner<P: Ps> {
    ps: P,
    cfg: TuneCfg,
    st: Mutex<State>,
}

fn secs(k: KeepAlive) -> Option<u32> {
    match k {
        KeepAlive::Secs(s) => Some(s),
        KeepAlive::Default => None,
    }
}

impl<P: Ps> Tuner<P> {
    pub fn new(ps: P) -> Self {
        Self {
            ps,
            cfg: TuneCfg::default(),
            st: Mutex::new(State {
                actions: BTreeMap::new(),
                advice: BTreeMap::new(),
                seen_cards: HashSet::new(),
                unloaded_at: HashMap::new(),
                reloads: 0,
                history: History::default(),
                limit: usize::MAX,
                tight: false,
                last_limit_change: f64::NEG_INFINITY,
                last_unload: f64::NEG_INFINITY,
                last_preload: f64::NEG_INFINITY,
                in_flight: HashMap::new(),
                last_used: HashMap::new(),
                served: HashMap::new(),
                kept: HashMap::new(),
                ka_in_flight: HashSet::new(),
                ka_sent: HashMap::new(),
                swapping: false,
                active: false,
                plan: Plan::none(1),
                loaded_view: vec![],
                log: VecDeque::new(),
                last_note: String::new(),
            }),
        }
    }

    pub fn ps(&self) -> &P {
        &self.ps
    }

    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The plan of the last tick.
    pub fn plan(&self) -> Plan {
        self.st().plan.clone()
    }

    /// Newest first.
    pub fn log(&self) -> Vec<Action> {
        self.st().log.iter().rev().cloned().collect()
    }

    /// Requests running now for `model`.
    pub fn in_flight_of(&self, model: &str) -> u32 {
        self.st().in_flight.get(model).copied().unwrap_or(0)
    }

    /// The counters for the pool's metrics.
    pub fn stats(&self, ceiling: usize) -> TunerStats {
        let st = self.st();
        let count = |k: &str, l: &str, n: &u64| Count {
            kind: k.into(),
            label: l.into(),
            n: *n,
        };
        TunerStats {
            actions: st
                .actions
                .iter()
                .map(|((k, m), n)| count(k, m, n))
                .collect(),
            advice: st.advice.iter().map(|((k, o), n)| count(k, o, n)).collect(),
            reloads: st.reloads,
            limit: st.limit.min(ceiling).max(1),
            tight: st.tight,
        }
    }

    /// A person pressed "Not now" on a card.
    pub fn count_hidden(&self, id: &str) {
        *self
            .st()
            .advice
            .entry((card_kind(id).into(), "hidden"))
            .or_default() += 1;
    }

    /// Everything My machine shows, taken at once.
    pub fn snapshot(&self) -> Snapshot {
        let st = self.st();
        Snapshot {
            advise: st.plan.advise.clone(),
            loaded: st.loaded_view.clone(),
            log: st.log.iter().rev().cloned().collect(),
        }
    }

    /// Under the lock, immediately before a call to Ollama: is it still allowed? Nothing is
    /// unloaded with a request in flight or used a moment ago, or when memory is no longer
    /// tight; nothing is pre-loaded when it is; and the owner's switches and list still hold.
    fn recheck(&self, act: &Act, o: &OwnerState, now: f64) -> Result<(), String> {
        if o.paused || o.idle_blocked || o.off_schedule {
            return Err("This machine is not taking part right now (paused, idle-only or outside its schedule), so nothing is changed.".into());
        }
        let model = match act {
            Act::Unload(m) | Act::Preload(m) | Act::KeepAlive(m, _) => m,
        };
        if !o.models.iter().any(|x| x == "*" || x == model) {
            return Err("That model is not in your shared list.".into());
        }
        let st = self.st();
        if !st.active {
            return Err("The machine tuner is off, so nothing is changed.".into());
        }
        match act {
            Act::Unload(m) => {
                if st.in_flight.get(m).copied().unwrap_or(0) > 0 {
                    return Err(format!("{m} is in use right now, so it stays loaded."));
                }
                if !st.swapping && st.last_used.get(m).is_some_and(|t| now - t < UNLOAD_IDLE_S) {
                    return Err(format!("{m} was used a moment ago, so it stays loaded."));
                }
                if !st.tight {
                    return Err("Memory is no longer short, so nothing is unloaded.".into());
                }
            }
            Act::Preload(_) if st.tight => {
                return Err("Memory is short, so nothing is loaded.".into());
            }
            Act::KeepAlive(m, _) if !st.loaded_view.iter().any(|l| &l.name == m) => {
                return Err(format!(
                    "{m} is not loaded, so there is nothing to keep; the tuner never loads a model for a keep-alive."
                ));
            }
            _ => {}
        }
        Ok(())
    }

    /// Carry out the action of a card the person approved ("Do it"). Only what `gate` would allow
    /// in Auto: not while the owner has paused the machine, and only models in the owner's list.
    pub async fn do_advice(&self, id: &str, env: &Env) -> Result<(), String> {
        let act = {
            let st = self.st();
            st.plan
                .advise
                .iter()
                .find(|a| a.id == id)
                .and_then(|a| a.action.clone())
        }
        .ok_or("That advice is out of date.")?;
        if env.mode == Mode::Off {
            return Err("The machine tuner is off, so nothing is changed.".into());
        }
        let model = match &act {
            Act::Unload(m) | Act::Preload(m) | Act::KeepAlive(m, _) => m.clone(),
        };
        self.recheck(&act, &env.owner, env.now)?;
        let (kind, text, run) = match &act {
            Act::Unload(m) => (
                ActionKind::Unload,
                format!("Unloaded {m}: you asked for it."),
                self.ps.unload(m).await,
            ),
            Act::Preload(m) => (
                ActionKind::Preload,
                format!("Loaded {m}: you asked for it."),
                self.ps.preload(m, PRELOAD_DEFAULT_S).await,
            ),
            Act::KeepAlive(m, k) => {
                let s = secs(*k).unwrap_or(PRELOAD_DEFAULT_S);
                (
                    ActionKind::KeepAlive,
                    format!(
                        "Set {m} to stay loaded {} min: you asked for it.",
                        s.div_ceil(60)
                    ),
                    self.ps.preload(m, s).await,
                )
            }
        };
        run.map_err(|e| format!("Ollama did not do it: {e}"))?;
        let mut st = self.st();
        Self::push(
            &mut st,
            Action {
                manual: true,
                ..Action::new(env.now, kind, env.mode, Some(model), text)
            },
        );
        st.plan.advise.retain(|a| a.id != id);
        *st.advice.entry((card_kind(id).into(), "done")).or_default() += 1;
        Ok(())
    }

    /// A request for `model` starts.
    pub fn begin(&self, model: &str, now: f64) {
        let mut st = self.st();
        if let Some(at) = st.unloaded_at.remove(model)
            && now - at <= RELOAD_WINDOW_S
        {
            st.reloads += 1;
        }
        *st.in_flight.entry(model.into()).or_default() += 1;
        st.served.insert(model.into(), now);
        st.last_used.insert(model.into(), now);
    }

    /// A request for `model` ended (served or not).
    pub fn end(&self, model: &str, now: f64) {
        let mut st = self.st();
        if let Some(n) = st.in_flight.get_mut(model) {
            *n = n.saturating_sub(1);
        }
        st.last_used.insert(model.into(), now);
    }

    /// A request finished and answered: what the tuner learns from.
    pub fn record(&self, s: Sample) {
        let now = s.at;
        self.st().history.push(s, now);
    }

    /// Seconds to hold `model` after a request, when the tuner has a value for it.
    pub fn keep_alive_for(&self, model: &str) -> Option<u32> {
        self.st().kept.get(model).copied()
    }

    /// After a request for `model`: set its keep-alive with one native call, when the tuner has a
    /// value, the owner's switches and list allow it and it was not just sent. At most one call per
    /// model is on its way at a time, and the same value is not sent again within a minute. While
    /// memory is tight the value is capped at the tight one. A failure is logged (the error, never
    /// a prompt) and the next request tries again.
    pub async fn set_keep_alive(&self, model: &str, mode: Mode, owner: &OwnerState, now: f64) {
        if mode != Mode::Auto
            || owner.paused
            || owner.idle_blocked
            || owner.off_schedule
            || !owner.models.iter().any(|x| x == "*" || x == model)
        {
            return;
        }
        let secs = {
            let mut st = self.st();
            let Some(mut s) = st.kept.get(model).copied().filter(|_| st.active) else {
                return;
            };
            if st.tight {
                s = s.min(self.cfg.keep_alive_tight_s as u32);
            }
            if st.ka_in_flight.contains(model)
                || st
                    .ka_sent
                    .get(model)
                    .is_some_and(|(v, at)| *v == s && now - at < KEEP_ALIVE_RESEND_S)
            {
                return;
            }
            st.ka_in_flight.insert(model.into());
            s
        };
        let r = self.ps.preload(model, secs).await;
        let mut st = self.st();
        st.ka_in_flight.remove(model);
        match r {
            Ok(()) => {
                st.ka_sent.insert(model.into(), (secs, now));
            }
            Err(e) => Self::push(
                &mut st,
                Action::new(
                    now,
                    ActionKind::Note,
                    mode,
                    Some(model.into()),
                    format!("Could not set how long {model} stays loaded: {e}."),
                ),
            ),
        }
    }

    /// The parallel limit the tuner would run (never above the ceiling it was given).
    pub fn limit(&self, ceiling: usize) -> usize {
        self.st().limit.min(ceiling).max(1)
    }

    fn note(st: &mut State, at: f64, mode: Mode, text: &str) {
        if st.last_note != text {
            st.last_note = text.into();
            Self::push(
                st,
                Action::new(at, ActionKind::Note, mode, None, text.into()),
            );
        }
    }

    fn push(st: &mut State, a: Action) {
        if let Some(k) = kind_label(a.kind) {
            *st.actions.entry((k, a.mode.name())).or_default() += 1;
            if a.kind == ActionKind::Unload
                && let Some(m) = &a.model
            {
                st.unloaded_at.insert(m.clone(), a.at);
            }
        }
        if st.log.len() >= LOG_MAX {
            st.log.pop_front();
        }
        st.log.push_back(a);
    }

    /// Mode Off: forget the plan, the advice, what Ollama listed and every keep-alive value, and
    /// run at the ceiling again.
    pub fn reset_off(&self, ceiling: usize) {
        let ceiling = ceiling.max(1);
        let mut st = self.st();
        (st.limit, st.tight, st.plan) = (ceiling, false, Plan::none(ceiling));
        st.kept.clear();
        st.loaded_view.clear();
        st.active = false;
    }

    /// One pass: read, decide, gate, apply.
    pub async fn tick(&self, env: &Env) {
        let ceiling = env.owner.ceiling.max(1);
        if env.mode == Mode::Off {
            self.reset_off(ceiling);
            return;
        }
        let detail = match self.ps.loaded_detail().await {
            Ok(d) => d,
            Err(e) => {
                let mut st = self.st();
                st.plan = Plan::none(ceiling);
                st.kept.clear();
                Self::note(
                    &mut st,
                    env.now,
                    env.mode,
                    &format!(
                        "Could not read the loaded models from Ollama ({e}); the tuner does nothing."
                    ),
                );
                return;
            }
        };
        {
            let mut st = self.st();
            st.loaded_view.clone_from(&detail);
            st.active = true;
        }
        let (plan, todo) = self.plan_tick(env, detail);
        let mut done = vec![];
        for act in todo {
            // the state may have moved since the plan was made: ask again just before the call
            let again = match &act {
                Todo::Unload(m) => Act::Unload(m.clone()),
                Todo::Preload(m, _) => Act::Preload(m.clone()),
            };
            if self.recheck(&again, &env.owner, env.now).is_err() {
                continue;
            }
            let r = match &act {
                Todo::Unload(m) => self.ps.unload(m).await,
                Todo::Preload(m, s) => self.ps.preload(m, *s).await,
            };
            done.push((act, r));
        }
        let mut st = self.st();
        for (act, r) in done {
            let (kind, model, text) = match (&act, &r) {
                (Todo::Unload(m), Ok(())) => (
                    ActionKind::Unload,
                    m,
                    format!(
                        "Unloaded {m}: memory was short, unused for {} min.",
                        unused_min(&st, m, env.now)
                    ),
                ),
                (Todo::Preload(m, s), Ok(())) => (
                    ActionKind::Preload,
                    m,
                    format!(
                        "Loaded {m} and set it to stay {} min: the pool wants it ready here.",
                        s.div_ceil(60)
                    ),
                ),
                (Todo::Unload(m) | Todo::Preload(m, _), Err(e)) => {
                    (ActionKind::Note, m, format!("Could not change {m}: {e}."))
                }
            };
            Self::push(
                &mut st,
                Action::new(env.now, kind, env.mode, Some(model.clone()), text),
            );
        }
        Self::count_shown(&mut st, &plan);
        st.plan = plan;
    }

    /// Each card counts once as shown, however many ticks keep it up.
    fn count_shown(st: &mut State, plan: &Plan) {
        st.seen_cards
            .retain(|id| plan.advise.iter().any(|a| &a.id == id));
        for a in &plan.advise {
            if st.seen_cards.insert(a.id.clone()) {
                *st.advice
                    .entry((card_kind(&a.id).into(), "shown"))
                    .or_default() += 1;
            }
        }
    }

    /// The synchronous half of a tick: decide, gate, update the state, list what to send.
    fn plan_tick(&self, env: &Env, detail: Vec<LoadedModel>) -> (Plan, Vec<Todo>) {
        let ceiling = env.owner.ceiling.max(1);
        let mut st = self.st();
        let now = env.now;
        let loaded: Vec<Loaded> = detail
            .into_iter()
            .map(|m| Loaded {
                in_flight: st.in_flight.get(&m.name).copied().unwrap_or(0),
                last_used: st.last_used.get(&m.name).copied(),
                served_by_barnraise: st
                    .served
                    .get(&m.name)
                    .is_some_and(|t| now - t <= SERVED_SECS),
                name: m.name,
                size: m.size,
                size_vram: m.size_vram,
                context_length: m.context_length,
                expires_at: m.expires_at,
            })
            .collect();
        if st.limit == usize::MAX {
            st.limit = ceiling;
        }
        let cfg = TuneCfg {
            os: env.os,
            ..self.cfg.clone()
        };
        let d = decide(
            &TuneInput {
                mem: env.mem,
                loaded: &loaded,
                installed: &env.installed,
                shapes: &env.shapes,
                history: &st.history,
                ceiling,
                current_limit: st.limit.min(ceiling),
                was_tight: st.tight,
                hints: &env.hints,
                cfg: &cfg,
            },
            now,
        );
        st.tight = d.tight;
        st.swapping = swapping(&env.mem, &cfg);
        let plan = gate(d.clone(), env.mode, &env.owner);
        // the limit moves one step a minute, but down to 1 at once when memory is short. In Auto
        // the limit in force is the gated one (the ceiling while the owner's switches stop the
        // tuner); in Suggest it is only what the tuner would run.
        let mut todo = vec![];
        let blocked = env.owner.paused || env.owner.idle_blocked || env.owner.off_schedule;
        let want = if env.mode == Mode::Auto {
            plan.apply.limit
        } else {
            d.limit
        };
        if want != st.limit && (blocked || d.tight || now - st.last_limit_change >= LIMIT_EVERY_S) {
            let (from, to) = (st.limit, want);
            st.limit = to;
            if !blocked {
                st.last_limit_change = now;
            }
            if env.mode == Mode::Auto && !blocked {
                let why = if d.tight {
                    "memory is short"
                } else if to < from {
                    "memory or Ollama's speed fit fewer"
                } else {
                    "memory and Ollama's speed allow it"
                };
                Self::push(
                    &mut st,
                    Action::new(
                        now,
                        ActionKind::Limit,
                        env.mode,
                        None,
                        format!("Parallel limit {from} to {to}: {why}."),
                    ),
                );
            }
        }
        // keep-alive values ride on the follow-up of each request (Auto only)
        let kept: HashMap<String, u32> = plan
            .apply
            .keep_alive
            .iter()
            .filter_map(|(m, k)| Some((m.clone(), secs(*k)?)))
            .collect();
        for (m, s) in &kept {
            if st.kept.get(m) != Some(s) {
                Self::push(
                    &mut st,
                    Action::new(
                        now,
                        ActionKind::KeepAlive,
                        env.mode,
                        Some(m.clone()),
                        format!("Keep {m} loaded {} min after a request.", s.div_ceil(60)),
                    ),
                );
            }
        }
        st.kept = kept;
        // a model the tuner set a keep-alive on a moment ago is not unloaded next (the two would
        // contradict each other); swapping is the one exception and wins at once
        let just_kept = |st: &State, m: &str| {
            !st.swapping
                && st
                    .ka_sent
                    .get(m)
                    .is_some_and(|(_, at)| now - at < KEPT_PROTECT_S)
        };
        if let Some(m) = plan.apply.unload.first()
            && !just_kept(&st, m)
            && now - st.last_unload >= UNLOAD_EVERY_S
        {
            st.last_unload = now;
            todo.push(Todo::Unload(m.clone()));
        }
        if let Some(m) = plan.apply.preload.first()
            && now - st.last_preload >= PRELOAD_EVERY_S
        {
            st.last_preload = now;
            let s = st.kept.get(m).copied().unwrap_or(PRELOAD_DEFAULT_S);
            todo.push(Todo::Preload(m.clone(), s));
        }
        (plan, todo)
    }
}

fn unused_min(st: &State, model: &str, now: f64) -> u64 {
    st.last_used
        .get(model)
        .map_or(0, |t| ((now - t) / 60.0).max(0.0) as u64)
}
