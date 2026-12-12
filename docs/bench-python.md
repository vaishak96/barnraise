# Benchmark: the Python implementation

Measured on one Apple-silicon Mac (macOS, Python 3.14.10 venv, the pool, two agents and the load generator all on this one
machine, loopback only, ports 8740-8749). The machine was busy with unrelated work (load average 12 to 85 across the
sessions), so absolute numbers are noisy; the tables give the **median of three runs** and the runs are listed in the
scratch JSONs the numbers come from. Nothing here is estimated.

## What is measured
- A tiny fake Ollama-like backend (instant answers, 5-word reply) so that only the proxy cost shows, and a real local
  Ollama running `qwen3.5:4b` with `max_tokens: 4` (n = 40 requests per mode).
- Added latency = time to first byte through the pool minus time to first byte straight to the backend, paired per request
  (new HTTP connection per request on both sides; p50 and p95 of the differences or of the two columns as labelled).
- RSS from `ps` while idle and the peak during load; throughput with 8 client threads (fake backend only); readiness =
  time from starting the pool until both members report accepting; failover = kill one agent with SIGKILL and send
  20 requests.

## Results (fake backend, n = 300 per mode, median of 3 runs)
| | non-stream | stream |
|---|---|---|
| Direct to backend, TTFB p50 | 0.62 ms | 0.52 ms |
| Through pool, TTFB p50 | 4.75 ms | 4.11 ms |
| Through pool, TTFB p95 | 6.38 ms | 5.21 ms |
| Added latency (paired median) | 4.07 ms | 3.52 ms |
| Added latency, p95 difference | 5.32 ms | 4.14 ms |

| | |
|---|---|
| RSS idle: pool / agent | 29.3 MB / 28.3 MB |
| RSS peak under load: pool | 33.9 MB |
| Readiness | 0.38 s |
| Throughput through pool (8 threads) | 621 req/s (direct: 3737 req/s) |
| Failover after killing one member | 20 of 20 succeeded |
| Install footprint | 55.8 MB venv (interpreter 3.14 plus dependencies); needs Python on every machine |

## Results (real Ollama, qwen3.5:4b, n = 40, one run)
| | non-stream | stream (TTFB) |
|---|---|---|
| Direct p50 / p95 | 113.6 / 156.9 ms | 50.3 / 68.5 ms |
| Through pool p50 / p95 | 122.6 / 170.2 ms | 86.7 / 115.9 ms |
| Added, paired median | 9.1 ms | 36.5 ms |
| Failover | 20 of 20 (1 request needed a retry, `X-Barnraise-Attempts: 2`) | |
RSS pool / agents: 29.9 MB / 28.9 MB; ready in 0.38 s.

## Caveats
- A request to a real model takes 100 ms or more even for 4 tokens; the proxy adds a few percent. On a longer answer
  the model dominates completely.
- One run on a noisy machine: treat differences of a few milliseconds as indistinguishable.
- The stream added-latency figure includes this implementation's SSE handling on the Python side.
