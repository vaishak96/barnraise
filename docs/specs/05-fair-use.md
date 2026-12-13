# 05 Fair use: keys, quotas, ledger

- Clients use per-person API keys: `barnraise keys create NAME [--daily-tokens N] [--daily-requests N] [--max-concurrent N] [--keep-local]`.
  The secret (`br-...`) is shown once; SQLite stores only its SHA-256 (keys are 256-bit random, so a plain hash is enough).
- **Quotas**: per key, per UTC day, in tokens and requests, plus a concurrent cap (default 4) so one person cannot occupy
  every member. Checked before routing: `429` with which limit. Tokens are counted after the fact, so a key can overshoot by
  one request. `0` means unlimited.
- **Ledger** (`usage` table): time, key id, member, model, prompt/completion tokens, latency ms, status, whether tokens
  were reported by the member or estimated. No prompt or completion text is ever stored.
- Fair share is visible, and members can act on it with **points** ([15](15-points.md)): a member's key earns points when
  the member's machines serve others, and can spend them to raise today's token limit (`POST /v1/barnraise/points/limit`,
  500 tokens per point, at most 2x the key's daily limit bought in one day). The
  boost applies to today only. The owner key is never limited. The dashboard shows tokens used per key and tokens served
  per member.
- `barnraise keys` lists keys with today's usage; `keys revoke ID` takes effect on the next request.
