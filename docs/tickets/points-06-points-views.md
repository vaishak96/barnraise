# points-06 Member and owner views, grant, off switch

Size M (1.5 d) | Depends on: points-05 | Status: todo

## Why
A **member** must see their **points**; the **owner** can grant points or turn them off.

## Scope
- `src/pool.rs`: `GET /v1/barnraise/points` (Bearer key) returns `KeyPoints`; `overview_for` (~line 900) adds "Your points N, M expire on DATE, earned today".
- `src/app.rs`: actions `points-grant {key_id, points, note}`, `points-set {enabled}`; `GET /api/state` adds per key `points`; join path ends with "ask the owner for a key" or, for an owner-created invite with a member name, a created key.
- `src/cli.rs`: `barnraise points [list|grant KEY N|on|off]`.
- `src/app.js`: Keys table points column, Pool tab "Points are on / off" switch and Grant box.
- Writes `points_enabled = 1` on first use of the switch (default on when this release ships).

## Out of scope
Priority, limit purchase, Ask UI.

## Interface
```
GET /v1/barnraise/points -> {balance, oldest_expiry, earned_today, boost_today, enabled}
POST /api/do/points-grant {key_id, points, note} -> {"ok":true}
POST /api/do/points-set {enabled} -> {"ok":true}
```

## Acceptance criteria
1. A guest key gets 403 "guest key" from `/v1/barnraise/points`; a linked key gets its numbers.
2. `points-grant` adds a lot expiring in 90 days; negative values clamp at 0 balance.
3. `points-set {enabled:false}` stops earning at once and shows "off" in views; balances are kept.
4. The new routes need the same auth as other client routes; grant and set need the owner app session.
5. Member view shows only that member's numbers.
6. The CLI prints the same numbers as the app.

## Test plan (write first)
1. `tests/app.rs`: grant, set off, state JSON shows `points`; CSRF refusals.
2. `tests/controls.rs`: `/v1/barnraise/points` for guest, linked, revoked keys.
3. `tests/misc.rs`: CLI `points list`/`grant`.
4. `src/pool.rs` unit: overview text builder for 0, 1, many expiring lots.

## Dependencies
points-05.

## Risks
- Points shown before they can be spent confuse members: the card says "priority and limits arrive later" until points-07/08 ship.
- Owner key never shows points (always weight 4, free; Q31).
- Spec 15 gives owner "Grant box" on the Pool tab; the Keys table is also the link menu from points-02: keep the layout consistent.
