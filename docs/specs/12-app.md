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
