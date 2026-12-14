# fix-08 Refunds are written to points_event

Size S (0.5 d) | Depends on: points-07 | Status: done

## Why
Source: simulation report, bug 8. Spec 15 says `points_event` records burn, refund, buy, grant and expire. A refund puts the points back into the lot they came from and nothing is logged, so after 3 refunds the burn rows (-16) no longer add up to the net burn (-12).

## Scope
- `src/points.rs`: `Event::is_refund` (a credit with no usage, no source key and no note).
- `src/db.rs` `commit`: such a credit is logged as `refund` instead of nothing (or `grant` for a lot that came from a grant).

## Out of scope
Changing balances or lots.

## Acceptance criteria
1. After a burn and its refund `points_event` has a `burn` row of -2 and a `refund` row of +2 and the rows sum to 0.
2. A refund of points that came from a grant is not logged as a grant.
3. Earn and grant logging is unchanged.

## Test plan (write first)
`tests/points.rs`: a priority job that times out, then read the rows (via the replica dump or SQL on the db); `src/db.rs` unit test for the grant-sourced lot.

## Risks
- Standby replication copies `points_event` rows; a refund row is just another kind.
