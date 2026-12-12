# 08 Threat model

| Who | Can do | Stopped by |
|---|---|---|
| Passive network observer | read traffic | TLS 1.3 on every hop |
| Active network attacker (MITM) | impersonate pool or member | fingerprint pinning in both directions; tested per hop |
| Stranger on the internet | probe, flood, guess tokens | no route returns data without a token; rate limit, lockout, connection cap, timeouts, body cap |
| Someone who copied an old invite | join | invites expire (1 h default), single-use by default, consumed on use |
| Someone who stole a member's token | pose as it | the token alone is not enough: the TLS certificate must match the pinned fingerprint |
| Stolen API key | spend quota | per-key quotas and concurrency, revoke |
| Another website in the owner's browser | drive the dashboard or app | loopback bind, Host and Origin checks, JSON-only POST, CSRF token (app), strict CSP |
| **A malicious member** | **read every prompt it serves, return wrong answers, log everything** | **not stopped**: choose members you trust; use keep-local for sensitive keys |
| A hostile pool owner | read everything routed through it | not stopped: do not join pools you do not trust |
| A member that opted in to sharding | see activations for the shard | opt-in only (`--allow-shard`), LAN only, stops on pause |

## Not defended
Confidential computing, verifiable inference, output integrity, traffic analysis, denial of service from a LAN peer with
a valid key, and a compromised member or pool machine. `cargo audit` is clean for vulnerabilities; it warns that `chrono`
is unmaintained (RUSTSEC-2026-0543).

## Invariants the tests check
Hashed keys; no prompt text stored; a token on every hop; loopback bind by default; single-use expiring invites;
keep-local never falls back to non-owned machines; idle-only refuses when idle time is unknown.
