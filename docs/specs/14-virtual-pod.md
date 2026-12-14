# 14 Virtual pod: the Pod card and placement suggestions

Status: built (tickets pod-01 to pod-08). Decisions: [ADR 0001](../adr/0001-pod-suggests-owner-loads.md); research and sources: [research-virtual-pod.md](../research-virtual-pod.md) (cited as R§n). Terms are those of [GLOSSARY.md](../../GLOSSARY.md); design words (module, interface, seam, adapter, depth, leverage, locality) are used as in the codebase-design vocabulary.

## Purpose

Show the **pool** as one computer, the **virtual pod**: one address and the combined capacity of all **machines**, as a **Pod card** at the top of the owner's Pool tab. When requests wait too long or no machine can serve a model, the pod makes a **placement suggestion**; the **owner** decides ("Load it" or "Not now"). The pod never loads a model by itself (ADR 0001). No split or sharded inference (spec 09 stays optional and separate) and no "auto" model.

Terms used: Pod card, pool, owner, member, machine, own machine, model, queue, placement, virtual pod, placement suggestion, shared hardware fact.

## Founder decisions this spec implements

- Trigger: a queue wait over 10 s, or no machine can serve the requested model. Owner clicks "Load it" (a pull on that one machine, download only, no warm-up) or "Not now" (hidden 7 days).
- Per-machine `allow_pull` ("Allow the pool to download models here"): on for new joins, off for machines whose config predates it (Q30).
- Hidden memory is treated like hidden disk: the suggestion is still made and says "needs about X GB" (Q32).
- At most 1 suggestion per machine per hour. Only models already present somewhere in the pool (so the size is known). Free disk is checked before suggesting; disk is a shared hardware fact with its own switch; when hidden, the suggestion says "needs about X GB free". Every shared hardware fact has its own switch.
- Tests: E2E on this Mac plus 4 simulated machines; simulation of 20 machines and 500 requests with fixed seeds.

## Technical choices (with reasons)

