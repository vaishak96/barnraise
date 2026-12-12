# barnraise (Rust)

Pool the computers on your network, plus friends you invite, into **one OpenAI-compatible LLM endpoint**.
One static binary, no Python, no runtime.

Each machine keeps running Ollama or a llama.cpp server. barnraise sends each whole request to the best available
machine that has the model you asked for, with health checks, failover and streaming. Point any OpenAI client at the pool.

```
your tools --(API key)--> POOL --(agent token)--> member agent --> Ollama / llama-server (localhost only)
```

## Trust and privacy (read this first)

**Every member machine can read the prompts it serves and the answers it produces.** The model runs on their computer.
barnraise cannot hide that. A malicious member can also log your prompts, return wrong or poisoned answers, or lie
about which model it runs. Nothing verifies output.

So: **only pool with people you trust** like a housemate, a colleague or your own machines. Do not send secrets,
client data or anything private to a pool whose members you would not hand that to.

What barnraise does to limit the damage:

- **Keep local**: a key flag (`keys create NAME --keep-local`) or header `X-Barnraise-Keep-Local: 1` routes only to
  machines you marked as yours (`invite --own`). No fallback to others: it fails instead.
- A token is required on every hop; there is no open proxy. The pool binds `127.0.0.1` unless you say otherwise
  (`--bind lan` binds this machine's LAN address, never `0.0.0.0` unless you type it).
- Each owner keeps the switches on their own machine: idle-only, schedule, max concurrent, model allowlist, instant leave.
- API keys are stored hashed. The ledger stores token counts, never prompt text.
- Traffic is plain HTTP. On a LAN, someone on the same network can read it. Off the LAN, use Tailscale/WireGuard.

Threat model and details: [docs/specs/06-security-privacy.md](docs/specs/06-security-privacy.md).

## What it is and is not

- It **is** request-level pooling: N machines serve N requests at once, a dead one is routed around, a busy one is
  skipped, and each owner controls their own machine.
- It is **not** model sharding. **A model must fit on one member.** To run one huge model across several machines,
  use [exo](https://github.com/exo-explore/exo) (fast links, Apple devices) or
  [Petals](https://github.com/bigscience-workshop/petals) / llama.cpp RPC. Sharding is slower over Wi-Fi and every
  device sees activations; this project trades model size for simplicity and per-owner control.
- Why not just a load balancer? Olla, LiteLLM and friends assume one operator who edits a config. barnraise adds invite
  joining, LAN discovery, per-owner controls, per-key quotas and a ledger. See [docs/research.md](docs/research.md).

This is a Rust port of the [Python implementation](https://github.com/vaishak96/barnraise): same commands, flags,
ports, headers and on-disk state. The reasons to pick it are the single-binary install and a smaller memory footprint.
It is **not** meaningfully faster for real use, because the model dominates latency.
Measurements: [docs/bench-python.md](docs/bench-python.md), [docs/bench-rust.md](docs/bench-rust.md).

## Install

From source (Rust 1.88 or newer):

```bash
cargo install --path .            # puts `barnraise` in ~/.cargo/bin
cargo install --path . --no-default-features   # without mDNS LAN discovery
```

Or just build it: `cargo build --release` gives `target/release/barnraise`, a single file you can copy to each machine.
You also need Ollama (or `llama-server`) on every member.

## Quickstart (one pool host, two machines)

Nothing leaves localhost until you say so.

```bash
# on the pool host
barnraise init --name home
barnraise keys create me --daily-tokens 200000        # prints your API key once
barnraise serve --bind lan                            # http://<lan-ip>:8740/v1 ; dashboard on 127.0.0.1:8741
barnraise invite --own --url http://<lan-ip>:8740     # prints br1_... ; --own = one of YOUR machines

# on each member (the host can be a member too, in another terminal with another --home)
barnraise join br1_... --models qwen3.5:4b --max-concurrent 1 --idle-only
barnraise agent                                       # shares, announces itself via mDNS, registers with the pool

# use it
curl http://<lan-ip>:8740/v1/chat/completions -H "Authorization: Bearer br-..." -H 'Content-Type: application/json' \
  -d '{"model":"qwen3.5:4b","messages":[{"role":"user","content":"hello"}]}'
```

Any OpenAI client works: `OpenAI(base_url="http://<lan-ip>:8740/v1", api_key="br-...")`. Responses carry
`X-Barnraise-Member` (who served it) and `X-Barnraise-Attempts` (more than 1 means failover happened).

Reasoning models such as qwen3.5 need thinking turned off for short answers: send `"reasoning_effort": "none"`
(Ollama also accepts `think: false`). barnraise passes request fields through untouched.

### Commands

| Command | What |
|---|---|
| `init`, `serve`, `invite` | create the pool, run it, print an invite code (`--own`, `--uses`, `--hours`, `--url`) |
| `join CODE`, `agent` | become a member: choose `--models`/`--all-models`, `--max-concurrent`, `--idle-only [S]`, `--schedule 22:00-07:00` |
| `status`, `members [remove NAME]` | pool health, members, load |
| `pause`, `resume`, `leave` | owner switches; `leave` stops serving at once and removes the machine from the pool |
| `keys [create NAME \| revoke NAME]` | per-person API keys with `--daily-tokens`, `--daily-requests`, `--max-concurrent`, `--keep-local` |
| `discover` | list pools and agents visible on the LAN (mDNS) |

Use `--home DIR` (or `$BARNRAISE_HOME`) to keep several roles on one computer. The default state dir is `~/.barnraise`
(`pool.db`, `pool.json`, `agent.json`, same layout and schema as the Python version).

### Idle-only

On macOS the agent reads `HIDIdleTime` from `ioreg`: with `--idle-only 300` the machine only serves after 5 minutes
without keyboard or mouse input. On other systems idle time is unknown, so idle-only refuses (it fails closed); use
`--schedule` there. A request already running when you return to the machine is finished, not killed.

## Inviting people off your LAN (bring your own Tailscale)

There is no relay. Put the pool and the members on a [Tailscale](https://tailscale.com) tailnet (or any
WireGuard setup); barnraise only needs them to reach each other by IP, and the tunnel provides encryption and NAT
traversal.

1. Pool owner: `barnraise serve --bind <your-tailscale-ip>` and
   `barnraise invite --url http://<your-tailscale-ip>:8740`. Send the code to your friend by a private channel.
2. Friend: install Tailscale, be shared into your tailnet (or share their machine to you), then
   `barnraise join CODE --models ... --host <their-tailscale-ip>` and `barnraise agent`.
   If the agent's address is not what the pool should dial, add `--advertise http://<ip>:8742`.
3. mDNS does not cross Tailscale, so the invite carries the URL.

## Dashboard

`http://127.0.0.1:8741/` (loopback only; foreign `Host`/`Origin` rejected, JSON-only POST, CSP, no `innerHTML`):
members, status, load, models, usage per key, machines seen on the LAN that have not joined.
The page is byte-identical to the Python version's, VT323 font embedded.

## Limits

- A model must fit on one member; no sharding.
- Plain HTTP between hops (use a VPN off the LAN). No TLS.
- A member dying mid-stream cannot be replayed: the client gets an error event, then a retry is up to the client.
  Failover is invisible only before the first byte.
- Output is not verified. Members are trusted.
- Quotas are per UTC day and checked before each request, so a key can overshoot by one request.
- Idle-only is macOS only. The pool is one process: no high availability.
- Chat completions and models only (no embeddings, completions or images yet).

## Develop

```bash
cargo test                                  # unit tests + integration tests (they use ports 8740-8749)
cargo clippy --all-targets -- -D warnings && cargo fmt --check
```

Design specs in [docs/specs](docs/specs). Apache-2.0, see [LICENSE](LICENSE) and [NOTICE](NOTICE)
(VT323 font, SIL OFL 1.1).
