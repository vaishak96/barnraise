# points-05 Earning in the answer path

Size S (1 d) | Depends on: points-02, points-04 | Status: todo

## Why
A **member** earns **points** when a **machine** of theirs finishes serving **tokens** to another person. This ticket connects the counted answer to `Earn`; nothing can be spent yet.

## Scope
- `src/db.rs`: `record_usage` (line ~421) returns the new `usage_id` (`i64`); the `usage` insert and the points lot update commit in one transaction on `Earn`.
- `src/pool.rs` (~line 1738, where `p.db.record_usage(&Usage {..})` runs): build `Served` (resolve `Who` for requester and server through `Db::person_of_member` and the key link; owner key = `keys.owner`), call `Points::apply(Cmd::Earn(..))`; a store error is logged and never changes the answer.
- `src/pool.rs`: `Pool` owns `Points<Db>`.
- `src/metrics.rs`: `barnraise_points_earned_total`, `barnraise_points_skipped_total{reason}`, `barnraise_points_store_errors_total`.
- `points_enabled` defaults to on only when this release ships; for this ticket it is written as `0` until points-06 adds the switch (no balances visible, nothing to spend).

## Out of scope
Views, burn, priority, limit purchase, backfill.

## Interface
```rust
Db::record_usage(&self, u: &Usage) -> i64;       // was (), now returns usage id
fn served_of(ctx: &Ctx, member: &str, prompt: i64, completion: i64, status: i64, estimated: bool) -> Served;
```

## Acceptance criteria
1. A finished answer from a linked member's machine to a guest key credits the member's key (visible in the database).
2. The owner's key requesting from a member's machine credits the member (Q29).
3. A member serving their own key, or the owner key served by an **own machine**, credits nothing and increments `skipped_total{reason}`.
4. Estimated rows and non-200 statuses credit nothing.
5. A failing store does not change the HTTP answer; the error counter rises.
6. Answers are byte-for-byte unchanged and no slower beyond the transaction (no extra network).
7. With `points_enabled = 0`, nothing is credited.

## Test plan (write first)
1. `tests/pool_routing.rs`: three fake machines, a guest key and the owner key; assertions 1-4 by reading `points_lot` through a `Db` accessor.
2. `src/pool.rs` unit: `served_of` table (owner machine, same person, guest server).
3. `tests/metrics.rs`: counter names and labels.
4. A store failure test with a `Db` opened read-only after startup is brittle; instead inject a failing `PointsStore` through `Pool::with_points` in a unit test.

## Dependencies
points-02 (linking), points-04 (`Points`).

## Risks
- Hot path: one extra SQLite write per answer; measure with the existing `bench` in `tests/scheduler.rs`.
- Streaming answers: tokens come from the pool's own count of a finished stream (`scan_sse`); an interrupted stream earns 0.
- Standby: earning on the standby while the primary is up is out of scope (spec 15); flag if `standby_gate` can allow both.
