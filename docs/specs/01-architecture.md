# 01 Architecture

**Decision: one pool process plus one agent process per machine** (not symmetric nodes).

- **Agent** (member): a small server in front of the local backend (Ollama or llama.cpp `llama-server`, which stay on
  127.0.0.1). It enforces the owner's rules and serves whole requests. It knows nothing about other members.
- **Pool** (coordinator): one process, run by whoever owns the endpoint. It holds the member list, API keys, router, job
  queue and usage ledger (SQLite), and exposes `/v1/chat/completions` and `/v1/models`. A dashboard runs on a second
  port, loopback only. An optional **standby** pool (spec 11) replicates it.
- One binary, one CLI: `barnraise serve` (pool), `barnraise agent` (member), `barnraise app` (local web UI that runs
  either, spec 12).

Why not symmetric nodes: gossip, leader election and replicated keys/ledger are the hard part of P2P and buy nothing at
5 to 20 machines. A coordinator is one place for keys, quotas and the ledger, and failure is simple to explain ("the pool
host is down"). The pool host can run an agent too, so its own machine is also a member.

```
 client --Bearer api-key--> POOL (HTTPS, TLS 1.3) <==== h2 over mutual TLS ====> AGENT --> Ollama / llama-server
                             |  queue, sticky + speed routing            (127.0.0.1 only)
                  sqlite: members, hashed keys, ledger                   mDNS announce (LAN), owner rules
```

## Links between pool and member (spec 07)
Every hop is TLS 1.3 with both sides pinning the other's certificate fingerprint. Two shapes:

- **tunnel** (default): the agent dials out to the pool and the pool sends requests back over that connection (HTTP/2,
  roles reversed). The member opens no port; this is what makes joining over the internet practical.
- **listen**: the pool dials the agent. Use it on a trusted LAN.

## What is where
| Part | Where | Spec |
|---|---|---|
| TLS, pinning, tunnel | `tls.rs`, `serve.rs`, `link.rs` | 07 |
| Hardening (rate limit, caps, timeouts) | `guard.rs`, `serve.rs` | 07, 08 |
| Routing, sticky, speed | `pool.rs`, `affinity.rs` | 03 |
| Queue | `queue.rs` | 10 |
| Warm standby | `standby.rs` | 11 |
| Optional sharding | `shard.rs` | 09 |
| Local web app | `app.rs`, `app.html`, `app.css`, `app.js` | 12 |

Not here: confidential computing, verifiable inference, fine-tuning. A model must fit on one member unless the owner
opts in to sharding (spec 09).

Data stored under `$BARNRAISE_HOME` (default `~/.barnraise`, mode 700): `pool.db` (members, hashed keys, invites,
ledger), `pool-cert.pem` and key, `agent.json`, `agent-cert.pem` and key. Files are 600.
