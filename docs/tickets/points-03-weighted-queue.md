# points-03 Weighted queue

Size S (1 d) | Depends on: none | Status: todo

## Why
**Queue priority** is a larger share of turns, not a place at the front. Weighted fair queuing with finish tags gives that and keeps the same maximum wait for everyone.

## Scope
- `src/queue.rs`: `Waiter` gains `tag: u64`; `Queue` gains `last_tag: HashMap<i64, u64>` and `virtual_time: u64`; `push` takes `weight`; `grant_next` serves the placeable job with the smallest tag (ties by id).
- `src/pool.rs`: `wait_in_queue` (line ~1141) passes weight 1 for every key; no production behaviour change.
- Amend `docs/specs/10-queue.md` ("Fair share") to the tag rule.

## Out of scope
Where weights come from (points-07); points; changing `--queue-wait` (60 s).

## Interface
```rust
Queue::push(&mut self, key: i64, job: Job, weight: u32 /* clamped 1..=4 */, now: Instant, cap: usize)
    -> Result<(u64, oneshot::Receiver<G>), Full>;
// tag = max(v, last_tag[key]) + 12 / weight, v = tag of the job served last
```
Flag: spec 15 writes `push(key, job, weight, now, cap)`; the current code takes `(key, job, now, cap)`, so only `weight` is new.

## Acceptance criteria
1. With all weights 1, the grant order equals today's round-robin for every existing queue test.
2. Two backlogged keys of weight 4 and 1 get grants in ratio 4:1 over 50 grants (exactly within 1).
3. A weight-1 key still gets at least `1 / sum(weights)` of grants; it is never starved.
4. A job that cannot be placed is skipped, as today, without consuming its turn.
5. `push` clamps weight to 1..=4; weight 0 acts as 1, 9 as 4.
6. `last_tag` is dropped when a key has no waiting jobs and no history needed (memory does not grow with every key forever).

## Test plan (write first)
1. `src/queue.rs` tests: copy the existing round-robin tests with weight 1 first (criterion 1) and make them pass.
2. `ratio_four_to_one`, `weight_one_not_starved`, `unplaceable_skipped`, `weight_clamped`, `tags_forgotten`.
3. `tests/queue.rs`: unchanged, must pass.

## Dependencies
None.

## Risks
- A key arriving after a long idle must not get a burst: `max(v, last_tag)` handles it; test with an idle key.
- Spec 15 says each wait is bounded by the 60 s limit, which is unchanged: add an assertion that a weight-1 key under a weight-4 backlog is granted before 60 s in the simulation (points-10), not here.
- Tag unit 12 divides 1..4 exactly (12/1, 12/2, 12/3, 12/4).
