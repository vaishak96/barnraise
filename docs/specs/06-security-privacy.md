# 06 Security and privacy

## What members can see (said plainly in README and dashboard)
**A member machine reads every prompt it serves and every answer it produces.** Barnraise does not and cannot hide
that: the model runs there. Do not send secrets, client data or anything private to a pool unless every member is
someone you would hand that to.

## Threat model
Trusted: the pool owner, and everyone you invite. A **malicious member** can: read prompts, return wrong or poisoned
answers, log everything, drop requests, or claim to have models it does not. The pool cannot verify output. A **malicious
client key** can burn quota up to its limits. Out of scope in v0.1: confidential computing, verifiable inference, TLS on
the wire (use Tailscale/WireGuard off the LAN; on a LAN anyone on the same switch can sniff plain HTTP), DoS, a hostile pool owner.

## Controls
- **Keep local**: key flag or `X-Barnraise-Keep-Local: 1` header routes only to members flagged `own` (your machines).
  If none qualifies the request fails; it never falls back to others.
- **Token on every hop**: client to pool (API key), pool to agent (agent token), agent to pool (agent token for leave),
  registration (invite secret). All compared in constant time. No unauthenticated route returns data; `/v1/models` also needs a key.
- **No open proxy by default**: the pool binds 127.0.0.1. `--bind lan` binds this machine's LAN interface address only;
  `0.0.0.0` must be typed explicitly and prints a warning. Agents default to loopback or the LAN address, never 0.0.0.0.
- Backends (Ollama, llama-server) stay on 127.0.0.1; the agent is the only door.
- **Dashboard**: 127.0.0.1 only; rejects foreign `Host` and `Origin`; mutations are JSON POST only; body cap; strict CSP;
  rendered with `textContent` (no HTML injection from member names or models).
- Secrets: invite secrets and API keys are stored hashed. Agent tokens are stored in plaintext in `pool.db` and `agent.json`
  (the pool must present them), mode 600.
- Invites are single-use by default and expire.
- Model names, member names and URLs from members are treated as untrusted input (length-limited, never executed).

## Update: transport, internet joining and the local app
The v0.1 text above said TLS was out of scope. It is now in scope and on by default; read these together with
[07 TLS and tunnel](07-tls-tunnel.md), [08 threat model](08-threat-model.md) and [12 local app](12-app.md).

- Every hop is TLS 1.3 with the peer's certificate fingerprint pinned (from the invite). No public CA is involved.
- The pool API refuses plain HTTP off loopback. `--plain-http-loopback` exists for tests and is refused on any other bind.
- Invites expire (default 1 hour), are single-use by default, and carry the pool's fingerprint. Re-pinning a member to a
  new certificate needs a fresh invite.
- Keep-local never falls back, idle-only fails closed, and the ledger and queue log store counts, never prompt text.
- The sharding feature widens what a member sees (activations, not only prompts); it is off unless the owner passes
  `--allow-shard` and the pool owner starts a shard by hand. See spec 09.
- The local app binds loopback, checks Host and Origin, requires a CSRF token on every state change, shows secrets once
  and never logs them.
