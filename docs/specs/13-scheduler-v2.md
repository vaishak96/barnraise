# 13. Scheduler v2: machine profiles and expected time to finish

## Goal

Use every machine's idle capacity, and send each request to the machine that will finish it first. Spec 03 ranked machines by load; v2 ranks by expected time to finish and keeps load, warmth, errors and conversation affinity inside that one number.

## Signals

Static, optional, shared by the machine's owner (`profile` in `/barnraise/info`; `--no-profile` or the app's checkbox turns it off; My machine lists exactly what is sent):

| field | source |
|---|---|
| processor cores | `available_parallelism` |
| memory | macOS `sysctl hw.memsize`, Linux `/proc/meminfo` |
| graphics, graphics memory | macOS Apple Silicon: brand string, `unified_memory = true`; Linux: `nvidia-smi` if present, else none |
| free memory | macOS `vm_stat` (free + inactive + speculative pages), Linux `MemAvailable`, graphics memory free from `nvidia-smi` (re-read at most every 30 s) |
| mains or battery, charge | macOS `pmset -g batt`; Linux `/sys/class/power_supply` (re-read at most every 30 s) |

No new crate: subprocesses and files only. Anything unreadable is absent, never guessed.

Model sizes: the agent also reports the size of each shared model file (`model_bytes` in `/barnraise/info`; Ollama `/api/tags` `size`, llama-server `/v1/models` `meta.size`). A backend that does not say leaves the size unknown.

Live, measured by the pool from real requests:

- tokens per second **per model per machine**, an EWMA (0.7 old, 0.3 new) with the number of answers behind it; an answer shorter than 50 ms counts as 50 ms; answers under 8 tokens are ignored;
- time to first byte (streamed requests), in flight, idle status (the member's own `idle_only` rules still decide `accepting`);
- failed attempts: `err_rate`, +0.2 on a failure, x0.8 on a success.

## Expected time

```
t = ttfb + out_tokens / tps * (1 + 0.5 * in_flight)  [+ 5 s if the model is not loaded]
t *= 1 + 5 * err_rate
```

`out_tokens` is the request's `max_tokens` (clamped to 16..1000), else 200. A machine without a measurement for this model uses the median speed of the measured ones (20 t/s if none are measured), so it is neither favoured nor shut out.

## Choosing

1. **Can do it.** A machine can run a request if the model fits its memory with 20 % headroom: `model file size + KV(context) <= 0.8 x` free memory, KV being 0.125 MiB (131,072 bytes) per context token (spec 14 uses the model's real shape when known). This replaces the earlier `x 1.2` rule and is slightly stricter (125 % instead of 120 %) (free graphics memory if the machine has a discrete GPU, else available RAM; for a model that is already loaded, total memory, since its weights are already counted as used). Context tokens are the prompt (bytes / 4) plus `max_tokens`. If the size or the profile is unknown, the machine is assumed able: the pool never guesses a machine out. A machine that cannot do it is never used for that request; if no machine can, the answer is the same 404 as for an unshared model.
2. **Eligible.** Can do it, healthy, accepting, has the model, not quarantined, not excluded, below its concurrent cap, and own machines only for keep-local keys.
3. **Best fit.** Sort by `t`. Among machines within **20 %** of the fastest `t`, pick the **smallest** one (graphics memory, else total memory; an unknown size counts as the largest). Ties go to the machine with fewer requests in flight (idle), then to mains over battery, then the least recently used. A big machine stays free for the models only it can run. If the small machine is more than 20 % slower, the fastest wins.
4. **Exploration.** Every 5th placement, the least-timed eligible machine goes first if it has fewer than 3 answers for this model, or has not been used for 300 s (a machine's speed can change; one never retried never improves).
5. **Conversation affinity.** The machine that served this conversation goes first while its `t` is at most `1.3 x best + 0.25 s`. Beyond that the cached prefix is not worth the wait.
6. **Waiting for a faster machine.** With the queue on and nothing failed yet, if a full machine would finish the request in under 70 % of the first choice's time (wait for a slot = work ahead / slots), the request waits in the queue instead. Never for a conversation that has a machine, or on an exploration turn.

## Visibility

- `x-barnraise-why` on every answer (a plain sentence: only free machine, fastest free machine, the smallest machine that can do it within 20 % of the fastest, equally fast so the idlest, trying an untimed machine, kept your conversation); Ask prints it under the answer.
- `/metrics` adds `barnraise_member_model_tokens_per_second`, `..._model_samples`, `..._error_rate`, `..._on_ac_power`.
- The Pool tab's Stats table shows speed, first-word time, failures and the hardware each machine shared.

## Privacy

Profiles contain no names, addresses or files. A member that does not share one is routed on measurements alone. The pool never asks for more than the structure above.

## Tests

`src/pool.rs` unit tests (speed beats recency, best fit within 20 %, big machine when the small one is over 20 % slower, a model that does not fit is never placed on a too-small machine, idle then mains in a tie, affinity threshold, exploration, stale re-probe, error penalty, waiting for a faster machine), `tests/scheduler.rs` (mixed-speed cluster, exploration, why header), `src/profile.rs` parsers, `tests/app.rs` (share or not share).

## Benchmark

Fake backends of 50, 150 and 500 ms per answer, one answer at a time each, 240 requests, `cargo test --test scheduler bench -- --ignored --nocapture` (`BENCH_WORKERS` sets the parallel clients). Results are in the README.
