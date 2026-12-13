# points-11 Docs, spec amendments, release notes (points)

Size S (0.5 d) | Depends on: points-09, points-10 | Status: todo

## Why
Members, **owners** and operators must know how **points** work, what cannot happen (no cash value, no transfer) and how it changes **queue priority** and the **daily limit**.

## Scope
- `README.md`: points section (earn, priority, limit, expiry, owner controls) and release notes (points on by default; standby on an older version loses points on failover).
- `docs/specs/15-points.md`: "Status: built"; remove "Proposed glossary additions"; Q29, Q31 stay final.
- `docs/specs/05-fair-use.md` (daily limit with boost) and `docs/specs/10-queue.md` (weights, tags; written in points-03, check it).
- `GLOSSARY.md`: check **Points**, **Guest key**, **Queue priority**, **Daily limit** wording.
- `docs/adr/0002-points-per-key-no-cash-value.md`: add "Consequence done: keys are linked to members".

## Out of scope
Code and tests.

## Interface
None.

## Acceptance criteria
1. README says points have no cash value, cannot be transferred, belong to one pool and expire after 90 days.
2. Spec 15 has no remaining "open", "proposed", "confirm" for Q29 or Q31.
3. Specs 05 and 10 describe weights 1 and 4 and the unchanged 60 s maximum wait.
4. All links resolve; `cargo test` unchanged.

## Test plan (write first)
Docs only. Before editing run and record: `grep -n "Proposed\|confirm" docs/specs/15-points.md`; after editing it must show none; run a link check over `docs/**/*.md` and `README.md`.

## Dependencies
points-09, points-10.

## Risks
- Inconsistencies to correct here (flagged, not fixed in the specs): spec 15 calls **Guest key** a proposed glossary term but `GLOSSARY.md` already defines it; spec 15 conflict 1 says the glossary says "nearer the front" but it says "a larger share of turns".
- The name `members` for machines remains until a rename ticket (spec 15, conflict 3).
