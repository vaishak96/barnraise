# tuner-07 Placement prefers spare capacity

Size M (1.5 d) | Depends on: tuner-05 | Status: todo

## Why
Route to the machine with the most room instead of only the fastest estimate.

## Scope
- New `src/balance.rs` with `spare()` (pure).
- `pool::rank_detail`: estimated time multiplied by `1 + SPARE_WEIGHT x (1 - spare)`, `SPARE_WEIGHT = 0.3` constant next to the others, before the best-fit band.

## Out of scope
Hints (tuner-08).

## Interface
`pub fn spare(&MachineView, model: &str, &BalanceCfg) -> f64;` (spec 16 module 2).

## Acceptance criteria
1. `spare` is in 0..1; loaded model uses `mem_spare = 1`; unknown free memory gives 0.5 for the memory part.
2. With equal estimates, the machine with more spare capacity wins; with a clearly faster machine (outside the band) the fast one still wins.
3. Ineligible machines (paused, model not listed, does not fit) never get chosen by spare.
4. With no tuner data every existing scheduler test is unchanged (weight applies to existing facts only: limit falls back to `max_concurrent`).

## Test plan (write first)
`src/balance.rs` unit tests (`spare_range`, `spare_loaded_vs_cold`, `spare_unknown_memory`); `tests/scheduler.rs`: `spare_breaks_ties`, `fast_machine_still_wins`; existing scheduler tests unmodified.

## Dependencies
tuner-05. Spec: [16 machine tuner](../specs/16-machine-tuner.md).

## Risks
- Changes placement for all pools (small weight); keep the constant out of any wire format; release note in tuner-13.
