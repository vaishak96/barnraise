# 01 Architecture

**Decision: one pool process plus one agent process per machine** (not symmetric nodes).

- **Agent** (member): a small HTTP server in front of the local backend (Ollama or llama.cpp `llama-server`, which stay on
  127.0.0.1). It enforces the owner's rules and serves whole requests. It knows nothing about other members.
- **Pool** (coordinator): one process, run by whoever owns the endpoint. It holds the member list, API keys, router and
  usage ledger (SQLite), and exposes `/v1/chat/completions` and `/v1/models`. A dashboard runs on a second port, loopback only.
- Same Python package, same CLI: `barnraise serve` (pool), `barnraise agent` (member).

Why not symmetric nodes: gossip, leader election and replicated keys/ledger are the hard part of P2P and buy nothing at
5 to 20 machines. A coordinator is one place for keys, quotas and the ledger, and failure is simple to explain ("the pool
host is down"). The pool host can run an agent too, so its own machine is also a member.

Not in v0.1: pool high availability, model sharding, and TLS (use a VPN, see spec 02).

```
 client (curl, openai SDK)  --Bearer api-key-->  POOL  --Bearer agent-token-->  AGENT --> Ollama / llama-server
                                                  |  ^                           |
                                       sqlite: members, keys, ledger     mDNS announce, owner rules
```

Data stored under `$BARNRAISE_HOME` (default `~/.barnraise`, mode 700): `pool.db` (members, hashed keys, invites,
ledger), `agent.json` (agent token, owner rules). Files are 600.
