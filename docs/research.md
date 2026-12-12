# Research: what exists, and the gap

Stars and push dates were read from the GitHub API on 2026-12-12. Claims about behaviour come from each
project's own README or docs (linked); where I could not open a page, the row says "from memory".

## Landscape

| Project | Shard or request routing | Discovery | How members join | Trust / privacy model | OpenAI API | Maturity (stars) |
|---|---|---|---|---|---|---|
| [exo](https://github.com/exo-explore/exo) | Shards one model across devices (tensor/pipeline parallel, RDMA over Thunderbolt 5) | Automatic, zero config | Start exo on each device | No trust model described; every device sees activations of the sharded model | Chat Completions, Claude Messages, Responses, Ollama | Active, 48.8k stars, Apache-2.0 |
| [Petals](https://github.com/bigscience-workshop/petals) | Shards transformer blocks over a public swarm (BitTorrent style) | DHT (hivemind) | Run a server, it joins the public swarm | Explicitly public: peers can see your inputs. Private swarms possible | Own client API, not OpenAI | Dormant (last push 2024-09), 10.8k stars, MIT |
| [GPUStack](https://github.com/gpustack/gpustack) | Cluster manager; schedules whole models or vLLM/SGLang multi-node | Central server, workers register with a token | Install worker, give it server URL and token. Workers are Linux + NVIDIA oriented, macOS not supported as worker | Admin owns everything; users, API keys, metering built in | Yes | Active, 6.2k stars, Apache-2.0 |
| [llama.cpp RPC](https://github.com/ggml-org/llama.cpp/tree/master/tools/rpc) | Shards layers over `rpc-server` backends | None, you list `--rpc host:port` | Run `rpc-server` | README warns it is insecure and must not be exposed to open networks; no auth | Via `llama-server` on the head node | Experimental part of 138.9k-star project, MIT |
| [distributed-llama](https://github.com/b4rtaz/distributed-llama) | Tensor-splits one model over 2^n nodes | None, root node is given worker addresses | Run worker, pass its `ip:port` to root | LAN, no auth, trusted cluster | Basic API server | 3.2k stars, MIT |
| [LocalAI](https://github.com/mudler/LocalAI) P2P / federation ([docs](https://localai.io/features/distribute/)) | Both: federated mode routes whole requests to instances, worker mode shards via llama.cpp RPC (from memory of docs) | libp2p, shared token (rendezvous) | Same token on every node | Anyone with the token joins; no per-member controls | Yes | Active, 50.8k stars, MIT |
| [Olla](https://github.com/thushan/olla) | Request routing, priority + failover, sticky sessions | Static config of endpoints | Operator lists endpoints in YAML | One operator owns all backends; it is an ops proxy | Yes, plus Anthropic | Active, 352 stars, Apache-2.0 |
| Small Ollama balancers ([ollama_load_balancer](https://github.com/BigBIueWhale/ollama_load_balancer) 23 stars, [SOLLOL](https://github.com/B-A-M-N/SOLLOL) 6, [claude-ollama-load-balancer](https://github.com/mitchsurp/claude-ollama-load-balancer) 1, many at 0) | Request routing | Static list | Operator edits config | Single owner | Mostly Ollama API | Hobby |
| [LiteLLM](https://github.com/BerriAI/litellm) Router | Request routing across deployments (latency, usage, least-busy strategies), retries, fallbacks | Static config / DB | Admin adds models | Admin gateway with virtual keys, budgets | Yes, the reference gateway | Very active, 65k stars |
| [Ray Serve LLM](https://docs.ray.io/en/latest/serve/llm/index.html) and [vLLM multi-node](https://docs.vllm.ai/en/latest/serving/parallelism_scaling.html) | Tensor/pipeline parallel over a Ray cluster, plus data-parallel replicas | Ray head address | `ray start --address=head` | Single tenant datacentre cluster, shared network, fast interconnect assumed | Yes | Mature (44.5k and 98.7k stars), needs homogeneous GPUs |
| [Potluck](https://github.com/newtorob/potluck-ai) (newtorob) | Shards via llama.cpp RPC, pinned engine | LAN 6-digit PIN pairing | `potluck pair <PIN>` | Idle-only worker mode, authenticated RPC, written threat model | OpenAI, Anthropic | New, 2 stars, MIT |
| [PotluckLLM](https://github.com/jtxmp/potluckllm) (jtxmp) | One provider to many consumers over Hyperswarm | HyperDHT | Public key allowlist in a team file | Providers see prompts, says so | Yes (local port) | New, 0 stars, Node |

The "potluck" name is already used by two projects, which is why this project is called barnraise.

### Notes per project

- **exo** solves a different problem: running a model that does not fit on one machine, with fast links. Over home Wi-Fi
  and mixed hardware, sharding is slow (every token crosses the network) and one slow or sleeping device stalls the model.
  It has no owner controls, quotas or invited-member concept.
- **Petals** treats privacy as out of scope on the public swarm and its maintenance has stopped.
- **GPUStack** is the closest to "members with keys and metering" but is an admin-run GPU cluster (Linux/NVIDIA
  workers), not machines whose owners keep control of when they share.
- **llama.cpp RPC / distributed-llama** are sharding primitives for a trusted LAN with no auth.
- **LocalAI federation** is the nearest feature match (whole-request federation over P2P). The shared token is the only
  access control: no per-member keys, quotas, idle-only, allowlists or ledger.
- **Olla, LiteLLM and the small Ollama balancers** do request routing, health checks and failover well, but
  every backend belongs to one operator who writes the config. There is no join flow, no invite, no
  per-owner controls, and no notion that a backend might belong to someone else.
- **Ray/vLLM** assume one tenant, one datacentre network.
- **Potluck (newtorob)** is the closest in spirit (PIN pairing, idle-only, threat model) but shards, so it needs a
  fast network and compatible engine builds, and it does not do pooled keys, quotas or request failover.
- **PotluckLLM (jtxmp)** is one-to-many sharing (consumers use one provider), not a pool of providers.

## The gap (confirmed, with one correction)

Expected: zero-config request pooling across mixed home and office machines, with owner controls, fair-share quotas
and honest privacy.

Evidence: the request routers (Olla, LiteLLM, balancers) are operator-centric and static; the zero-config projects (exo,
Petals, distributed-llama, Potluck) all shard; the P2P request pooler (LocalAI federation) has a shared secret and nothing
else. Nobody combines (a) automatic LAN discovery, (b) invite-based joining of machines that belong to different
people, (c) each owner's own switches (idle-only, concurrency cap, model allowlist, instant leave), (d) per-key quotas
with a usage ledger, and (e) a plain statement of what members can read.

Correction: "no one does idle-only or threat models" is false: Potluck does both for sharded pools. The gap is specifically
request-level pooling with those properties. Also, request pooling cannot run a model bigger than the biggest single machine;
that is the honest trade, and the README says so.

## Technical background used by the design

### LAN discovery (mDNS / DNS-SD)
Services announce `_name._tcp.local.` over multicast UDP 5353 (RFC 6762/6763), with TXT records for metadata.
macOS has it built in (Bonjour); Linux uses Avahi; Windows 10+ has a resolver. Python's stdlib has no mDNS browser, so the
one dependency is [`zeroconf`](https://github.com/python-zeroconf/python-zeroconf) (pure Python, LGPL-2.1+), optional via
`pip install barnraise[mdns]`. mDNS does not cross subnets or VPNs (Tailscale does not forward multicast), so it is a
convenience for the LAN only. Announcements contain no secrets: a name and a port.

### Invited members off the LAN
Options: (1) the user's own Tailscale tailnet / WireGuard, (2) a relay run by this project, (3) NAT hole punching (DHT,
as PotluckLLM does).
v0.1 picks **bring your own Tailscale** (or any VPN/WireGuard): the pool and agents only need to reach each other by IP.
Reasons: Tailscale already provides identity, encryption and NAT traversal and lets you share a single machine
with someone outside your tailnet ([node sharing](https://tailscale.com/kb/1084/sharing)); a relay would be
infrastructure we must run, secure and pay for, and it would see all prompts; HTTP over a WireGuard tunnel is
already encrypted, so v0.1 needs no TLS. The pool binds to the tailnet IP when told to. Cost: the invited member must
install Tailscale.

### Ollama API
- `GET /api/tags`: installed models. `GET /api/ps`: models loaded in memory (with `expires_at`), used as a "warm" signal.
- `POST /v1/chat/completions`: OpenAI-compatible, streaming as SSE `data: {...}` lines ending `data: [DONE]`;
  `stream_options.include_usage` yields a final usage chunk. `GET /v1/models` lists models.
- Reasoning models: `reasoning_effort: "none"` (OpenAI form) or `think: false` turns thinking off. See the
  [OpenAI compatibility doc](https://docs.ollama.com/api/openai-compatibility) and [API reference](https://docs.ollama.com/api).
- Ollama has no built-in auth; it should stay on loopback behind the agent.

### llama.cpp server
[`llama-server`](https://github.com/ggml-org/llama.cpp/tree/master/tools/server): `GET /health` (200 when ready, 503
loading), `GET /v1/models`, `POST /v1/chat/completions` (streaming SSE), `GET /props`, optional `GET /slots`
(per-slot busy state), optional `--api-key`. One model per process, so "loaded" is always true and load is just
in-flight count.

### Pool behaviours borrowed from the routers
Health checks with a short quarantine after failures (Olla circuit breaker idea), retry on the next backend only
before any byte reaches the client, least-busy preference, warm-model preference.
