# 16 Machine tuner: fit each machine and the pool to the memory and speed they have

Status: built (tickets tuner-01 to tuner-13). Decisions: [ADR 0003](../adr/0003-tuner-never-sends-model-options.md), [ADR 0001](../adr/0001-pod-suggests-owner-loads.md) (the tuner follows its spirit: the member decides what happens on their machine). Research and sources: [research-machine-tuner.md](../research-machine-tuner.md) (cited as R§n). Terms are those of [GLOSSARY.md](../../GLOSSARY.md), section Machine tuner. Design words (module, interface, seam, adapter, depth) are used as in the codebase-design vocabulary.

## Purpose

Today a machine's parallel limit is a fixed number the owner types (default 1, R§6 gap 1), barnraise cannot see what Ollama has loaded beyond names (gap 3), never sets `keep_alive` (gap 4), and the scheduler picks a machine only by estimated finish time. The **machine tuner** closes these gaps at two levels: per **machine** (parallel limit, **keep-alive**, unloading **idle models**) and across the **pool** (route to **spare capacity**, keep popular models loaded on enough machines, free memory held by rarely used ones). Everything is bounded by what the person running each machine allows.

Terms used: machine tuner, tuner mode, parallel limit, owner ceiling, advice, idle model, keep-alive, spare capacity, machine, member, owner, pool, model, request, placement.

## Founder decisions this spec implements (2026-12-14, final)

1. Scope: both levels, as in Purpose.
2. Control: per machine, **tuner mode** Off / Suggest / Auto, default Suggest. Pool-level balancing runs automatically but never overrides the owner switches (pause, idle-only, schedule, model list; max concurrent is the **owner ceiling**).
3. Auto may change only: the **parallel limit** (within the ceiling), per-request `keep_alive`, unloading idle models (`keep_alive` 0) when memory is tight, and pre-loading an installed model (empty prompt with `keep_alive`, founder answer 1 below) to keep popular models loaded on enough machines. Never `num_ctx`, `num_batch` or `num_gpu` on a request (ADR 0003). Ollama server settings (`OLLAMA_NUM_PARALLEL`, context length, flash attention, KV cache type) are **advice** only.
4. Inputs: only what each machine already reports about itself (free memory, GPU, `/api/ps` fields incl. `size_vram`, `expires_at`, `context_length`, waits, speed). No new data leaves the machine.
5. Ollama only in v1; a machine whose backend is not Ollama behaves as mode Off, with one line of explanation.
6. Name: Machine tuner.
7. Proof: a simulation scenario with before/after numbers, then one real-hardware run.

## Modules

### 1. `tune` (pure): the per-machine decision

```rust
pub fn decide(input: &TuneInput, now: f64) -> Decision;     // deterministic, no I/O, no clock reads
pub fn gate(d: Decision, mode: Mode, owner: &OwnerState) -> Plan;   // what may happen in this mode

pub struct TuneInput<'a> {
    pub mem: MemFacts,                  // total, free (Option each; None when hidden or unreadable), unified: bool, discrete_gpu: bool
    pub loaded: &'a [LoadedModel],      // name, size, size_vram, context_length, expires_at, in_flight, last_used, served_by_barnraise
    pub shapes: &'a HashMap<String, KvShape>,  // from /api/show (existing)
    pub history: &'a History,           // recent finished requests: model, at, ctx tokens, ttfb, tps, in_flight at start
    pub ceiling: usize,                 // owner's max concurrent
    pub current_limit: usize,           // the limit in force now
    pub hints: &'a [Hint],              // from the pool, module 2; may be empty
    pub cfg: &'a TuneCfg,
}
pub struct Decision { pub limit: usize, pub keep_alive: Vec<(String, KeepAlive)>, pub unload: Vec<String>, pub preload: Vec<String>, pub advice: Vec<Advice> }
pub enum KeepAlive { Default, Secs(u32) }      // Secs never above 3600
pub struct Plan { pub apply: Decision, pub advise: Vec<Advice> }     // Off: both empty. Suggest: apply empty, actions become advice. Auto: apply as decided.
pub struct OwnerState { pub paused: bool, pub idle_blocked: bool, pub off_schedule: bool, pub models: Vec<String> }
```
Invariants: `limit` is between 1 and `ceiling`, and changes by at most 1 per call, except straight to 1 when memory is tight (the safer move); `unload` and `keep_alive` name only models in `owner.models` that barnraise has served in the last 24 h (`served_by_barnraise`) or that the tuner itself pre-loaded; never unloads a model with `in_flight > 0` or one used less than 60 s ago (the 60 s are waived while the machine swaps, over 97% of memory in use); never more than one model in `unload`; `preload` names only models in `owner.models` that this machine lists as installed, never more than one, never when tight, and only when `free - need >= reserve` after the load (`need` from `fit`); no output ever carries a model option other than `keep_alive` (ADR 0003, checked by a test on the type: `Decision` has no field for it). When the owner is paused, idle-blocked or off schedule, `gate` returns no actions (advice only). Error modes: none; missing input (hidden memory, empty history) gives `limit = current_limit`, no actions, and an `Advice` saying what is hidden.

