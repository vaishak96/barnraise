# fix-05 Metrics: points burned, revoked keys

Size S (0.5 d) | Depends on: points-07 | Status: done

## Why
Source: simulation report, bug 5. Spec 15 lists `barnraise_points_burned_total`; `/metrics` has none. A revoked key (3 requests) is missing from `barnraise_key_requests_total`, so a counter that Prometheus had seen disappears. Third item of the report, the failed mid-stream answer that is in the ledger but not in the counters, is by design (the counters say "answered successfully") and is only noted in the metrics help text.

## Scope
- `src/pool.rs`, `src/metrics.rs`: count the points burned for priority waits and the points refunded, as two counters that only grow: `barnraise_points_burned_total` and `barnraise_points_refunded_total` (net burn is the difference).
- `src/db.rs` `totals_by_key`: include revoked keys.

## Out of scope
Changing what counts as an answered request.

## Acceptance criteria
1. After a priority request burns 2 points, `/metrics` shows `barnraise_points_burned_total 2`; after a refund the refunded counter shows 2.
2. A revoked key that served requests still shows in `barnraise_key_requests_total` and `barnraise_key_tokens_total`.
3. Existing metrics lines are unchanged.

## Test plan (write first)
`tests/metrics.rs`: burn through a queued priority request, scrape, assert the line; revoke a key with usage, scrape, assert its line.

## Risks
- Whether to keep revoked keys in the metrics for ever is a policy question; this ticket keeps them, as counters must not vanish.
