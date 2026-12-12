# Benchmark: the Rust implementation, side by side with Python

Same machine, same harness (`bench.py`), same fake backend and the same real Ollama (`qwen3.5:4b`, `max_tokens: 4`) as
[bench-python.md](bench-python.md). One Apple-silicon Mac, everything on loopback, ports 8740-8749, load average 12 to
85 from unrelated work. Fake-backend rows are the **median of 3 runs of n = 300**; real-Ollama rows are one run of
n = 40. Nothing is estimated.

## What the Rust columns mean
- **Rust, plain**: `serve --plain-http-loopback --rate-limit 0`; the client talks plain HTTP to the pool; the pool talks to
  agents over mutual TLS h2 (`join --listen`). This isolates the proxy from TLS on the client leg and matches how the
  Python version was measured.
- **Rust, secure (default design)**: TLS 1.3 on the client leg (a fresh connection per request, as in the plain runs) and
  agents in tunnel mode (they dial out; no open port on the member). Python's `ssl` is the load generator here.

## Fake backend (proxy cost only)
| | Python | Rust, plain | Rust, secure |
|---|---|---|---|
| Direct TTFB p50, non-stream | 0.62 ms | 0.34 ms | 0.65 ms |
| **Pool TTFB p50**, non-stream | 4.75 ms | 0.85 ms | 6.36 ms |
| **Pool TTFB p95**, non-stream | 6.38 ms | 1.39 ms | 9.09 ms |
| **Added latency p50** (paired), non-stream | 4.07 ms | 0.50 ms | 5.74 ms |
| Added latency, p95 difference, non-stream | 5.32 ms | 0.88 ms | 7.94 ms |
| Pool TTFB p50, stream | 4.11 ms | 0.95 ms | 6.68 ms |
| Pool TTFB p95, stream | 5.21 ms | 1.26 ms | 9.26 ms |
| Added latency p50 (paired), stream | 3.52 ms | 0.61 ms | 6.06 ms |
| **RSS idle**: pool / agent | 29.3 / 28.3 MB | 12.0 / 10.3 MB | 12.2 / 10.4 MB |
| RSS peak under load: pool | 33.9 MB | 13.1 MB | 13.3 MB |
| Readiness (both members accepting) | 0.38 s | 0.09 s | 0.35 s |
| Throughput through pool, 8 threads | 621 req/s | 2695 req/s | 474 req/s |
| Failover (kill one member, 20 requests) | 20/20 | 20/20 | 20/20 |
| **Size on disk** | 55.8 MB venv + Python | **6.0 MB** single binary (6,017,200 bytes) | same binary |

### Why "secure" is slower here, and what is not measured
The secure column is dominated by the **load generator**, not the pool. Python's `ssl` makes a new TLS 1.3 handshake for
each request (and the throughput row inherits that). With a connection reused (Python `http.client`, `--keepalive`) the
secure pool still showed 9.3 ms p50, so I also measured with `curl` on one reused connection: **0.80 ms p50 and 1.44 ms p95
(n = 200)** through the secure pool (tunnel agent, TLS 1.3). That comparison is across different clients and was not paired
with a direct-to-backend `curl`, so no "added latency" is claimed for it. Under reused connections the same Python harness
reached 4500 req/s through the secure pool with 8 threads (800 of 800 ok), i.e. TLS did not cap throughput; the Python
client's TLS did. The honest summary: the Rust pool adds well under a millisecond on a warm connection; a new TLS handshake per request costs several
milliseconds, mostly client side. A client that reuses connections (any OpenAI SDK does) avoids it.

The secure failover run never needed a retry (`X-Barnraise-Attempts: 1`): the dropped tunnel is noticed at once, so the dead
member is already out of the candidate list. In plain mode the first request after the kill was retried (`attempts: 2`)
and still succeeded.

## Real Ollama (qwen3.5:4b, n = 40, one run each)
| | Python | Rust, plain | Rust, secure |
|---|---|---|---|
| Direct p50, non-stream | 113.6 ms | 126.7 ms | 118.4 ms |
| Through pool p50 / p95, non-stream | 122.6 / 170.2 ms | 135.2 / 193.4 ms | 145.3 / 262.6 ms |
| Added, paired median, non-stream | 9.1 ms | 3.8 ms | 22.6 ms |
| Direct TTFB p50, stream | 50.3 ms | 60.6 ms | 44.9 ms |
| Through pool TTFB p50 / p95, stream | 86.7 / 115.9 ms | 70.8 / 181.1 ms | 63.7 / 97.9 ms |
| Added, paired median, stream | 36.5 ms | 5.9 ms | 15.3 ms |
| Failover | 20/20 | 20/20 | 20/20 |
| RSS pool / agents | 29.9 / 28.9 MB | 9.7 / 8.4 MB | 12.5 / 10.9 MB |
One run on a busy machine: the direct column itself moves by 10 ms between runs, so the "added" figures here are an
indication, not a ranking. The real-model result is the plain one: **the pool adds milliseconds to a request that takes
about a hundred (and seconds for a long answer)**. Choosing Rust does not make answers faster; it makes the install one
6 MB file and cuts memory to a third.

## Sticky routing on a real model
Two real Ollama servers (the machine's own on :11434 and a second `ollama serve` on :8746, same `qwen3.5:4b`), each behind its
own agent, secure pool, 8 conversations. Each conversation has a unique ~1,500-token system prompt, one short first turn, and
then a second turn. The second turn is sent (a) through the pool, which routes it back to the member that has the prefix warm,
and (b) straight to the other member's backend, where nothing is cached. Time to first byte of the second turn:

| | p50 | mean |
|---|---|---|
| Sticky (through the pool, warm member) | **163 ms** | 165 ms |
| The other member (cold prefix) | **1220 ms** | 1221 ms |
| Paired gain, median | **about 1.04 s** | |

The pool kept every conversation on the same member (8 of 8). Caveats: the cold path was sent directly, without the pool
hop (about 1 ms); the gain depends on prompt length (it is the prefill the cache avoids) and is small for short prompts; and
two agents sharing one Ollama would show no gain at all, since they would share its cache.

**This measurement found a bug, fixed in this commit set.** The first run showed sticky routing doing the opposite: every
second turn went to the *other* member. The pool used the member's last reported in-flight count, which is up to 3 s old and
still included the finished first turn, so a member with `max-concurrent 2` looked half loaded (0.5, not under the 0.5
threshold) and stickiness was skipped. A finished request now also clears that stale count. The unit-test harness polls
synchronously, so it had not caught this; there is no automated regression test for it yet.

## Binary size
`cargo build --release` (LTO, `opt-level = "s"`, stripped): **6,017,200 bytes** with the local web app, QR code, TLS and mDNS.
