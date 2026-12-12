# 05 Fair use: keys, quotas, ledger

- Clients use per-person API keys: `barnraise keys create NAME [--daily-tokens N] [--daily-requests N] [--max-concurrent N] [--keep-local]`.
  The secret (`br-...`) is shown once; SQLite stores only its SHA-256 (keys are 256-bit random, so a plain hash is enough).
- **Quotas**: per key, per UTC day, in tokens and requests, plus a concurrent cap (default 4) so one person cannot occupy
  every member. Checked before routing: `429` with which limit. Tokens are counted after the fact, so a key can overshoot by
  one request. `0` means unlimited.
- **Ledger** (`usage` table): time, key id, member, model, prompt/completion tokens, latency ms, status, whether tokens
  were reported by the member or estimated. No prompt or completion text is ever stored.
- Fair share is visible, not enforced by credits in v0.1: the dashboard shows tokens used per key and tokens served per
  member, so a group can see who takes and who gives.
- `barnraise keys` lists keys with today's usage; `keys revoke ID` takes effect on the next request.