Depth: one function hides memory arithmetic, the concurrency-gain check, keep-alive statistics and the unload choice; the shell and the tests see a decision. Rules are in "Decisions" below. `gate` is separate from `decide` so a test of the rules does not depend on modes, and a test of the modes does not depend on the rules.

### 2. `balance` (pure): the pool-level plan

```rust
pub fn spare(m: &MachineView, model: &str, cfg: &BalanceCfg) -> f64;     // 0.0 to 1.0, used by placement
pub fn plan(pool: &[MachineView], demand: &[ModelDemand], cfg: &BalanceCfg, now: f64) -> Vec<Hint>;
pub struct Hint { pub machine: String, pub model: String, pub kind: HintKind, pub until: f64 }
pub enum HintKind { KeepHot, Release }
pub struct MachineView { name, mode: Mode, limit: usize, in_flight: u32, free_mem, total_mem, loaded: Vec<LoadedModel> /* when mode != Off */, models: Vec<ModelFact> }
pub struct ModelDemand { model, per_min_10: f64, mean_service_s: f64 }
```
`spare` is used by `pool::rank_detail`; `plan` is called by the pool every poll. Invariants: a hint targets only a machine that already lists the model (never a download, ADR 0001); hints expire after 60 s unless repeated; `plan` never produces a hint for a machine in mode Off; output order is total.

### 3. Shells and adapters

| Piece | What it does | Seam (adapters) |
|---|---|---|
| `Tuner` (agent) | Every 5 s: read `/api/ps`, build `TuneInput`, `decide`, `gate`, apply the plan, publish state in `/barnraise/info` | `trait Ps { loaded_detail(); unload(model); }`: Ollama over HTTP, in-memory fake |
| request path in `agent.rs` | After a request for a model the tuner has a keep-alive for, sets it with one native call (empty prompt, `keep_alive`; Ollama's OpenAI route ignores it, see Verified facts); admission uses the effective limit instead of `max_concurrent` | none (reads the tuner's current `Plan`) |
| `TunerService` (pool) | Collects `MachineView`s, calls `balance::plan`, sends hints with `POST /barnraise/tune`, builds the owner pool view | `trait HintSink { send(machine, hints) }`: mutual-TLS call (as `Puller`), in-memory |
| `Clock` | existing | existing |

`decide`, `gate`, `spare` and `plan` have no seam: they are pure and called directly.

## Inputs (all already reported or already measured)

| Input | Source today | Change |
|---|---|---|
| free and total memory, GPU, unified | `profile.rs` (each behind its own share switch) | none |
| loaded models: name, `size`, `size_vram`, `context_length`, `expires_at` | `/api/ps`, names only (R§6 gap 3) | `backend.rs` reads the other fields; `info.loaded_detail` carries them to the pool, only when mode is not Off |
| model KV shape | `/api/show`, cached (existing) | none |
| waits, tokens per second, time to first token, in-flight | pool and agent measure these (`pool.rs:1216-1238`) | the agent keeps a ring of its own finished requests (last 60 min, 200 entries) |

