# pod-08 Simulation harness and golden file (pod)

Size M (2 d) | Depends on: pod-04, pod-05 | Status: todo

## Why
Shows over many seeds that **placement suggestions** reduce waits and obey the throttle rules, without a network, and gives points a shared harness later.

## Scope
- `Cargo.toml` `[dev-dependencies]`: `rand_chacha = "=<exact>"`, `rand_core = "=<exact>"` (pinned with `=`; no change to the release build).
- New `tests/sim/mod.rs` (harness: virtual clock `Ts`, event list, `SimPool`) and `tests/sim.rs`; `tests/sim/golden.json`.
- Uses the real `fit::fits`, `pool::rank_detail`, `queue::Queue`, `pod::advise`, with in-memory `SuggestStore` and `Puller` (marks a model present after N virtual ms). No tokio runtime, no sockets. Queue timestamps are `base + offset` `Instant`s.

## Out of scope
`Pool` glue (covered by pod-07); points (points-10 extends this harness); real clocks.

## Interface
```rust
pub struct Sim { /* seed, clock, machines, queue, pod */ }
pub fn run(seed: [u8; 32], policy: Owner) -> Summary;    // Owner::Obedient | Owner::Ignores
```
Scenario fixed in the file: seeds are the 32-byte arrays `[0;32]`, `[1;32]`, `[2;32]` built by hand; RNG is `rand_chacha::ChaCha8Rng` over integers only; 20 machines with mixed memory, speed and installed models; 500 requests; arrival gaps and model choice from the RNG.

## Acceptance criteria
1. A golden-value test pins the first 16 `u64` outputs of `ChaCha8Rng` for seed `[0;32]` (catches RNG drift).
2. The same seed run twice gives a byte-identical `Summary` (hash equal).
3. At most 1 suggestion per machine per virtual hour, in every seed.
4. No suggestion for a model of unknown size; none within 7 virtual days of "Not now".
5. With the obedient owner (accepts after a fixed delay), p95 wait is lower than with `Owner::Ignores`, in all three seeds.
6. `tests/sim/golden.json` holds counts per seed (suggestions, loads, hides, p95); the test compares exactly; regenerating needs `UPDATE_GOLDEN=1`, never automatic.
7. The test binary runs in under 10 s in debug.

## Test plan (write first)
1. `tests/sim.rs::chacha_golden` (criterion 1) before any harness.
2. `::same_seed_same_summary` using a trivial one-machine `Sim`.
3. Then build the 20 machine scenario and add `::throttle_holds`, `::unknown_size_never`, `::hide_seven_days`, `::obedient_beats_ignoring`, `::golden_counts`.

## Dependencies
pod-04, pod-05 (`PodService` traits, in-memory adapters).

## Risks
- `StdRng` is not portable; only ChaCha8Rng is allowed here.
- Spec time type `Ts` (ms) vs code `f64` seconds and `Instant`; harness bridges both. Flag.
- Golden file churn: any change to `advise` rules alters it; reviewers must read the diff.
- Must stay free of tokio: `Queue` needs `oneshot` channels, which work without a runtime to create; confirm in the first test.
