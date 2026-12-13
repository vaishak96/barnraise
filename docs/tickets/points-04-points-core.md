# points-04 Points core: decide, stores, lots, cap, expiry

Size M (2 d) | Depends on: points-01 | Status: todo

## Why
**Points** need one place that decides every earn, burn, grant and expiry, testable without a network or a database.

## Scope
- New `src/points.rs` (`pub mod points;`): `Points<S>`, `Cmd`, `Outcome`, `Skip`, `Tier`, `Refusal`, `Served`, `Who`, `KeyPoints`, `PointsStore`, internal `decide`, `MemStore`.
- `src/db.rs`: tables `points_lot`, `points_cap`, `points_event`, `points_boost`; `usage.points` column; `impl PointsStore for Db` (`SqlitePoints`), `sweep(now)`; meta `points_enabled`. `Replica` fields (serde default; standby ids use `STANDBY_ID_BASE`).
- Constants: weight `clamp(round(GiB),1,64)`, `PRIORITY_BURN = 2`, `PER_KEY_DAILY_CAP = 2000`, 500 tokens per point, 90-day expiry.

## Out of scope
Calling it from the answer path (points-05), HTTP, UI, queue.

## Interface
```rust
impl<S: PointsStore> Points<S> { pub fn apply(&self, cmd: Cmd, now: Ts) -> Result<Outcome, Refusal>; pub fn view(&self, key: KeyId, now: Ts) -> KeyPoints; }
pub enum Skip { Off, SelfServed, OwnerMachine, GuestServer, Estimated, NotServed, CapReached }
pub trait PointsStore { fn book(&self, key: KeyId, now: Ts) -> Book; fn commit(&self, key: KeyId, events: &[Event]) -> Result<(), StoreError>; fn enabled(&self) -> bool; }
```
`Cmd::Priority`/`Refund`/`BuyLimit` are implemented here too, so later tickets only call them.

## Acceptance criteria
1. `Earn` pays `ceil(completion_tokens x w / 1000)` only when points are on, status 200, not estimated, tokens >= 1, server is a linked member machine.
2. `Earn` skips `OwnerMachine` (server on an **own machine**) and `SelfServed` (same person or same key); earns when the requester is a guest key or the owner key (Q29).
3. Per (earner, requester key, UTC day) the total never exceeds 2000; the remainder is paid, then `CapReached`.
4. A second `Earn` for the same `usage_id` pays nothing (idempotent).
5. Burn takes the oldest lot first; lots expire at exactly 90 days; expired lots never count in `view`.
6. Owner key `Priority` returns `Tier::Priority` and spends nothing (Q31); guest key returns `Normal`; linked key with balance < 2 returns `Normal`.
7. `Grant` negative never takes a balance below 0. `BuyLimit` costs `ceil(tokens/500)` and is refused for guests, when off, or over twice the daily limit.
8. Conservation holds per key: earned - burned - bought - expired + granted + refunded = balance.

## Test plan (write first)
1. `src/points.rs` with `MemStore`: one test per `Skip`, cap arithmetic, idempotence, oldest-first burn, expiry at day 90 and day 90 minus 1 ms, grant floor, refund, boost cap, owner free priority.
2. A property-style loop over a fixed seed list (hand-written xorshift, no new crate) asserting criterion 8.
3. `src/db.rs`: same scenarios against `Db` through the trait; atomic commit on error; `sweep` removes only expired lots.

## Dependencies
points-01 (people, owner flag). Uses `Ts` from `pod` (pod-04); if pod is not built, move `Ts` to `util.rs` (flag).

## Risks
- `Db::record_usage` (line ~421) returns `()`, spec needs the `usage_id`: change in points-05.
- Weight formula and amounts are proposals (spec 15, conflict 4); tuned in points-10.
- A lot may expire up to 24 h early (daily lots): documented, tested.