A hidden memory fact (owner switch) means the memory rules do not run (and nothing is pre-loaded); the tuner does nothing, not even keep-alive, and says "memory is hidden". The same holds when the memory facts cannot be read. No other data is collected or sent.

## Decisions and their rules

All numbers are defaults in `TuneCfg` and `BalanceCfg`; the simulation (tuner-11) may change them, with the golden file showing the change.

### Reserve and "tight"
`reserve = max(2 GiB, 15% of total memory)` on unified memory and CPU-only machines; `max(1 GiB, 10% of VRAM)` with a discrete GPU. Memory is **tight** when `free < reserve`, or when a loaded model has `size_vram < 0.95 x size` while some other idle model exists. It stops being tight when `free >= 1.25 x reserve` (hysteresis, so decisions do not flap).

### Parallel limit
- `slot_kv = KV_per_token(shape or fit's constant) x slot_ctx`, `slot_ctx` = p95 of (prompt + output tokens) over the history, default 4096 with fewer than 10 samples, never above the loaded `context_length`.
- `mem_slots = 1 + floor(max(0, free - reserve) / slot_kv)`.
- Concurrency evidence: `P_eff` is the largest `n` for which at least 5 requests started with `n` in flight had median time to first token `<= 1.5 x` the median at 1 in flight `+ 0.5 s`. Above `P_eff` requests are queueing inside Ollama, not running (Ollama's parallel setting is smaller than barnraise's limit, R§6 gap 1), and they would be better off waiting in barnraise's queue where they can go to another machine.
- `limit = clamp(min(mem_slots, P_eff_or_ceiling), 1, ceiling)`, where `P_eff_or_ceiling` is `ceiling` until there is evidence. Moves one step per 60 s; goes down at once to 1 when tight (an explicit exception to the one-step rule).
- **Advice**: if `mem_slots > P_eff` and requests waited more than 5 s for a slot in the last 10 min: "Memory allows N requests at once but Ollama runs only P. Set `OLLAMA_NUM_PARALLEL=N` and restart Ollama." The command is shown for this machine's OS. N is at most `mem_slots`, at most 4. Similar advice (once, text only): flash attention on and `OLLAMA_KV_CACHE_TYPE=q8_0` when tight with a context above 4096 (R§3: half the KV memory); a lower `OLLAMA_CONTEXT_LENGTH` when `context_length` is above `1.5 x slot_ctx` and tight.

