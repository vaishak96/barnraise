# points-10 Simulation checks and golden file (points)

Size M (1.5 d) | Depends on: points-07, points-08, pod-08 | Status: todo

## Why
Fixed-seed simulation shows **points** stay conserved, cannot be farmed, expire on time and keep **queue priority** fair.

## Scope
- Extend the `tests/sim/mod.rs` harness from pod-08 with `Points<MemStore>` and the real `Queue` with weights; `tests/sim_points.rs`; `tests/sim/golden_points.json`.
- Determinism: `rand_chacha::ChaCha8Rng`, hand-built 32-byte seeds `[0;32]`, `[1;32]`, `[2;32]`; integers only; same pinned dev-dependencies as pod-08; virtual `Ts` clock.
- Scenario: 20 machines, 500 requests, a collusion pair, a weight-1 key under a weight-4 backlog, then a 120-day idle jump.

## Out of scope
Network, `Pool` glue (points-09), tuning rates beyond choosing constants.

## Interface
```rust
pub fn run_points(seed: [u8; 32]) -> PointsSummary;
```

## Acceptance criteria
1. Conservation: earned - burned - bought - expired + granted + refunded = balance for every key, every seed.
2. A colluding pair earns at most `PER_KEY_DAILY_CAP` per requester key per UTC day.
3. No points to self-served answers, owner machines or guest servers.
4. After a 120-day jump, every lot older than 90 days is gone; one at 89 days is kept.
5. Under backlog the weight-4 key's share of grants is within 10 % of 4:1 against a weight-1 key.
6. The weight-1 key's p99 wait stays below the queue-wait limit (60 s virtual).
7. Same seed twice gives the same `PointsSummary` hash; results equal `golden_points.json`; regenerate only with `UPDATE_GOLDEN=1`.

## Test plan (write first)
1. `tests/sim_points.rs::chacha_seeds_pinned` reuses pod-08's RNG golden.
2. `::conservation` and `::collusion_capped` on a 5-machine mini scenario, then the full scenario.
3. `::expiry_after_idle_jump`, `::share_matches_weights`, `::weight_one_p99`, `::deterministic_and_golden`.

## Dependencies
points-07, points-08, pod-08 (shared harness; if pod-08 slips, this ticket cannot start).

## Risks
- Constants (burn 2, cap 2000, 500 tokens per point, boost 2x) may need tuning: change them only in `points.rs` and re-record the golden in the same commit, noting why.
- Time types: virtual `Ts` ms vs code `f64` seconds; harness bridge from pod-08.
- Golden diffs are only meaningful if reviewers read them.
