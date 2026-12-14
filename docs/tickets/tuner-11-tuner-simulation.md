# tuner-11 Simulation: before and after numbers, golden file (tuner)

Size M (2 d) | Depends on: tuner-03, tuner-07, tuner-08 | Status: done

## Why
Prove that the tuner improves wait time, requests per minute and memory use over many seeds before any real hardware run (founder Q7).

## Scope
- Extend `tests/sim/mod.rs` with a memory model (weights, KV by slots, reload cost proportional to size) and `Policy::{NoTuner, Tuner}`; uses the real `tune::decide`, `gate`, `balance`, `rank_detail`, `Queue`.
- Two scenarios: A, 20 machines and 500 requests with mixed popularity (as pod-08); B, a memory squeeze (a third of machines get a big model resident plus a burst of small-model requests).
- `tests/sim/golden_tuner.json`: per seed and scenario, both policies: p50 and p95 wait, requests per minute, mean and peak memory used, reloads.

## Out of scope
Network, real clocks, Ollama.

## Interface
`pub fn run_tuner(seed: [u8; 32], scenario: Scenario, policy: Policy) -> Summary;`

## Acceptance criteria
1. Same seed twice gives a byte-identical `Summary`.
2. In all three seeds and both scenarios, `Tuner` has lower p95 wait than `NoTuner`.
3. In scenario B peak memory used is lower, and no machine exceeds its ceiling or runs a model not in its list.
4. No unload of an in-flight model; at most 1 unload per machine per 30 virtual seconds; the tuner never produces a model option.
5. Reloads caused by the tuner are at most 5% of requests (a bound chosen to fail visibly if unloading is too eager).
6. Golden compare is exact; regenerate only with `UPDATE_GOLDEN=1`; the before/after table is printed by `cargo test -- --nocapture` and pasted in the PR.
7. Debug run under 10 s.

## Test plan (write first)
`tests/sim_tuner.rs`: `same_seed_same_summary`, `tuner_beats_baseline`, `squeeze_peak_memory_lower`, `safety_invariants`, `reload_bound`, `golden_counts`. Write the baseline numbers first (NoTuner), then add the policy.

## Dependencies
tuner-03, tuner-07, tuner-08. Spec: [16 machine tuner](../specs/16-machine-tuner.md).

## Risks
- The result depends on the memory and reload cost model: record its constants and their source (spec 16, research) in the golden file header.
- If the tuner does not beat the baseline, change the rules or the claim; do not tune the scenario.
