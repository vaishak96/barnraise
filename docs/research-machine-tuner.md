# Research: facts for a "Machine tuner" (2026-12-14)

Facts only; nothing here is a design decision. Ollama sources were read from the `main` branch of github.com/ollama/ollama on 2026-12-14 (so they describe a build newer than the 0.34.0 running on the dev Mac; behaviour of older releases is unverified). llama.cpp facts are from `tools/server/README.md` on `master` of github.com/ggml-org/llama.cpp. Barnraise facts cite `file:line` on `origin/main` of this repo.

Short names for sources: **API** = https://github.com/ollama/ollama/blob/main/docs/api.md, **FAQ** = https://github.com/ollama/ollama/blob/main/docs/faq.mdx, **CTX** = https://github.com/ollama/ollama/blob/main/docs/context-length.mdx, **ENV** = https://github.com/ollama/ollama/blob/main/envconfig/config.go, **SCHED** = https://github.com/ollama/ollama/blob/main/server/sched.go, **TYPES** = https://github.com/ollama/ollama/blob/main/api/types.go, **LCPP** = https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md. Line numbers for those refer to the files as fetched on that date.

## 1. Ollama per-request knobs

- `keep_alive` on `/api/generate` and `/api/chat` sets how long the model stays loaded after the request; default `5m` (API lines 58, 515). Accepted values: a duration string ("10m", "24h"), a number of seconds, any negative number = keep loaded indefinitely (-1 or "-1m"), and `0` = unload immediately after the response (FAQ 322-327). The request value overrides `OLLAMA_KEEP_ALIVE` (FAQ 343). In the server, `KeepAlive()` returns 5 minutes by default and treats negative values as infinite and zero as no keep-alive (ENV 129-146).
- `options.num_ctx`, `num_batch`, `num_gpu`, `num_thread` are per-request model options (API 406-411, example values only). `num_gpu` is the number of layers offloaded; `num_gpu=0` makes the scheduler treat the GPU list as empty (SCHED 311-315; the code branch is `pending.opts.NumGPU == 0`). `num_gpu < 0` is treated as "auto" and does not force a reload (SCHED 1472-1475).
- Changing options on a loaded model: `getRunner` takes the request's options (SCHED 234). In `processPending`, if a runner for that model is already loaded, `runner.reloadReason` is evaluated; any non-empty reason makes the scheduler expire that runner and load it again (SCHED 300-307). `reloadReason` returns "runner options changed" when the loaded runner's options (`Runner` struct: includes NumCtx, NumBatch, NumGPU, NumThread, UseMMap) differ from the request's after normalisation, also for changed adapters/projectors, and when the runner fails a ping (SCHED 1458-1510). Normalisation: the requested NumCtx is clamped to the model's trained context; if both the loaded runner and the request used the automatic context, NumCtx and NumBatch are treated as equal; negative `num_gpu` is made equal (SCHED 1471-1484). Conclusion: a request whose explicit `num_ctx` differs from the loaded model's causes an unload and reload (and the reload waits for in-flight requests to finish first, because expiry waits on refCount, SCHED 405-417).
- Context default when `num_ctx` is not set: by VRAM tier, <24 GiB = 4k, 24-48 GiB = 32k, >=48 GiB = 256k (CTX 8-13). `OLLAMA_CONTEXT_LENGTH` overrides the default (ENV 238). The `numCtxAuto` flag marks a context chosen by this default (SCHED 45-47); on a load OOM the scheduler may retry with a lower automatic context (SCHED 713-720, 832-857, `nextLowerAutoNumCtx` at 974).

## 2. Reading live state, unloading

