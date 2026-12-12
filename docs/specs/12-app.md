# 12 Local web app (`barnraise app`)

`barnraise app [--port 8745] [--no-open]` starts one page on `http://127.0.0.1:8745` and opens the browser. It runs the
pool and the agent inside the same process, by calling the same Rust functions the CLI uses (`init_pool`, `make_invite`,
`do_join`, `start_agent`). The pool API and agent ports are never exposed to the page. State lives in the usual home
(`--home`), so the CLI and the app are interchangeable. On start the app resumes a pool or agent already configured there.

## Screens
1. **Welcome** (nothing configured): Start a pool, or Join a pool.
2. **Pool tab, not running**: name, reach (this machine only, LAN, internet with a public `https://` address), port, Start.
3. **Pool tab, running**: address and fingerprint; create invite (own machine, uses, expiry) with a copyable code, a
   `barnraise://join?invite=` link and a QR (SVG, built from the `qrcode` crate's modules); create key (quotas, concurrency,
   keep-local), shown once; members with load, models, keys with queue depth and oldest wait, shard group, standby, stop.
4. **My machine, not joined**: paste an invite, see the pool name and fingerprint, tick that you trust it, detect local
   Ollama / llama.cpp models, choose models, max concurrent, idle-only minutes, a time window, sharding and its memory cap,
   dial-out or listen. Then Join.
5. **My machine, joined**: SERVING, IDLE-WAITING, PAUSED or OFFLINE in large type with the reason; Pause/Resume; Leave
   (confirmation); requests and tokens served today; the privacy reminder.
The dashboard of the CLI is the Pool tab here.

## API (internal)
`GET /`, `/app.css`, `/app.js`, `/api/state`, `/api/backends?url=` and `POST /api/do/{action}` with actions `pool-create`,
`pool-stop`, `invite`, `key-create`, `key-revoke`, `member-remove`, `join-inspect`, `join`, `pause`, `resume`, `leave`.

## Security
- Bound to loopback; Host must be `127.0.0.1:PORT` or `localhost:PORT`; an `Origin`, when present, must match; POST requires it.
- A random per-process CSRF token is placed in the page and must come back in `X-CSRF-Token` (never in a URL or cookie).
- POST is JSON only (`415` otherwise), body cap 16 KB (`413`), strict CSP: scripts and styles from `'self'` only, no inline
  code, no `unsafe-inline`; the page never uses `innerHTML`.
- Secrets (API keys, invite codes) appear only in the response that created them. State never contains them, nothing is logged.
- The backend scan only probes `http://127.0.0.1` or `localhost`.

## Limits
- "Give versus get": the member side counts what it served; what a member *used* from someone else's pool is only visible
  to that pool's owner. Tokens served count only when the backend reports usage.
- A job queued while every member is busy counts against the key's `max_concurrent`. See spec 10.
- The app serves over plain HTTP to the same machine only; do not put it behind a tunnel or proxy.

## Short join codes

The Invite tab makes a code like `ABCD-EFGH-JKMN`: 12 symbols from a 32-symbol alphabet (no 0, O, 1, I, L), so 60 bits. It is valid for 15 minutes, works once, and lives in the pool's memory only.

Protocol (`src/joincode.rs`):

1. The new machine connects to the pool and records the certificate fingerprint `fp` it presents (trust on first use, for this one exchange only).
2. It sends `mac = HMAC-SHA256(code, "barnraise-join-v1|req|" + nonce + "|" + fp)`. The code itself never travels.
3. The pool computes the same MAC with its own fingerprint for every open code. A match removes the code and returns the long invite plus `tag = HMAC(code, "…|resp|" + nonce + "|" + nonce_pool + "|" + fp + "|" + invite)`.
4. The machine verifies the tag and that the invite's `fp` equals the one it connected to. From then on it pins that fingerprint like any invite.
5. The machine shows four words derived from the fingerprint. The owner's Invite tab shows the same four words; matching them is the human check. The full hex is under "Details".

Why 60 bits is enough:

- A man in the middle presents its own certificate, so the MAC it receives is bound to the wrong `fp` and the real pool rejects any relay. It cannot forge the response tag without the code.
- Online guessing: the pool allows 30 wrong proofs in total, then burns every open code. Each address is also rate limited by the guard. Success chance for an attacker is at most 30 / 2^60, about 2.6e-17 per code.
- Offline guessing: a captured request MAC lets an attacker test codes locally. At 1e11 HMACs per second the 2^60 space takes about 133 days to exhaust (half that on average), against a code that is dead after 15 minutes and one use. The attacker would also need to be on the path, because the MAC only appears on the TLS connection.
- Therefore short codes are acceptable for internet pools as well. The new machine still needs the pool address (typed under the code, or from a `barnraise://join?code=…&addr=…` link or QR). On a LAN, pools found by mDNS fill the address in. The long invite stays available under a collapsed section.
- The fetched invite stays inside the app process; the page only sees the pool name, the four words and the fingerprint.

Tests: `tests/app.rs` (success, reuse, expiry, brute-force lockout, CSRF and Origin on the new actions) and the unit tests in `src/joincode.rs`.

## One-window layout (UX pass)

- Tabs: Ask, My machine, Pool, Invite. The app never links to the separate dashboard; the Pool tab carries everything it shows.
- Ask streams an answer and prints "answered by <machine> · N in + M out = T tokens · S s". The owner's key "app" is made automatically and held in memory; a member pastes the owner's key once.
- Pool tab per role: the owner sees keys, usage, machines, models and the live feed. A member sees a read-only view fetched over mutual TLS from `GET /pool/overview` (pinned member certificate plus agent token): pool name, machines, models, today's totals, this machine's share and a feed with machine names and token counts only. No key names, per-key usage or prompt text leave the pool. Someone with neither role gets one sentence and Start/Join buttons.
- Stop, remove and revoke use an inline confirmation that says what will happen. Revoked keys sit in a collapsed "Revoked keys" section.
- Text is 24 px VT323 (rendered larger than 18 px sans), text colours at #b0b0b0 or brighter, bordered buttons with a hover invert.
