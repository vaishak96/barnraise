# points-08 Daily limit purchase

Size S (1 d) | Depends on: points-05 | Status: todo

## Why
**Points** also raise the **daily limit** of a **key** for the current day. The **owner** has no daily limit.

## Scope
- `src/pool.rs`: `POST /v1/barnraise/points/limit {"tokens": n}` buys; `chat` quota check (line ~1531) uses `daily_tokens + boost_today`; owner key skips the check.
- `src/points.rs`: `Cmd::BuyLimit` already exists (points-04); this ticket wires it and adds `points_boost` reads.
- `src/app.js` Ask: "Raise today's limit" button, disabled with a reason when unavailable.
- `check_quota` (line ~160) takes an optional boost argument.

## Out of scope
Automatic purchases, refunds of bought limit, changing limits for the owner.

## Interface
```rust
pub fn check_quota(key: &Key, tokens_today: i64, requests_today: i64, boost_tokens: i64) -> Result<(), String>;
// POST /v1/barnraise/points/limit {"tokens": n} -> 200 {"bought": n, "points": p} | 402 | 403 | 422
```

## Acceptance criteria
1. A key at its limit gets 429; after buying, the next request returns 200.
2. Cost is `ceil(tokens / 500)` points, taken oldest lot first; insufficient balance returns 402 and changes nothing.
3. Guest key or points off returns 403; over twice the key's daily tokens returns 422.
4. The boost applies to the current UTC day only; the next day the limit is the original.
5. A key with no daily limit never needs it and the purchase is a no-op error 422.
6. The owner key is never limited and cannot buy.

## Test plan (write first)
1. `src/pool.rs`: `check_quota` tests extended with boost (existing tests near line 2547 keep boost 0).
2. `src/points.rs`: `buy_limit` cases per criteria 2-5 with a manual clock across midnight.
3. `tests/controls.rs`: 429 to 200 path with a key limited to a few tokens, and the 402/403/422 refusals.

## Dependencies
points-05.

## Risks
- Quota counters use UTC day (`db::day_start`); boost uses the same day number or it drifts.
- Cost rate and the 2x cap are proposals (spec 15, conflict 4), tuned in points-10.
- Concurrent requests may overshoot the limit by the in-flight count: same as today.
