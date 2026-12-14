# fix-04 Lockout spares loopback, Retry-After tells the real wait

Size S (0.5 d) | Depends on: none | Status: done

## Why
Source: simulation report, bug 4. Failed TLS handshakes from 127.0.0.1 (a client with TLS below 1.3) counted as failed authentications and locked the owner's own address out for 267 s; connections were dropped at the handshake. Separately every refusal of the per-address guard answers `429` with `Retry-After: 60`, though the rate limit window is one second.

## Scope
- `src/pool.rs` `PoolGate::tls_failed`: a failed handshake from a loopback address is not counted. Wrong API keys from loopback still count (the existing guessing test relies on it).
- `src/guard.rs`: `Guard::retry_after(ip)` returns the seconds until the address is served again (rest of the lockout, or rest of the one-second window, at least 1); `guard_mw` uses it for the header.

## Out of scope
Changing the limits (100 requests a second, 10 failures, 300 s lockout) or exempting loopback from the rate limit.

## Acceptance criteria
1. Twenty failed TLS handshakes from 127.0.0.1 do not lock it out; the same from another address do.
2. A rate-limited answer carries `Retry-After` of 1 (or the seconds left in the window), not 60.
3. A locked-out answer carries the seconds left of the lockout.
4. `guessing_api_keys_triggers_a_lockout` still passes.

## Test plan (write first)
`src/guard.rs` unit tests for `retry_after` with the injectable clock; `tests/secure.rs`: failed handshakes from loopback leave `is_locked` false; a burst over the rate limit returns a `Retry-After` below 60.

## Risks
- A caller that honoured 60 now retries sooner; that is the point.