- `GET /api/ps` lists loaded models (API 1768-1778). Response fields per TYPES `ProcessModelResponse` (TYPES 1072-1082): `name`, `model`, `size`, `digest`, `details`, `expires_at`, `size_vram`, `context_length`, `runner` (optional). The API doc example shows `size`, `size_vram`, `expires_at` but not `context_length` (API 1780-1805); the struct in TYPES does include it, and CTX 33-36 shows `ollama ps` printing a CONTEXT column. `size_vram < size` means part of the model is on CPU (inference from the docs' PROCESSOR column; CTX 29-31).
- `GET /api/tags` lists installed models; barnraise reads `size` and `digest` from it (src/backend.rs:97-121). Its field list was not re-read from the API doc for this note (unverified beyond barnraise's use).
- `POST /api/show` returns model info; barnraise reads `model_info["general.architecture"]` and `<arch>.block_count`, `attention.head_count`, `attention.head_count_kv`, `attention.key_length` from it (src/backend.rs:214-226). Verified read-only on this Mac that a missing model returns `{"error":"model 'x:latest' not found"}`.
- Unload on demand: send a request with `keep_alive: 0` to `/api/generate` with an empty prompt (API 461-468) or to `/api/chat` with an empty messages array (API 1143-1151); CLI equivalent `ollama stop <model>` (FAQ 318-320). Preload and pin: `/api/generate` with `{"model": ..., "keep_alive": -1}` (FAQ 332).
- Live check on this Mac (2026-12-14): `GET /api/version` returned `{"version":"0.34.0"}`; `GET /api/ps` returned `{"models":[]}` (nothing loaded). Nothing was pulled, loaded or unloaded.

## 3. Server-level settings (set before `ollama serve`; restart needed)

From ENV and FAQ:

| Variable | Default | Effect | Source |
|---|---|---|---|
| `OLLAMA_NUM_PARALLEL` | 0 (= backend default; FAQ: 1 on most backends, MLX on Metal picks a conservative value from free memory) | parallel requests per loaded model; more needs more memory | ENV 285, FAQ 382 |
| `OLLAMA_MAX_LOADED_MODELS` | 0 = auto: 3 x number of GPUs (3 on CPU) | models resident at once if they fit | ENV 287, SCHED 119 and 340-350, FAQ 381 |
| `OLLAMA_MAX_QUEUE` | 512 | queued requests before a 503 | ENV 289, FAQ 363-366 |
| `OLLAMA_KEEP_ALIVE` | 5m | default idle time before unload | ENV 129-146, FAQ 341 |
| `OLLAMA_CONTEXT_LENGTH` | 0 = VRAM-tier default (4k / 32k / 256k) | default context | ENV 238, CTX 8-13 |
| `OLLAMA_FLASH_ATTENTION` | unset (FAQ: used automatically when backend and device support it; `1` forces on, `0` off) | less memory at large context | ENV 216, FAQ 393 |
| `OLLAMA_KV_CACHE_TYPE` | `f16`; `q8_0` about 1/2 memory, `q4_0` about 1/4; the FAQ ties quantised cache to flash attention being on, and says it is global for all models | KV cache size | ENV 222, FAQ 397-413 |
| `OLLAMA_SCHED_SPREAD` | false | allow a model to spread over all GPUs; when false and the predicted VRAM is known the scheduler first tries the best single GPU | ENV 236, SCHED 1066-1070 |
| `OLLAMA_GPU_OVERHEAD` | 0 bytes | reserve VRAM per GPU | ENV 313, 332 |
| `OLLAMA_LOAD_TIMEOUT` | 5m | stall detection during a load | ENV 149-165 |
| `OLLAMA_KV_CACHE_POLICY` | balanced (`lean`, `warm` also) | MLX idle KV retention | ENV 230, 331 |

Parallel x context: "Parallel request processing for a given model results in increasing the context size by the number of parallel requests. For example, a 2K context with 4 parallel requests will result in an 8K context and additional memory allocation" (FAQ 377). The scheduler computes the predicted context as `effectiveModelContext(numCtx) * max(numParallel, 1)` (SCHED 868-870). The KV cache is therefore sized for `num_ctx x num_parallel`. Non-completion models are forced to numParallel 1 on the llama.cpp path (SCHED 565-572).

Per-request vs server: `num_parallel` is not a per-request option (not in the API option list at API 395-412; it is read from `envconfig.NumParallel()` in `load`, SCHED 565). Changing it needs a server restart. This was checked by reading the code, not by running it.

## 4. Scheduler: load, evict, fit

From SCHED `processPending` (286-425):

1. Each request is queued; requests are handled one at a time ("Block other requests until we get this pending request running", SCHED 295).
2. If the requested model is already loaded and `reloadReason` is empty, the loaded runner is used (SCHED 308-312).
3. If the model is loaded but options differ, that runner is expired and reloaded (SCHED 300-307).
4. Else if `maxRunners > 0` and loaded count has reached it, one runner is picked for unload (SCHED 313-316).
5. Else a refreshed GPU list is taken; with `OLLAMA_MAX_LOADED_MODELS` unset, maxRunners becomes 3 x GPU count (SCHED 340-350); `updateFreeSpace` subtracts predicted usage of loaded runners from each GPU's free memory (SCHED 354, 1365-1405). If nothing is loaded the model is loaded with best fit (partial CPU offload allowed); if something is loaded, `load(..., requireFull=true)` is tried, and a model that does not fully fit makes the scheduler evict (SCHED 356-386). FAQ 375: "When using GPU inference new models must be able to completely fit in VRAM to allow concurrent model loads"; if memory is insufficient while models are loaded, new requests queue until idle models are unloaded (FAQ 375).
6. Which runner is evicted: `findRunnerToUnload` sorts runners by `sessionDuration` ascending then name, picks the first idle one (refCount 0); if none is idle it picks the shortest-duration one and waits for it (SCHED 1751-1779, comparator 1648-1665). A source comment says size-based choice is a future TODO (SCHED 1668-1672). The evicted runner's `sessionDuration` is set to 0 so it unloads when its requests finish (SCHED 400-408).
7. After a runner goes idle (refCount 0) with a non-zero duration, a timer is set to `sessionDuration` and `expiresAt` is updated (SCHED 446-470); this is where `expires_at` in `/api/ps` comes from. `keep_alive: -1` becomes the maximum duration (ENV 140-143).
8. After an unload the scheduler waits for GPU free memory to recover before the next load, except for CPU, Metal and integrated GPUs (SCHED 1522-1530).

Apple-silicon / unified memory (SCHED): iGPUs get special handling because their reported free memory can be "a static or slowly refreshed device baseline"; for shared-memory GPUs the scheduler uses the smaller of device free memory and current system free memory (SCHED 997-1006, quoting the comment). On Metal, mmap is disabled by default when the model would be only partly offloaded (`metal_partial_offload`, SCHED 1225-1232). Ollama's docs do not state a fixed fraction of unified memory available to the GPU in the files read; macOS's own GPU working-set limit is not covered by these sources (unverified here). `OLLAMA_NUM_PARALLEL` on MLX/Metal is chosen from available memory when unset (FAQ 382).

## 5. llama.cpp server equivalents (LCPP)

- `-np, --parallel N`: number of server slots, default -1 = auto (LCPP 178). `-c, --ctx-size N`: prompt context, default 0 = from model (LCPP 50); a source line says "`-c` divided by `-np`" gives per-slot context (LCPP 1679, in the audio section; applies to that case, general statement unverified). `--kv-unified` shares one KV buffer across sequences, default enabled when the slot count is auto (LCPP 170); `--kv-unified-per-slot N` sizes the pool as n_parallel x N (LCPP 166). `-cb` continuous batching on by default (LCPP 179).
- `-ctk, --cache-type-k TYPE`: KV K type, default f16, values f32, f16, bf16, f8_e4m3, q8_0, q4_0, q4_1, iq4_nl, q5_0, q5_1 (LCPP 71); a V counterpart `--cache-type-v` exists (not re-read for this note).
- `GET /props`: global settings, includes `total_slots` (defined by `--parallel`), `model_path`, `build_info`, `is_sleeping` (LCPP 955-1046). `POST /props` changes global properties only if the server was started with `--props` (LCPP 230, 1052).
- `GET /slots`: per-slot state, speed, processed tokens (LCPP 1100-1104); on by default, `--no-slots` disables it; `?fail_on_no_slot=1` gives 503 when no slot is free (LCPP 1104). `--slots` flag at LCPP 231.
- `GET /metrics` (Prometheus; needs `--metrics`, not re-verified here): `llamacpp:requests_processing`, `llamacpp:requests_deferred`, `llamacpp:predicted_tokens_seconds`, `llamacpp:prompt_tokens_seconds`, `llamacpp:n_busy_slots_per_decode` and others (LCPP 1256-1272).
- Router mode (multiple models): `--models-max N` default 4 (0 = unlimited) (LCPP 237); optional `--models-memory-margin N` MiB makes the router unload least-recently-used models until the new one fits (LCPP 2242); `POST /models/unload` unloads one (LCPP 2438-2440); `--sleep-idle-seconds` makes the server sleep when idle (LCPP 255, 2653). A plain `llama-server` serves one model and cannot swap it per request (barnraise assumes this: src/backend.rs:124).
- No memory/VRAM field in `/props`, `/slots` or `/metrics` was found in the sections read (unverified: not searched exhaustively).

## 6. What barnraise does today (origin/main)

Measured by the agent, sent to the pool via `GET /barnraise/info`:
- Static hardware, read once: CPU cores (`std::thread::available_parallelism`, src/profile.rs:180), RAM total (macOS `sysctl hw.memsize`, src/profile.rs:184; Linux `/proc/meminfo`, :195), chip name (:187, :199), GPU name and VRAM from `nvidia-smi --query-gpu=name,memory.total` on Linux (:205-212). On Apple silicon the GPU is reported as "<chip> (built-in)" with `unified_memory = true` (:187-190). Fields: src/profile.rs:17-42.
- Dynamic, re-read: power (mains/battery), free memory, free disk (src/profile.rs:219-291). Free memory = NVIDIA `memory.free` if a discrete GPU, on macOS `vm_stat` free + inactive + speculative pages, on Linux `MemAvailable` (:223-240; vm_stat parser :113-131).
- Backend facts: installed models and sizes from `/api/tags` or `/v1/models` (src/backend.rs:97-121); loaded models from `/api/ps`, names only (src/backend.rs:125-139); for llama-server all installed models count as loaded (:140-141). KV shape per model from `/api/show`, cached by digest (:142-169, parser :214-226).
- `Agent::info()` builds the JSON: models, `loaded`, `model_bytes`, `model_shapes`, `in_flight`, `max_concurrent`, `accepting`, profile, shard status (src/agent.rs:412-457). Owners can hide memory, free memory, GPU etc. individually (src/agent.rs:166-225).
- The pool polls each member every `POLL_EVERY` = 3.0 s (src/pool.rs:42, poll at :929-952, loop :985).
- Not read from `/api/ps`: `size`, `size_vram`, `expires_at`, `context_length` (src/backend.rs:128-134 takes only `name`).

How max concurrent is set: a fixed number chosen by the owner, default 1 (`--max-concurrent`, src/cli.rs:123-125; serde default `one()` at src/agent.rs:74-76; field src/agent.rs:97-98). The agent rejects with 503 "busy: member at max concurrent requests" when its in-flight counter reaches it (src/agent.rs:541-550). A separate per-key limit exists for pool API keys (default 4, src/cli.rs:196; enforced src/pool.rs:1941). Nothing derives max concurrent from memory, and nothing sets `OLLAMA_NUM_PARALLEL` (grep for `OLLAMA_` finds only `OLLAMA_MODELS` in src/profile.rs:159); requests are forwarded without setting `keep_alive` or `num_ctx` (grep for `keep_alive`/`num_ctx` in src finds only HTTP/2 keep-alive settings).

How the pool picks a machine (scheduler v2, src/pool.rs:284-330, constants :510-530): each eligible machine gets an estimated time `t = ttfb + out_tokens / tps * (1 + CONTENTION * in_flight)`, plus `COLD_LOAD_S = 5.0` if the model is not in its `loaded` list, times `(1 + ERR_WEIGHT * err_rate)`; CONTENTION 0.5, ERR_WEIGHT 5. Machines that cannot fit the model are removed using `fit::fits` (src/pool.rs:313-330; rule src/fit.rs:29-45: need = weights + per-token KV x ctx tokens must be <= 0.8 x free; per-token KV = 4 x layers x kv_heads x head_dim, or 131,072 bytes when the shape is unknown, src/fit.rs:19, 33-38). A loaded model is checked against total memory, an unloaded one against free memory (src/pool.rs:318-323). Then: best-fit band (smallest machine within 1.20 of the fastest, `BEST_FIT_BAND`), sticky machine per conversation (`STICKY_FACTOR` 1.3 + 0.25 s), exploration turn every 5th placement for machines with fewer than 3 samples (`EXPLORE_EVERY`, `MIN_SAMPLES`), stale after 300 s, hold for a much faster busy machine (`HOLD_MARGIN` 0.7), ties to idlest, then mains power, then least recently used (src/pool.rs:284-295, 510-530). `tps` and `ttfb` are measured per model (src/pool.rs:1216-1238). The pool also keeps a request queue (default 64 entries, 60 s, src/pool.rs:674) and dispatches when a slot frees (:1414).

The pod (suggestions for downloads) uses the same fit rule and ranks candidate machines by most free memory, then fewest in flight (src/pod.rs:151, 204-210); `MachineFacts` carries `loaded`, `free_mem`, `total_mem`, `in_flight` (src/pod.rs:33-47); it only advises pulls, it does not change a machine's settings. src/standby.rs is about primary failover (members' reachability and takeover), not resource tuning (src/standby.rs:1-45).

### Gaps (observed, not decisions)

1. `max_concurrent` is a fixed owner number (default 1) unrelated to free memory, KV size, or Ollama's real `OLLAMA_NUM_PARALLEL`; the two limits can disagree (barnraise may admit 4 while Ollama serves 1 and queues the rest, or the reverse).
2. The agent never reads Ollama's actual parallel setting, `OLLAMA_MAX_LOADED_MODELS`, flash attention or KV cache type; the fit check assumes f16 KV and one slot (src/fit.rs:19-38), while Ollama's real KV is sized for `num_ctx x parallel` (FAQ 377).
3. `/api/ps` is used for names only; `size_vram`, `context_length` and `expires_at` are not collected, so the pool cannot see CPU spill, the loaded context, or when a model will be evicted.
4. No requests set `keep_alive` or `num_ctx`; the pool cannot pin a hot model, unload a cold one, or avoid reload from option mismatches. Ollama default `keep_alive` of 5 minutes applies (ENV 129-146).
5. Free memory on macOS is `vm_stat` free+inactive+speculative (src/profile.rs:127-131); it does not count the memory the loaded Ollama model already holds as reclaimable, and it is not the unified-memory GPU limit; Ollama itself takes the minimum of two sources for iGPUs (SCHED 997-1006).
6. Fit uses a flat 0.8 factor and a ctx estimate supplied per request (src/fit.rs:39; src/pool.rs:326); there is no learning from observed `size_vram` or load failures.
7. Cold-load cost is a constant 5 s (src/pool.rs:511-512) regardless of model size or disk speed.
8. No load balancing action beyond choosing a machine per request (no pre-loading of models on idle machines, no moving of models between machines).
9. llama-server `/slots`, `/props` `total_slots` and `/metrics` are not used; for llama-server the pool's `max_concurrent` is not tied to `total_slots` (src/backend.rs:124-141).

## Not verified

- Behaviour of releases other than the current `main` sources and the running 0.34.0 binary (no models loaded, so no live `/api/ps` field check; `context_length` presence rests on the Go struct).
- The `/api/tags` exact field list from the API doc, `--cache-type-v`, `--metrics` flag requirement in llama.cpp, and per-slot context sizing in llama.cpp outside the audio example.
- The macOS GPU working-set share of unified memory (not in the sources read).
- Whether `OLLAMA_NUM_PARALLEL` is auto-raised on CUDA in a particular release (FAQ says 1 on other backends; older releases defaulted to auto 4 or 1, unverified here).
- Barnraise line numbers were read from `origin/main` at fetch time; a few ranges (e.g. src/pool.rs:510-530) were cited from grep output and a short read.

## Live findings on Ollama 0.34.0 (2026-12-14, tuner-04)

Checked on the dev Mac with the installed `gemma3:4b` (nothing pulled, Ollama's configuration untouched; unloaded again afterwards).
- `/v1/chat/completions` ignores `keep_alive`: with `"keep_alive":"10m"` the model's `expires_at` was 5 minutes away (default); with `keep_alive: 0` the model stayed loaded.
- Native `/api/generate` with `"prompt":""` and `"keep_alive":"10m"` sets `expires_at` 10 minutes ahead (also on an already loaded model); `"keep_alive":0` answers `done_reason: "unload"` and `/api/ps` is empty again.
- `/api/ps` carries `size`, `size_vram`, `context_length` (4096 here) and `expires_at` as RFC 3339 with a UTC offset (`+05:30`).

### Real run on this Mac, 2026-12-14 (tuner-12)

Ollama 0.34.0, `gemma3:4b`, 24 GiB Mac with about 14 GiB busy (another process held a 6 GB model), 30 small chat requests (3 at once, 10 groups) with the tuner Off, then 30 with it Auto, Ollama emptied between the two phases and again at the end. `real_run_off_then_auto` in `tests/tuner.rs`, `#[ignore]`d.

| phase | wait p50 | wait p95 | requests per min | peak model memory | reloads |
|---|---|---|---|---|---|
| Off | 0.15 s | 3.66 s | 169.5 | 2.7 GiB | 0 |
| Auto | 0.15 s | 1.56 s | 207.7 | 2.7 GiB | 0 |

The p95 is the cold load of the first group in each phase, so the gap between rows is run-to-run noise, not an effect to claim; one model and 30 requests can not show the effect the simulation does. What the run does show: the tuner read `/api/ps`, saw memory short, dropped the limit from 3 to 1 and set a 2 minute keep-alive (the tight value) through the native call, which Ollama honoured (`expires_at` 119 s ahead at the end); nothing was unloaded that was in use, nothing reloaded, and Ollama was left with no model loaded.
