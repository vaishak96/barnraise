# 09 Optional sharding (llama.cpp RPC)

**Default: no sharding.** Request pooling gives N machines N parallel requests, and each member must hold the whole model.
Sharding splits *one* model across several machines so a model larger than any one of them can run. It is slower, more
fragile and exposes more to members, so it is opt-in at both ends.

## Pooling versus sharding, in plain words
- Pooling: your request goes to one machine, which answers it. Ten machines, ten requests at once. The model must fit on
  one machine.
- Sharding: one request uses several machines together, each holding a slice of the model's layers. Every token crosses
  the network between them, so it needs a fast wired link (LAN only; Wi-Fi will crawl) and any machine leaving stops it.

## How it works
1. A member opts in: `barnraise join ... --allow-shard [--shard-mem MB] [--rpc-bin PATH | --rpc-port N]`.
2. The pool owner starts it: `barnraise shard start MODEL.gguf [--members a,b] [--name ALIAS] [--need-mb N]`.
   Members are chosen by free memory when not named.
3. Each agent starts llama.cpp's `rpc-server` bound to **loopback only** (checked: it refuses to start if the port is
   reachable on any non-loopback address) and exposes a byte pipe `POST /barnraise/shard/rpc` over the existing mutual-TLS
   link. The pool opens a loopback listener per member and runs `llama-server --rpc` against them.
4. Requests for the alias go to the shard. If any member becomes unavailable (paused, idle-only, left, down) the shard
   stops and requests fail with a clear 503. **There is no fallback to a different model or machine.**
5. `shard stop` releases everyone. The dashboard and app show the group.

## Rules
- Off unless the member passed `--allow-shard`; pausing or leaving removes the machine from a shard at once.
- Shard control needs the pool's admin token on top of the loopback check; a web page cannot start one.
- `keep-local` requests use a shard only when every member is the owner's (`all_own`).
- The RPC protocol is unauthenticated and trusts the peer, which is why it only ever travels inside the pinned TLS link.

## Status of verification
llama.cpp is not installed on the development machine, so the real `rpc-server` path was **not run**. Tests use fake RPC
echo servers and a fake `llama-server` to prove the plumbing: loopback-only binding, the byte pipe, start/stop, failure
and the no-fallback rule. A real model over real RPC, and its speed, are unmeasured.
