# pod-04 Pure pod module: advise, shown, dismissed, card

Size M (2 d) | Depends on: pod-01 | Status: todo

## Why
The **virtual pod** decides when and where to make a **placement suggestion**. A pure function makes every rule testable without a network.

## Scope
- New `src/pod.rs` (`pub mod pod;` in `src/lib.rs`): types and functions below, no I/O, no clock reads, no randomness; uses `fit::fits`.
- No other file changes.

## Out of scope
Collecting facts or waits (pod-05), persistence, HTTP, UI, any `Puller` call.

## Interface
```rust
pub type Ts = u64; // unix ms
pub fn advise(input: &Input, now: Ts) -> Vec<Suggestion>;
pub fn shown(s: &Suggestion, now: Ts) -> Seen;
pub fn dismissed(s: &Suggestion, now: Ts, cfg: &Cfg) -> Seen;   // hidden 7 days
pub fn card(machines: &[MachineFacts], queue_depth: usize) -> PodCard;
// Input, MachineFacts, ModelFact, Wait, WaitKind, Suggestion, Seen, Cfg, Reason as in spec 14, module 2
```
`Cfg` defaults: trigger 10_000 ms, window 600_000, gap 3_600_000, hide 604_800_000, ctx 4096, max_shown 3. `Suggestion.id` = hash of (machine, model), stable.

## Acceptance criteria
1. A wait of exactly 10 s gives no suggestion; 10 001 ms does. A `NoMachine` wait counts at any length.
2. A model that no machine lists (unknown size) is never suggested.
3. A machine is a candidate only if healthy, accepting, Ollama, `can_pull`, not pulling, not already listing the model.
4. Known free disk below `1.1 x bytes + 1 GiB` removes the machine; unknown (hidden) disk keeps it and sets `needs_disk`.
5. Unknown (hidden) memory keeps the machine and sets `needs_mem` (founder Q32); known memory with `fits == No` removes it.
6. Ranking: models by summed wait descending then fewer holders; machines by most free memory, fewest in flight, then name. Output order is total and identical across runs.
7. At most one suggestion per machine and `max_shown` in all; a machine with a suggestion `shown` within the last hour gets no new one.
8. A (machine, model) pair in `Seen` with `hidden_until > now` is dropped; `dismissed` sets `hidden_until = now + 7 days`.
9. `card` sums memory only over machines that share it and reports how many hide it.

## Test plan (write first)
All in `src/pod.rs` `#[cfg(test)]`, through `advise`/`card` only:
1. `wait_edge_10s`, `no_machine_wait_counts`, `unknown_size_skipped` (criteria 1-2).
2. `candidate_filters` table (criterion 3), `llama_server_never_targeted`.
3. `disk_hidden_keeps_with_needs_disk`, `disk_too_small_removes`, `memory_hidden_keeps_with_needs_mem`.
4. `ranking_is_deterministic`: shuffled input, same output.
5. `one_per_machine_per_hour`, `hidden_for_seven_days`, `max_shown`.
6. `card_sums_only_sharing_machines`.

## Dependencies
pod-01 (`fits`, `KvShape`).

## Risks
- Time type: spec uses `Ts` u64 ms; existing code uses `f64` seconds (`now_ts`, `Pool::clock`). Conversion lives in pod-05; flag, not fixed.
- Thresholds are defaults; the E2E (pod-07) lowers `wait_trigger_ms` through `Cfg`.
- "NoMachine" means no machine that lists the model can fit it; confirm against the 404 path in `src/pool.rs` (~line 1667), which tests `listed`.