### Keep-alive
Per model on this machine, from the gaps `g` between its requests in the last 60 min:
- Fewer than 3 requests: `Default` (Ollama's 5 minutes).
- Otherwise `keep_alive = clamp(2 x p90(g), 300 s, 3600 s)`.
- Tight, or more than 90% of memory in use: `min(that, 120 s)` (keep-alive is never lengthened on a busy machine). A pool `KeepHot` hint, when not tight: `max(that, 1800 s)`. A `Release` hint: `min(that, 120 s)`.
- Never infinite (no -1): everything the tuner holds expires on its own, so switching the tuner off needs no cleanup.
The value is set by one native call after each request for that model (module 3), and only when it differs from the default.

### Unloading idle models
Only when tight. Candidates: idle models (no request in flight, unused for 60 s or more; the 60 s do not apply while the machine swaps) that barnraise served in the last 24 h and that are in the owner's model list. Only a model whose memory brings free memory back to the reserve counts (a smaller one would only be reloaded for nothing: found in the simulation). Choose the one least recently used; ties the largest. Unload at most one, then wait 30 s for memory to recover and decide again. A model the pool has marked sole loaded copy with at least 3 requests in 10 min is skipped (see Pool level). With tight memory and no candidate, advice: "Memory is short and nothing barnraise started can be unloaded; other programs use it."
Unload sends `keep_alive: 0` to Ollama's native generate endpoint with an empty prompt (R§2). Models the member loaded outside barnraise are never touched.

### Pre-loading (founder answer 1)
Only in Auto, only for a model that is in the owner's model list, installed on this machine and shared by it (`owner.models`), only when a pool `KeepHot` hint names it, the model is not loaded, the machine is not tight and `free - need >= reserve` (so after loading it is still not tight), and nothing is paused, idle-blocked or off schedule. At most one pre-load per 60 s per machine. Pre-load sends the native generate endpoint with an empty prompt and `keep_alive = max(keep-alive value, 1800 s)` (never above 3600 s), so it expires on its own like everything else. In Suggest the same hint is advice with "Do it". The pool never downloads a model (ADR 0001); pre-loading touches only models already installed.

### Pool level
- **Route to spare capacity.** (Confirmed by the founder for every mode: it uses only reported facts. The tuner unloads and pre-loads only models barnraise itself manages or serves.) `spare(m, model) = slot_spare x (0.5 + 0.5 x mem_spare)`, `slot_spare = (limit - in_flight) / limit`, `mem_spare = 1` when the model is loaded, else `clamp((free - need - reserve) / total, 0, 1)` (need from `fit`). In `rank_detail` the estimated time becomes `t x (1 + SPARE_WEIGHT x (1 - spare))`, `SPARE_WEIGHT = 0.3` (not varied in the simulation; placement golden files are unchanged). It applies to every machine in every mode (it uses only reported facts) and stays inside the existing eligibility, best-fit and stickiness rules, so owner switches still decide who is eligible.
- **Keep popular models loaded.** `copies_wanted = clamp(ceil(per_min_10 x mean_service_s / 60 / (0.7 x mean_limit)), 1, 3)`. If fewer machines hold the model loaded, holders get `KeepHot`. If still fewer, the pool also sends `KeepHot` to the machines in Auto that list the model as installed but have it not loaded, best `spare` first, one per poll; the agent turns it into a pre-load only when `decide` allows it (see Pre-loading). Spill to a second machine otherwise happens through normal placement.
- **Free memory held by rarely used models.** A model with no request in 30 min that is loaded on a machine in Auto gets `Release`. When a wait or `NoMachine` is waiting for a model that is installed on a machine but does not fit there now, and unloading that machine's idle cold models would make it fit, the pool sends `Release` for those models (never a model with in-flight work).
- Hints go to a machine in Auto: applied as above. In Suggest: shown as advice ("The pool would like to keep qwen3.5:4b loaded here", with "Do it" when that means a pre-load). In Off: not sent.

## Tuner mode and owner switches

| | Off | Suggest (default) | Auto |
|---|---|---|---|
| Reads `/api/ps` detail, sends it to the pool | no | yes | yes |
| Parallel limit | the owner ceiling | the owner ceiling | tuned, never above the ceiling |
| `keep_alive`, unload, pre-load | untouched | advice cards, each with "Do it" (one time) and "Not now" (hidden 24 h) | applied, listed in "What the tuner did" |
| Server settings | nothing | advice with the exact command | same as Suggest |
| Pool hints | not sent | shown as advice | applied |
Switching to Off restores the ceiling at once and sends no more `keep_alive`; running models expire on their own within the hour. Mode and the owner switches are enforced by the agent, as in spec 04: the pool cannot raise a limit, load or unload anything on its own; it only sends hints the agent may ignore. `POST /barnraise/tune` is reachable only with the pool's (or its standby's) pinned client certificate and the agent's bearer token; the token is held by that agent and the pool, and the certificate only by the pool, so in practice the pool is the only sender. In Auto the agent applies a hint from whoever passes both, so these two secrets are what the rule rests on. Existing configs read as Suggest. A non-Ollama backend reads as Off.

## UI

