# points-07 Priority: header, burn, refund, weights

Size M (1.5 d) | Depends on: points-03, points-05 | Status: todo

## Why
**Points** buy **queue priority**: a larger share of turns, with the same maximum wait for everyone. The **owner** key always has weight 4, free (Q31).

## Scope
- `src/pool.rs` chat path (line ~1514) and `wait_in_queue` (~line 1141): read `X-Barnraise-Priority: 1`, call `Points::apply(Cmd::Priority)`, pass `Tier::weight()` to `Queue::push`, add response header `x-barnraise-priority: used|unavailable|off`; call `Cmd::Refund` when the job leaves the queue unserved (`Waiting::drop`/`finish("timeout"|"cancelled")`, ~line 1035).
- A request placed at once, without queueing, never burns.
- `src/points.rs`: `Tier::weight()` is the only place the number 4 appears.
- `src/app.js` Ask: "Priority" checkbox, disabled with a reason when unavailable.

## Out of scope
Limit purchase (points-08); changing `--queue-wait`.

## Interface
```rust
pub enum Tier { Normal, Priority }
impl Tier { pub fn weight(self) -> u32 { match self { Tier::Normal => 1, Tier::Priority => 4 } } }
```

## Acceptance criteria
1. Without the header, behaviour and queue order are exactly as before.
2. Owner key with the header (or always, for the owner key) gets weight 4 and loses no points.
3. A linked key with 2 or more points that queues burns 2 (oldest lot first) and gets weight 4; with fewer, `unavailable`, weight 1, no error.
4. A guest key gets `unavailable` and is queued normally.
5. If the queued request times out or the client leaves, the 2 points are refunded; if it is served, they stay burned.
6. Points off gives `off` and weight 1 for everyone except the owner key.
7. Under a backlog, a weight-4 key gets about four times the grants of a weight-1 key and the weight-1 key still waits no longer than `--queue-wait`.

## Test plan (write first)
1. `src/points.rs`: `priority_burns_two`, `refund_restores_lot`, `owner_free`, `guest_normal`, `off_normal`.
2. `tests/queue.rs`: header gives `x-barnraise-priority`; slow single machine, 6 queued requests, the priority key's request completes before normal ones queued earlier (use ports 8740-8749 harness).
3. `tests/queue.rs`: timed-out priority request refunds.
4. `tests/pool_routing.rs`: no-header path unchanged.

## Dependencies
points-03 (weights), points-05 (balances exist).

## Risks
- Glossary check: **Queue priority** already reads "larger share of turns"; keep UI copy consistent.
- Burn and refund must be atomic with the queue decision; a crash between them can lose 2 points: acceptable, documented.
- `Waiting::drop` runs in a destructor: Refund must not block or panic.
