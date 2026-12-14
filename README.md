# barnraise

Pool the computers on your network, plus friends you invite, into **one OpenAI-compatible LLM endpoint**.
One static binary, no Python, no runtime.

Each machine keeps running Ollama or a llama.cpp server. barnraise sends each whole request to the best available
machine that has the model you asked for, with health checks, failover and streaming. Point any OpenAI client at the pool.

```
your tools --(API key)--> POOL --(agent token)--> member agent --> Ollama / llama-server (localhost only)
```

The Python v0.1 is kept on the [`python-v0.1`](https://github.com/vaishak96/barnraise/tree/python-v0.1) branch.

## Privacy warning (read this first)

**Every member machine decrypts and reads the prompts it serves, and the answers it produces.** The model runs on their
computer. TLS protects the network between machines; it cannot hide anything from the machine doing the work. A
malicious member can also log prompts, return wrong or poisoned answers, or lie about which model it runs. Nothing
verifies output.

So: **only pool with people you trust**, such as a housemate, a colleague or your own machines. Do not send secrets,
client data or anything private to a pool whose members you would not hand that to.

What barnraise does to limit the damage:

- **Encrypted and pinned**: every hop is TLS 1.3 and both ends pin the other's certificate fingerprint (carried in the
  invite). No public CA, no plain HTTP off loopback. See [spec 07](docs/specs/07-tls-tunnel.md).
- **Keep local**: a key flag (`keys create NAME --keep-local`) or header `X-Barnraise-Keep-Local: 1` routes only to
  machines you marked as yours (`invite --own`). It never falls back to others: it fails instead.
- A token is required on every hop; there is no open proxy. The pool binds `127.0.0.1` unless you say otherwise.
- Each owner keeps the switches on their own machine: idle-only (fails closed), schedule, max concurrent, model
  allowlist, instant leave.
- API keys are stored hashed. The ledger stores token counts, never prompt text.
- Invites expire (1 hour by default) and are single-use by default.

Threat model: [docs/specs/08-threat-model.md](docs/specs/08-threat-model.md).

## What it is and is not

- It **is** request-level pooling: N machines serve N requests at once, a dead one is routed around, a busy one is
  queued or skipped, and each owner controls their own machine. **A model must fit on one member.**
