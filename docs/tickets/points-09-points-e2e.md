# points-09 E2E: this Mac plus 4 simulated machines

Size S (1 d) | Depends on: points-07, points-08 | Status: todo

## Why
Proves the whole **points** loop on a real **pool**: earn, link, priority, **daily limit**, grant, off switch.

## Scope
- New `tests/points.rs` (ports 8740-8749 via `common::bind_free` and `common::serial()`): 1 pool, 4 agents, 4 fake backends = 9 ports. Machines: A1 and A2 (member A), B (member B), M (owner machine, "this Mac"). A fifth variant uses a real second machine.
- `tests/common/mod.rs`: helpers `link_member_key`, `points_of(key)`.
- `#[ignore]` variant `real_second_machine`, enabled by `BARNRAISE_E2E_PEER=<join code>`: the test pool serves one request on this Mac and one on the peer machine, asserts the peer's member earns, and prints instructions when the variable is unset.

## Out of scope
Time travel (simulation, points-10); UI rendering.

## Interface
Test helpers only.

## Acceptance criteria
1. A guest key served by A earns A points; the number matches `ceil(tokens x w / 1000)`.
2. A serving A's own key earns 0; the owner key served by M earns 0; the owner key served by A earns A points (Q29).
3. Linking a guest key keeps its usage and quota.
4. Under load, a priority request from A completes before earlier normal ones and burns 2; the owner key jumps with weight 4 at no cost (Q31).
5. Points off stops earning and priority; balances remain.
6. Grant adds a visible balance; the buy-limit path turns a 429 into 200.
7. The ignored real-machine variant passes with a second machine and does nothing otherwise.

## Test plan (write first)
1. `::guest_request_earns` (1).
2. `::same_person_and_owner_machine_earn_nothing` (2).
3. `::linking_keeps_usage` (3).
4. `::priority_goes_first_and_burns` and `::owner_key_free_weight_four` (4).
5. `::off_switch`, `::grant`, `::buy_limit_turns_429_into_200` (5, 6).
6. `::real_second_machine` `#[ignore]` (7).

## Dependencies
points-07, points-08.

## Risks
- Priority ordering needs a slow backend so the queue builds; use `BackendOpts.delay` and poll, not fixed sleeps.
- Serialised tests are slow: keep one cluster per test, no more than 4 agents.
- Real-machine variant needs the peer to accept a join code; document the steps in the test header.