| Question (R question) | Choice | Why |
|---|---|---|
| Fit rule (q2) | One rule in `fit.rs`: `weights + KV(ctx) <= 0.8 x free memory`, KV = `2 x layers x kv_heads x head_dim x ctx x 2 bytes` from `/api/show`; when the shape is unknown, KV = 0.125 MB per token (spec 13's constant). Replaces spec 13's `x 1.2`. | R§1: this is Ollama's own predictor, so "will it load" matches what Ollama will do. Spec 13's constant is Llama-3-8B shaped and wrong for other models. One function used by the scheduler and the pod gives locality. Note: `/0.8` is stricter than `x1.2` (125% vs 120%); spec 13 is amended by ticket 1. |
| Free memory (q6) | Keep today's definition (`profile.free_gb`: free + inactive + speculative on macOS, `MemAvailable` on Linux). No Metal crate. | R§2: close to Ollama's macOS formula; Apple GPU limit adds a dependency for little gain. `/api/ps` stays the ground truth for what is loaded. |
| Hardware crates (q5) | Stay with subprocesses and files (`profile.rs`); add chip (`sysctl machdep.cpu.brand_string`, `/proc/cpuinfo`) and free disk (`df -Pk <models dir>`). No `sysinfo`, no `starship-battery`. | `sysinfo` needs MSRV 1.95 against an edition-2024 baseline of 1.85, a large tree, and a build with `opt-level = "s"` and LTO whose size we watch; its macOS free-memory differs from Ollama's (R§2). Barnraise members run macOS and Linux (spec 13); Windows is not supported today. Revisit when Windows members are wanted. |
| llama-server (q7) | **Manual.** Suggestions never target a machine whose backend is not Ollama; the Pod card still counts its capacity. Router mode is out of scope. | R§1: single-model `llama-server` has no load or download endpoint; router-mode adoption is unverified. |
| Model size for unseen models (q3) | Only models present on at least one machine (`model_bytes`); no registry manifest calls. | R§1: avoids an undocumented protocol. |
| Warm-up (q1) | "Load it" = `POST /api/pull` only. The next request warms the model; keep-alive stays Ollama's. | ADR 0001: members share spare capacity, so no unrequested memory use. |
| Disk (q4) | Shared hardware fact `free_disk_gb`, own switch; agent re-checks locally before it pulls and refuses when too small. | Hiding it must not block a suggestion (founder), but the agent is the last line of defence. |
| Suggestion state (q13) | SQLite (`pod_suggestions`), not replicated. | A restart must not undo "Not now" for 7 days; the table is tiny. A standby starts without it (an owner may see a hidden suggestion once more). |
| Clock and randomness (q12) | Pure modules take `now` as `f64` seconds since the Unix epoch (`util::now_ts`; no `Ts` type, durations in the same unit); a `Clock` trait exists only in the shell. Simulation uses `rand_chacha::ChaCha8Rng` with a hand-built 32-byte seed, `rand_chacha` and `rand_core` pinned with `=` in `[dev-dependencies]`, plus a golden-value test. `tokio::time::pause` is not used. | R§6: `StdRng` is non-portable, `Instant` ignores tokio pause. The `*_at` style already exists (`guard.rs`, `db::day_start`). Queue timestamps are fabricated as `base + offset` `Instant`s in the simulation. Dev-dependencies add nothing to the release binary. |

## Modules

### 1. `fit` (pure, in-process)

```rust
pub struct KvShape { pub layers: u32, pub kv_heads: u32, pub head_dim: u32 }
pub fn fits(weights: u64, kv: Option<KvShape>, ctx_tokens: u32, free: Option<u64>) -> Fit;
pub enum Fit { Yes, No { need: u64, free: u64 }, Unknown }
```
Invariants: `Unknown` when `free` is `None` (never guess a machine out, spec 13); saturating arithmetic; `ctx_tokens` 0 is treated as 1. Used by `pool::rank_detail` (the scheduler) and by `pod::advise`. Error modes: none.

### 2. `pod` (pure): the placement-suggestion module

```rust
pub struct Input<'a> {
    pub machines: &'a [MachineFacts],   // snapshot, one per machine
    pub waits: &'a [Wait],              // last 10 min, finished and still waiting
    pub memory: &'a [Seen],             // what the owner and the clock already settled
    pub cfg: &'a Cfg,                   // thresholds, below
}
pub fn advise(input: &Input, now: f64) -> Vec<Suggestion>;     // deterministic, no I/O
pub fn shown(s: &Suggestion, now: f64) -> Seen;                // a suggestion became visible
pub fn dismissed(s: &Suggestion, now: f64, cfg: &Cfg) -> Seen; // "Not now": hidden for 7 days
pub fn card(machines: &[MachineFacts], queue_depth: usize) -> PodCard; // combined capacity

pub struct MachineFacts { name, own: bool, backend: Backend, healthy: bool, accepting: bool,
    in_flight: u32, models: Vec<ModelFact>, loaded: Vec<String>,
    free_mem: Option<u64>, total_mem: Option<u64>, free_disk: Option<u64>,
    can_pull: bool, pulling: Option<Pulling> }
pub struct ModelFact { name: String, bytes: u64, kv: Option<KvShape> }
pub struct Wait { model: String, waited_s: f64, at: f64, kind: WaitKind } // Queued | NoMachine
pub struct Suggestion { id: String, machine: String, model: String, bytes: u64, reason: Reason,
    needs_disk: Option<u64>, needs_mem: Option<u64>, waits: u32, longest_s: f64 }       // id = hash(machine, model)
pub struct Cfg { wait_trigger_ms: 10_000, window_ms: 600_000, per_machine_gap_ms: 3_600_000,
    hide_ms: 604_800_000, suggest_ctx: 4096, max_shown: 3 }
```

Rules, in order, all in `advise`:
1. **Demand.** Per model, `demand = sum(waited_ms)` over `waits` in the window where `waited_ms > wait_trigger_ms`, or `kind == NoMachine` (no machine that has the model can fit it, so today's answer is 404 or a long wait). A model with no machine listing it has no size and is skipped (founder: only models present in the pool).
2. **Candidates.** A machine is a candidate for model M when it is healthy, accepting, `backend == Ollama`, `can_pull`, not already pulling, does not list M, and `fits(M.bytes, M.kv, suggest_ctx, free_mem)` is not `No`. Free disk below `1.1 x bytes + 1 GiB` removes it; unknown disk keeps it and sets `needs_disk` (shown as "needs about X GB free"). Unknown or hidden memory keeps it with `needs_mem` likewise (a pull only downloads), shown as "needs about X GB" (founder decision Q32, final).
3. **Ranking** (least covered first, R§3 Petals): models by `demand` descending, ties by fewer machines already listing them; for a model, machines by most free memory, then fewest in flight, then name.
4. **Throttle.** A machine gets a new suggestion only if no suggestion for it was `shown` within `per_machine_gap_ms` (a visible one keeps showing until acted on or no longer needed); a (machine, model) pair in `memory` with `hidden_until > now` is dropped. At most one suggestion per machine, `max_shown` overall.
Invariants: output is a pure function of `(input, now)`; ordering is total (no hash-map iteration order leaks); a machine is never suggested a model it already lists; no suggestion for a model of unknown size.
Error modes: none (bad input yields no suggestion). Depth: one call hides trigger, fit, disk, throttle and ranking; callers and tests see only the list.

### 3. `PodService` (shell, in the pool process)

```rust
impl PodService {
    pub fn record_wait(&self, w: Wait);                       // called from queue finish and the 404 path
    pub fn view(&self) -> PodView;                            // {card, suggestions}; takes the facts snapshot
    pub async fn load(&self, id: &str) -> Result<(), LoadError>;   // "Load it"
    pub fn hide(&self, id: &str) -> Result<(), LoadError>;         // "Not now"
}
pub enum LoadError { UnknownSuggestion, MachineGone, Refused(String) /* agent said no */, Unreachable }
```
Holds a ring of `Wait` (10 min), reads `MemberState` through `facts(&Pool) -> Vec<MachineFacts>` (the only code that knows `Info`), calls `advise`, persists `Seen` through the store, and starts the pull through the puller. `load` re-runs `advise` and refuses with `UnknownSuggestion` if the suggestion is gone (the owner clicked a stale card).

**Seams and adapters** (each has two adapters, so each is a real seam):

| Seam | Production adapter | Test adapter |
|---|---|---|
| `trait Puller { async fn pull(&self, machine, model, bytes) -> Result<(), LoadError> }` (progress comes from the agent's `info`, so there is no `status`) | pool-to-agent call over the existing mutual-TLS link (`Pool::call`, `POST /barnraise/pull`) | in-memory: marks the model present after N virtual ms |
| `trait SuggestStore { fn load(&self) -> Vec<Seen>; fn save(&self, &Seen) }` | `Db` (SQLite) | `Vec` in memory |
| `trait Clock { fn now(&self) -> f64 }` | system clock | manual clock |
`advise`, `fit` and `card` have no seam: they are pure and called directly.

### 4. Agent side: `pull` and `profile`

```rust
// agent: POST /barnraise/pull {"model": "name"} -> 202 | 409 busy | 403 not allowed | 507 disk | 422 bad name
//        GET  /barnraise/pull -> {"model","state":"pulling|done|failed","completed","total","error"}
//        DELETE /barnraise/pull -> 204 (closes the connection to Ollama; partial files stay, R§1)
```
The agent opens `POST /api/pull` on its own backend, streams NDJSON, and sums `completed/total` per `digest` (R§1). Refusals: `allow_pull` false (403), another pull running (409), free disk under `1.1 x size + 1 GiB` using `bytes` from the request (507), model name not matching `[A-Za-z0-9._:/-]{1,128}` (422), backend not Ollama (422). One pull at a time per machine. Authenticated like `/barnraise/info`.
`/barnraise/info` gains: `backend`, `allow_pull`, `pull` (status above), `model_shapes` (model to `KvShape`, read from `/api/show` once per model digest, cached), and `profile.free_disk_gb`, `profile.chip`.

**Shared hardware facts, one switch each.** `AgentCfg.share` becomes `{cores, chip, memory, free_memory, gpu, power, disk}`, each defaulting to on; the existing `share_profile = false` (`--no-profile`) still turns all off. `shared_profile(cfg)` is the single place that masks a fact (to `None`); My machine lists exactly what is sent. The pool cannot tell "hidden" from "unreadable" and does not try. `allow_pull` is a separate per-machine setting, not a hardware fact (founder decision Q30, final): on by default for machines that join after this release, off for configs written earlier (a serde default function that returns false when the field is absent, while the join path writes `true`), shown on My machine as "Allow the pool to download models here".

## Data (SQLite, additive migration)

```sql
CREATE TABLE IF NOT EXISTS pod_suggestions(
  machine TEXT NOT NULL, model TEXT NOT NULL, first_shown INTEGER NOT NULL,
  last_shown INTEGER NOT NULL, hidden_until INTEGER NOT NULL DEFAULT 0, loaded_at INTEGER,
  PRIMARY KEY(machine, model));
```
Rows older than 30 days are deleted on open. No change to existing tables; `CREATE TABLE IF NOT EXISTS` in `SCHEMA` is the migration (as `queue_log`). Not part of `Replica`.

## HTTP and app

- Owner app (spec 12 internal API): `GET /api/state` gains `pod: {address, machines, total_mem_gb, free_mem_gb, models:[{name, machines, loaded}], queue_depth, suggestions:[...], loading:[{machine, model, pct}]}` (memory fields sum only machines that share them, with a "N machines hide memory" note). New actions `pod-load {id}` and `pod-hide {id}` in `POST /api/do/{action}`, with the same CSRF, Origin and JSON rules.
- Pool: `GET /pool/overview` (member view) gets the card without suggestions.
- UI: the **Pod card** is the first block of the Pool tab: address, "N machines, X GB free of Y GB", models with machine counts, queue depth. Below it the **suggestion card**: "Load qwen3.5:4b on mac-mini? Requests for it waited 38 s in the last 10 minutes. Download 2.6 GB. Needs about 4 GB free." with `Load it` and `Not now`; while pulling it shows progress and a Stop button. Suggestions never appear on member screens.
- My machine: the single "share hardware facts" checkbox becomes a list of seven switches plus "Allow the pool to download models here".
- Metrics: `barnraise_pod_suggestions_total{outcome="shown|loaded|hidden"}`.

## How tests drive it

- **Unit**: `fit` table tests (KV from shape, constant fallback, unknown); `advise` tests per rule (10 s edge, unknown size skipped, hidden disk text, 1/hour/machine, 7-day hide, ranking determinism, llama-server never targeted).
- **E2E** (`tests/pod.rs`, ports 8740-8749, serialised like the rest): 1 pool, 4 agents with fake Ollama-like backends that implement `/api/tags`, `/api/ps`, `/api/show`, `/api/pull` (streamed NDJSON, simulated disk). It makes one machine slow, sends requests that wait over a lowered `wait_trigger_ms` (configurable, default 10 s; the test uses 300 ms on the real clock), sees the suggestion in `/api/state`, calls `pod-load`, polls until the model is listed, and checks `pod-hide`, the hourly throttle and the agent refusals (403, 409, 507). Port budget: 1 pool + 4 agents + 4 backends = 9 of 10. An `#[ignore]` variant (`BARNRAISE_E2E_OLLAMA=1`) swaps one fake for this Mac's Ollama and pulls one small model.
- **Simulation** (`tests/sim.rs`, no network, no tokio runtime): 20 machines with mixed memory, speed and installed models; 500 requests; arrival gaps and model choice from `ChaCha8Rng` over integers; a virtual clock driven by an event list. It runs the real `fit`, `rank_detail`, `Queue`, `advise` with the in-memory store and puller. Policies: an obedient owner accepts every suggestion after 30 s, an ignoring one never answers, and a declining one clicks "Not now" after 30 s (needed to check the 7-day rule). Checks (all by seed): same seed gives byte-identical summary (hash), at most 1 suggestion per machine per hour, none for unknown-size models, none after "Not now" within 7 virtual days, p95 wait with the obedient owner is lower than without suggestions, and golden counts in `tests/sim/golden.json`. `Pool` glue is covered by the E2E, not the simulation.

## Rollout and compatibility

- Old agents omit the new `info` fields: all `serde(default)`, so they appear as `can_pull = false`, `backend` unknown (not a candidate) and no shapes (constant KV). Old pools ignore new agent fields. No wire version bump.
- The scheduler's fit rule changes from `x1.2` to `/0.8`; machines that were borderline stop being placed. Release note required.
- `--no-profile` keeps its meaning. A config with no per-fact switches reads as "all on".
- Feature is read-only until the owner clicks; nothing changes for pools that never queue.

## Out of scope

Sharded or split inference (spec 09 is unchanged); an "auto" model; automatic loading (ADR 0001, possible later behind an owner switch); warm-up and keep-alive control; unloading or deleting models; registry manifest sizing; llama-server router mode; Windows hardware readers; Metal limits; suggestions on member screens; predicting wait saved.

## Alternatives considered for the suggestion module

- **Stateful advisor object** (`observe(event)`, `tick()`): rejected; hidden time-dependent state makes tests and the simulation order-dependent, and the state is only a wait ring and a small table that the shell can own.
- **Strategy traits** (`Trigger`, `FitRule`, `Throttle`, `Ranker`): rejected; interface as large as the implementation and one adapter each, so hypothetical seams (shallow).
- **Pure function plus thin shell** (chosen): one entry point with high leverage, change concentrates in `pod.rs` and `fit.rs`, and the only real seams (`Puller`, `SuggestStore`, `Clock`) sit where side effects are.

## Conflicts and decisions

1. Decided (Q30, final): `allow_pull` is a per-machine setting, "Allow the pool to download models here"; on by default for new joins, off for machines whose config predates the change.
2. Spec 13's fit rule changes (`x1.2` to `/0.8`); no founder conflict, but placement of borderline models changes.
3. "No machine has the requested model" is read as: no machine that lists it can fit it. A model that nobody lists has no known size and gets no suggestion, as decided.
4. Decided (Q32, final): hidden memory is treated like hidden disk; the suggestion is still made and says "needs about X GB".
5. The glossary defines **Pod card** and **Placement suggestion**. **Placement** is the pool's per-request choice of a machine; a placement suggestion is a different act (the owner's decision to load a model); the two are kept apart.
6. One suggestion per model per round: the pod names the best candidate machine for each model in demand, never several machines for the same model. A "Not now" hides one (machine, model) pair, so the next best machine may be suggested for the same model.

## Ticket outline (ordered, each independently shippable)

1. `fit` module and spec 13 amendment: one fit function, scheduler uses it; unit tests. (no dependency, 1 d)
2. Agent facts: `backend`, `model_shapes`, `chip`, `free_disk_gb`, per-fact share switches and My machine list. (1; 1.5 d)
3. Agent `pull`: `POST/GET/DELETE /barnraise/pull`, refusals, `allow_pull`, fake-Ollama pull in test harness. (2; 2 d)
4. `pod` pure module: `advise`, `shown`, `dismissed`, `card`, with unit tests. (1; 2 d)
5. `PodService` shell: wait recording, facts snapshot, `SuggestStore` on SQLite, `Puller` over mTLS, `pod_suggestions` table. (3, 4; 1.5 d)
6. Pod card and suggestion card in the app: `/api/state` `pod`, `pod-load`, `pod-hide`, progress and Stop, metrics. (5; 2 d)
7. E2E `tests/pod.rs` on fakes, plus the ignored Mac variant. (6; 1 d)
8. Simulation harness and golden file: ChaCha8 seeds, virtual clock, 20 machines, 500 requests. (4, 5; 2 d)
9. Docs, README line on the consent step, glossary entry for Pod card, release note. (7, 8; 0.5 d)

## As built: differences from the design above

- `PodService::view`, `load` and `hide` take the facts snapshot (`facts(&Pool)` builds it) instead of reading it themselves, so the service needs no reference back to the `Pool`. `Pool::pod_view`, `pod_load`, `pod_hide`, `pod_stop` and `pod_card_json` (member screens: no suggestions, nothing marked shown) wrap them.
- `LoadError` is also what a `Puller` returns. A load that was accepted counts as pulling until the agent reports progress, the machine lists the model, or ten minutes pass.
- `MachineFacts` has no `own`; `pulling` is `Option<Pulling>` (model, completed, total). `Suggestion` carries `longest_s`; `Reason` is `Waited | NoMachine`. `PodCard` sums memory only over machines that share both total and free memory and reports `hiding_memory`.
- Timestamps in `pod_suggestions` are `REAL` seconds. `GET /barnraise/pull` answers state `idle` when no download ran or after a stop. A pull's disk check reads the local disk even when the machine hides that fact.
- The app's `pod` JSON also has `memory_note` ("N machines hide memory"), `cannot_load` (machines whose member has not allowed downloads) and a `text` sentence per suggestion.
- A request that finds no machine at all (the 404 path) records a `NoMachine` wait only when its key may use the whole pool. A key that keeps its requests on the owner's own machines (`keep_local`) records none, because a download on a member's machine would not help it.
- The hourly gap counts from the last time the owner's Pool screen showed a suggestion for that machine (each view refreshes it), so a card the owner leaves open keeps the machine inside its gap until the card is answered. That time is kept in the database, so a restart does not reset it.
- The card says "Needs about X GB of free memory" (the model file plus a typical prompt at the 80% rule) instead of a figure for the file alone.
- Requests still waiting in the queue count as waits above the trigger, so a card can appear while the person is still waiting.
- Load it also adds the model to the machine's own shared list when that list is explicit (not all models); `allow_pull` is the consent (fix-01). Without this a machine downloaded a model it never served.
- A suggestion that was shown keeps its machine in later views as long as that machine can still take the model; the ranking by free memory and load only picks the first time (fix-06).
- A hidden GPU also leaves `unified_memory` empty (it was `false`, which looked like a fact); a member that still sends a plain bool is read as before (fix-09). Not done, needs a decision: the people rows that stay after an unused invite expires, and an own invite that names a member other than the owner.