- **My machine**: a "Machine tuner" block with a three-way switch (Off, Suggest, Auto) and one sentence per state; below it the current limit ("Running up to 2 requests at once; your ceiling is 4"), loaded models with memory and "unloads in 4 min", **advice cards** and "What the tuner did" (last 50 actions, newest first, each with time, action and reason, e.g. "Unloaded llama3.1:70b: memory was short, unused for 12 min").
- **Advice card**: one line of what and why, the number it is based on, and for server settings a copyable command plus "I did this" / "Not now". Cards are the same component as placement suggestions' cards.
- **Owner Pool tab** (below the Pod card): one row per machine: tuner mode, limit of ceiling, spare capacity bar and loaded models. The owner sees modes only: never a member's advice, tuner log or last action (founder answer 3), and cannot change a member's mode (the setting belongs to the machine's person). Members' pool overview shows nothing new.

## Safety rules

1. The agent is the only place that applies anything; every action passes `gate` against the owner's state.
2. Nothing the tuner holds can last longer than 60 min; Off needs no cleanup.
3. Rate limits: limit changes 1 per 60 s, unloads 1 per 30 s, pre-loads 1 per 60 s, hints 1 per model per machine per 60 s (the pool throttles them), the keep-alive call after a request at most one in flight per model and the same value not resent within 60 s.
4. No action while the machine is paused, idle-blocked or off schedule; no action on models outside the list or not served by barnraise.
5. No model option except `keep_alive` is ever sent (ADR 0003).
6. If `/api/ps` fails or memory is unknown, the tuner does nothing (never acts on a guess) and says so.
7. Every action is logged on the machine and counted in metrics.

## Metrics

`barnraise_tuner_actions_total{kind="limit|keep_alive|unload|preload",mode}`, `barnraise_tuner_advice_total{kind,outcome="shown|done|hidden"}`, `barnraise_tuner_limit` and `barnraise_tuner_tight` per machine (gauges), `barnraise_tuner_reloads_total` (a model that was unloaded and then needed again within 10 min: the cost of a wrong unload), `barnraise_pool_hints_total{kind}`.

## How tests drive it

- **Unit**: `decide` table tests per rule (edge of tight and hysteresis, mem_slots, P_eff, keep-alive from gaps, one unload, hidden memory), `gate` tests per mode and owner state, `spare` and `plan` tests (copies_wanted, no hint to Off, never a download); a type-level test that `Decision` has no model-option field; pre-load tests (not when tight, not outside the list, one at a time).
- **Shell**: `Tuner` with the in-memory `Ps` and manual clock.
- **E2E** (`tests/tuner.rs`, ports 8750-8759): fake Ollama backend with `/api/ps` detail and call recording; checks mode switching, `keep_alive` on the wire, one unload under pressure, ceiling kept, hints honoured only in Auto, and that no request body ever has `options`.
- **Simulation** (tuner-11): 20 machines, 500 requests plus a second scenario with a memory squeeze, seeds `[0;32]`..`[2;32]`; policies `NoTuner` (today) and `Tuner`; before/after numbers: p50 and p95 wait, requests per minute, mean and peak memory used, model reloads; golden file.
- **Real hardware**: one run on this Mac against Ollama 0.34.0 (tuner-12), `#[ignore]`d, same checks as E2E plus the before/after numbers on a short script of requests.

## Rollout and compatibility

Old agents omit tuner fields (`serde(default)`): treated as Off for pool purposes, so hints are never sent to them. Old pools ignore new agent fields. No wire version bump. New default mode is Suggest, which changes no behaviour except showing cards and reading `/api/ps` detail; Auto is opt-in per machine. Spare-capacity routing changes placement for everyone (small weight); release note required.

## Out of scope

llama.cpp (later; R§5 lists its equivalents); sending `num_ctx`, `num_batch`, `num_gpu` or any option per request (ADR 0003); setting `OLLAMA_*` variables or restarting Ollama; downloading or deleting models, and loading a model that is not installed, not in the owner's list or not shared; changing the owner's pause, idle-only, schedule or model list; members changing each other's mode; learning from past runs across restarts; predicting load; GPU spread over several cards; Windows readers.

## Founder answers to the open questions (2026-12-14)

1. Auto may pre-load an installed model (empty-prompt request) to keep popular models loaded on enough machines, within the same safety rules: never when memory is tight, never beyond the owner ceiling or model list, only models the machine shares. Built into `decide` (`preload`), the Pre-loading section and `balance::plan`.
2. Suggest mode shows a "Do it" button for allowed actions (as in the mode table).
3. The owner does not see members' tuner logs, advice or last action; the Pool tab shows modes (with limit, spare capacity and loaded models, which the pool already uses for placement).
4. Confirmed: spare-capacity routing applies in every mode; the tuner only unloads (and now pre-loads) models barnraise itself manages or serves.

## Verified facts

1. Per-request `keep_alive` on Ollama's OpenAI-compatible `/v1/chat/completions` is ignored. Checked 2026-12-14 on Ollama 0.34.0 with `gemma3:4b`: a `/v1` request with `keep_alive: "10m"` left `expires_at` 5 minutes ahead (the default) and `keep_alive: 0` did not unload; a native `/api/generate` with an empty prompt and `keep_alive: "10m"` set `expires_at` 10 minutes ahead and `keep_alive: 0` unloaded. So the agent never changes a request body: after a request it makes one native empty-prompt call with the value (`ignored` test `real_ollama_keep_alive_on_v1` reproduces the check). `/api/ps` on 0.34.0 does carry `context_length` and `expires_at` (with a UTC offset).

## As built: differences from the design above

- The agent sets keep-alive by one native call after each request, not in the request body (Verified facts 1).
- `Decision` also carries `preload` and `tight`; `TuneInput` carries `installed`, `was_tight` and the pool's hints; `OwnerState` carries the ceiling; `History::push` takes the time.
- Unknown or hidden memory means no action at all, keep-alive included (spec rule 6).
- Mode Off drops the plan, advice, loaded list and keep-alive values at once and "Do it" refuses; "Do it" and the tick ask again just before each call (in flight, used within a minute, tight, owner switches), a keep-alive "Do it" never loads a model, and the app does not hold its runtime lock while "Do it" waits on Ollama.
- A paused, idle-only or off-schedule machine in Auto runs at the owner ceiling (the gated limit is the one stored).
- A model counts as spilling to the CPU only on a machine with a GPU (unified or discrete) and when `size_vram` was reported (`Option`).
- Over 90% of memory in use keep-alive is never lengthened, and while swapping (over 97%) an idle model may be unloaded without the 60 s wait. The simulation asserts the tuner adds no more than one tick of time past 97% of RAM in any seed (scenario A seed 1: 55 s down to 1 s).
- The pool sends a hint for one model to one machine at most once a minute.
- An unload is only chosen when the model's memory brings free memory over the reserve with the hysteresis margin; found in the simulation, where smaller models were unloaded and reloaded for nothing.
- The agent's `wait_s` is approximated by the first-byte time when more than one request is in flight.
- The owner's Pool tab shows mode, limit, ceiling, spare and loaded models (answer 3).
- Metrics are summed over the machines now in the pool (the agents send their counts in `/barnraise/info`); a machine that leaves drops out of the totals.
- The simulation (`tests/sim_tuner.rs`) holds the memory model constants in its golden file. In scenario B the tuner cannot lower a peak that coincides with a big model answering a request, so the test asserts the peak is not higher in any seed, lower in at least one, and that time past 97% of RAM is lower in all.
- The real run (`real_run_off_then_auto`, 2026-12-14, Ollama 0.34.0) is in the research note; it is one model and 30 requests a phase and shows the calls working, not a speed-up.
- The shell does not unload a model whose keep-alive it set in the last 5 minutes (the two actions would contradict each other); while the machine swaps (over 97% of memory in use) that protection is off and the unload happens at once. "Do it" on an unload card is the owner's own choice and is not held back (E2E 12-15).