- **Pooling vs sharding, in plain words.** Pooling sends your whole request to one machine that holds the whole model.
  Sharding splits one model across machines so a model too big for any one of them can run, at a large speed cost
  and with more exposure. Sharding is optional and off by default: members opt in with `join --allow-shard` and the pool
  owner starts it with `shard start` (LAN only, wired recommended). It was tested with fake endpoints only, because
  llama.cpp is not installed on the development machine; see [spec 09](docs/specs/09-sharding.md).
  For serious sharding look at [exo](https://github.com/exo-explore/exo) or llama.cpp RPC directly.
- Why not just a load balancer? Olla, LiteLLM and friends assume one operator who edits a config. barnraise adds invite
  joining, LAN discovery, per-owner controls, per-key quotas and a ledger. See [docs/research.md](docs/research.md).

This is a Rust port of the [Python implementation](https://github.com/vaishak96/barnraise) with the same commands, flags,
ports, headers (`X-Barnraise-Member`, `X-Barnraise-Attempts`) and on-disk layout, plus TLS, the tunnel, a queue, sticky
routing, a standby pool, optional sharding and a local web app. The reasons to pick it are the single-binary install and
the smaller memory footprint; it is **not** meaningfully faster for real use because the model dominates latency.
Measurements: [docs/bench-python.md](docs/bench-python.md), [docs/bench-rust.md](docs/bench-rust.md).

## Install

From source (Rust 1.88 or newer):

```bash
cargo install --git https://github.com/vaishak96/barnraise   # or, in a clone: cargo install --path .
cargo install --path . --no-default-features   # without mDNS LAN discovery
```

Or just build it: `cargo build --release` gives `target/release/barnraise`, a single file you can copy to each machine.
You also need Ollama (or `llama-server`) on every member.

## Easiest: the local app

```bash
barnraise app            # opens http://127.0.0.1:8745
```

One page: **Start a pool** (name, this machine only / LAN / internet, then invites with a QR code and API keys) or
**Join a pool** (paste an invite, confirm the fingerprint, pick the models Ollama already has, set your limits). The
agent then runs inside the app. My machine shows SERVING, IDLE-WAITING, PAUSED or OFFLINE; the Pool tab is the
dashboard. Details and security: [spec 12](docs/specs/12-app.md). The CLI below does the same things.

## Quickstart (one pool host, two machines, LAN)

Nothing leaves localhost until you say so.

```bash
# on the pool host
barnraise init --name home
barnraise keys create me --daily-tokens 200000        # prints your API key once
barnraise serve --bind lan                            # https://<lan-ip>:8740/v1 ; dashboard on 127.0.0.1:8741
barnraise invite --own --url https://<lan-ip>:8740    # prints br1_... (valid 1 hour, one use) ; --own = YOUR machine

# on each member
barnraise join br1_... --models qwen3.5:4b --max-concurrent 1 --idle-only --listen --host lan   # LAN: pool dials in
barnraise join br1_... --models qwen3.5:4b                                                       # or: dial out, no open port
barnraise agent

# use it (the pool certificate is self-signed: pin it instead of trusting a CA)
curl -k --pinnedpubkey 'sha256//...' https://<lan-ip>:8740/v1/chat/completions \
  -H "Authorization: Bearer br-..." -H 'Content-Type: application/json' \
  -d '{"model":"qwen3.5:4b","messages":[{"role":"user","content":"hello"}]}'
```

`serve` prints the exact `--pinnedpubkey` value. Any OpenAI client works if it can pin or trust `~/.barnraise/pool-cert.pem`.
Responses carry `X-Barnraise-Member` (who served it) and `X-Barnraise-Attempts` (more than 1 means failover happened).

Reasoning models such as qwen3.5 need thinking turned off for short answers: send `"reasoning_effort": "none"`
(Ollama also accepts `think: false`). barnraise passes request fields through untouched.

## Joining from the internet

The default `join` mode is a **tunnel**: the member dials out to the pool over TLS and the pool sends requests back over
that connection, so the member opens no port. The pool needs an address members can reach (a forwarded port or a public
host): `barnraise serve --bind 0.0.0.0` (it warns) and `barnraise invite --url https://pool.example.com:8740`. The invite
carries the pool's certificate fingerprint, so no public CA is needed. Tailscale or WireGuard also work and need no
forwarded port. What this does not do: relay, NAT traversal, hide prompts from the member. Details and what could and could
not be tested locally: [spec 07](docs/specs/07-tls-tunnel.md).

## Queue, sticky routing, standby

- **Queue**: when every member is busy, a request waits (per-key FIFO, round-robin across keys, default 64 per key and
  60 s) instead of failing; expiry is `503` with `Retry-After`, a full queue is `429`. `--queue-cap`, `--queue-wait` (0 turns
  it off). [spec 10](docs/specs/10-queue.md)
- **Sticky and speed-aware routing**: a conversation (or `X-Barnraise-Session`) goes back to the member that already has
  its context warm unless that member is more than half loaded; otherwise members are ranked by load, warmth and measured
  speed. [spec 03](docs/specs/03-routing.md)
- **Warm standby**: a second pool replicates the first over mutual TLS and takes over only when the primary is unreachable
  from the standby and from a majority of members; members move back when the primary returns.
  `barnraise standby approve FP --url ...`. [spec 11](docs/specs/11-ha-standby.md)

### Commands

| Command | What |
|---|---|
| `init`, `serve`, `invite` | create the pool, run it, print an invite code (`--own`, `--uses`, `--hours`, `--url`) |
| `join CODE`, `agent` | become a member: choose `--models`/`--all-models`, `--max-concurrent`, `--idle-only [S]`, `--schedule 22:00-07:00` |
| `status`, `members [remove NAME]` | pool health, members, load |
| `pause`, `resume`, `leave` | owner switches; `leave` stops serving at once and removes the machine from the pool |
| `keys [create NAME \| revoke NAME]` | per-person API keys with `--daily-tokens`, `--daily-requests`, `--max-concurrent`, `--keep-local` |
| `app [--port 8745] [--no-open]` | the local web app |
| `shard start MODEL` / `stop` / `status` | optional sharding (members must have joined with `--allow-shard`) |
| `standby approve/revoke/list` | manage a warm standby pool |
| `rotate-cert` | new certificate; the other side needs a new invite |
| `discover` | list pools and agents visible on the LAN (mDNS) |

Use `--home DIR` (or `$BARNRAISE_HOME`) to keep several roles on one computer. The default state dir is `~/.barnraise`
(`pool.db`, `pool.json`, `agent.json`, same layout and schema as the Python version).

### Idle-only

On macOS the agent reads `HIDIdleTime` from `ioreg`: with `--idle-only 300` the machine only serves after 5 minutes
without keyboard or mouse input. On other systems idle time is unknown, so idle-only refuses (it fails closed); use
`--schedule` there. A request already running when you return to the machine is finished, not killed.

## Scheduler

Each request goes to the machine expected to finish it first: measured tokens per second per model, load, whether the
model is already loaded, and recent failures. A machine only gets a model it has memory for (the model file plus the
prompt, which must stay within 80% of free memory). Among the machines that can do it, the smallest one within 20% of the fastest time gets
the request, so big machines stay free for big models; ties go to the idlest, then to one on mains power. Machines that
have not been timed yet get a turn every few requests; a conversation stays on its machine unless that machine is much slower. A
machine can share its cores, memory, graphics and power state to help (`join --no-profile` keeps it private; My machine
shows exactly what is sent). Every answer says why it was placed where it was. See
[spec 13](docs/specs/13-scheduler-v2.md).

Mixed-speed benchmark (three fake machines, 50 / 150 / 500 ms an answer, one answer at a time each, 240 requests,
2 / 4 / 8 parallel clients), v1 (load ratio plus a speed nudge) against v2:

| clients | p50 v1 / v2 | p95 v1 / v2 | requests per second v1 / v2 |
|---|---|---|---|
| 2 | 56 / 58 ms | 505 / 156 ms | 20.4 / 21.1 |
| 4 | 104 / 105 ms | 505 / 305 ms | 26.4 / 25.5 |
| 8 (all machines saturated) | 205 / 204 ms | 1050 / 1051 ms | 26.5 / 26.5 |

The gain is in the tail at light and medium load, where v1 still gave the slowest machine a third of the work; at
saturation every machine has to work and the two behave the same.

## Machine tuner

Each machine has a tuner with three modes, set in My machine (or `barnraise join --tuner off|suggest|auto`):

- **Off**: nothing changes and nothing is reported beyond what older versions reported.
- **Suggest** (the default): the tuner reads what Ollama has loaded and shows advice cards with a "Do it" button (a one-time action) and "Not now" (hidden for 24 hours). It changes nothing by itself.
- **Auto**: the tuner may change only these, and lists each one in "What the tuner did": how many requests run at once (never above the ceiling the owner set), how long a model stays loaded after a request (by an extra call to Ollama's native API, not by changing the request), unloading an idle model that barnraise started when memory is short, and loading a model the pool wants kept ready when there is room.

The tuner never changes Ollama's own settings (`OLLAMA_*`, parallel slots, flash attention, cache type) and never sets the context size or any other option on a request; where one of those would help it shows the command to copy and you run it yourself. It only works with Ollama; a llama.cpp backend reads as Off. The pool owner sees each machine's mode, current limit and spare capacity, never its advice or log.

It fits settings to memory and removes avoidable waiting; it does not make Ollama itself faster.

Release note: the scheduler now also prefers a machine with spare capacity (free slots and memory that a new model would not need) among machines of similar speed. This applies in every mode, uses only what machines already report, and shifts placement slightly. Details: [spec 16](docs/specs/16-machine-tuner.md).

## The pool as one computer

The owner's Pool tab starts with the **Pod card**: the pool's address, how many machines it has, how much memory they
share, which models are on how many machines, and how many requests are waiting. When requests wait more than 10
seconds, or no machine can serve a model that some machine already has, the card makes a **placement suggestion**
("Load qwen3.5:4b on mac-mini?"). The owner answers **Load it** (that machine downloads the model, nothing more) or
**Not now** (hidden for 7 days). The pool never loads a model by itself, and suggestions never appear on member screens.

A machine only takes part if its member agrees. On **My machine** a member sees exactly which hardware facts are
shared (processor cores, processor name, memory, free memory, graphics, mains or battery, free disk space), each with
its own switch, and the setting **Allow the pool to download models here**. That setting is on for machines that join
after this release and off for older configurations; with it off, the machine still counts on the Pod card but is
never suggested a download. Details: [spec 14](docs/specs/14-virtual-pod.md).

## Changes

- Points are on by default. A standby on an older version does not know about points, so after a failover to it
  points are not available (nothing is earned or spent) until the primary is back.
- A machine now needs the model file plus the prompt to stay within 80% of its free memory. Borderline models that the old 120% rule placed are no longer placed.

## Points

A member whose machines serve answers to other people earns **points**, counted by the pool and kept on the member's
one key (link a key with `barnraise keys link ID MEMBER`; a key that is not linked is a guest key and earns nothing).

- **Earn**: per answer, `ceil(tokens x size / 1000)` where size is the model's size in GiB, between 1 and 64. Nothing
  for answers to yourself or your own person, for the owner's machines, for guest keys, for estimated token counts or for
  failed answers. One requester key can earn a member at most 2000 points a day.
- **Priority**: send `X-Barnraise-Priority: 1` (or tick Priority in the app) and a request that has to queue spends 2
  points and gets four turns for each turn of a normal key. It is refunded if the request leaves the queue unserved. The
  maximum queue wait is the same for everyone. The owner's key always has this priority, free.
- **Daily limit**: spend points to raise today's token limit (500 tokens per point, at most twice the key's daily limit).
- **Expiry**: points expire 90 days after the day they were earned, oldest spent first.
- **Owner controls**: `barnraise points list|grant KEY N|on|off`, or the Pool tab. The owner can grant or take back
  points and turn points off.

Points have no cash value, cannot be transferred between people or pools, and belong to one pool. Details:
[spec 15](docs/specs/15-points.md).

## Dashboard

`http://127.0.0.1:8741/` (loopback only; foreign `Host`/`Origin` rejected, JSON-only POST, CSP, no `innerHTML`):
members, status, load, models, usage per key, queue depth, machines seen on the LAN that have not joined.
VT323 font embedded.

## Metrics (Prometheus)

`GET /metrics` on the pool's API port gives Prometheus text: per machine (`member` label) up, serving, in flight,
max concurrent, requests, tokens in and out, failed attempts, measured tokens per second, time-to-first-byte and
request-duration histograms, seconds since last seen; pool-wide queue depth; per key (`key` label, name only) requests
and tokens. No prompt text, key secrets or addresses are ever in a label or value.

It is never anonymous. Use the read-only metrics token (it can read `/metrics` and nothing else, not even chat):

```
barnraise metrics-token        # prints it; stored in <home>/metrics-token, mode 600
```

```yaml
scrape_configs:
  - job_name: barnraise
    scheme: https
    metrics_path: /metrics
    authorization: { type: Bearer, credentials: "bra_metrics_..." }
    tls_config: { insecure_skip_verify: true }   # self-signed; pin by fingerprint with a proxy if you need to
    static_configs: [{ targets: ["pool.example.com:8740"] }]
```

The admin token (`<home>/admin-token`) also works. Counters come from the ledger the pool already keeps, so they
survive restarts; histograms restart at zero. The app's Pool tab shows the same numbers under "Stats per machine".

## Limits

- A model must fit on one member, unless you opt in to sharding (untested against real llama.cpp).
- A self-signed pool certificate: trust is the fingerprint you were given. Compare it by another channel.
- A member dying mid-stream cannot be replayed: the client gets an error event, then a retry is up to the client.
  Failover is invisible only before the first byte.
- Output is not verified. Members are trusted.
- Quotas are per UTC day and checked before each request, so a key can overshoot by one request. A queued job counts
  against its key's `max_concurrent`.
- Idle-only is macOS only (it refuses elsewhere). The standby gives failover, not zero-downtime or split-brain proof.
- `lan_ip()` follows the default route; on a machine with a full-tunnel VPN it can pick the VPN address. Pass explicit
  addresses with `--bind` and `--url` there.
- Chat completions and models only (no embeddings, completions or images yet).

## Develop

```bash
cargo test                                  # unit tests + integration tests (they use ports 8740-8749)
cargo clippy --all-targets -- -D warnings && cargo fmt --check
```

Design specs in [docs/specs](docs/specs). Apache-2.0, see [LICENSE](LICENSE) and [NOTICE](NOTICE)
(VT323 font, SIL OFL 1.1).
