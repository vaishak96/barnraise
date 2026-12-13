# Research: virtual pod v1 and points

Read on 2026-12-13 for the virtual pod (ADR 0001) and points (ADR 0002) design. Primary sources only: source code at a pinned
commit or tag, official docs, specs and crate docs. Sources that were cloned and read locally are cited by GitHub URL at the
pinned ref. "Implications for barnraise" bullets are judgement, not fact. Anything not confirmed is marked **[unverified]**.

Pinned refs used below:

| Project | Ref | Commit |
|---|---|---|
| Ollama | tag `v0.40.22` | `e6d2dbc2842c67bbb5d5c3fa84139e7c226fe694` |
| llama.cpp | tag `b13235` | `6790357d4f99d81e3ead72b4e7f64e33467d6066` |
| sysinfo | tag `v0.40.5` (read a few commits later, `6cbf26f`, same crate version) | tag `e416a0ee7009dee5d6f67f77c2ae4eda21c0a1b0` |
| exo | `main` | `a60b95698ca81737d367443674dd5563cbc9559b` |
| AI Horde | `main` | `469a9b65d3f3e46009fffa6536dc92ce244aea4c` |
| vLLM | `main` | `b859e6d01b3101ced422c1fa5de7059c3beb8f3e` |
| tokio | tag `tokio-1.54.2` | `33148bdf2273618f39f051b86594318b86b8965d` |
| rand | tag `0.10.5` | `8833a502d339ae0a6a2be6272d5404a5b6eb8d54` |

What barnraise has today (read from `domain-1213`, `59602b7`): `src/backend.rs` calls `/api/tags` (name, `size`) and `/api/ps`
(names only) for Ollama, and `/v1/models` (`meta.size`) for llama-server. `src/profile.rs` reads memory, chip and power with
`sysctl`, `vm_stat`, `pmset`, `nvidia-smi`, `/proc/meminfo` and `/sys/class/power_supply` as subprocesses; no hardware crate is in
`Cargo.toml`. `src/db.rs` has `members(name PK, url, token, own, fp)` and `keys(id, name, hash, quotas, keep_local, revoked)`
with no link between them; `usage` rows carry `key_id` and `member`. `src/queue.rs` is a per-key round-robin (spec 10). `Cargo.toml`
has `tokio = { features = ["full"] }` and no `rand`.

---

## 1. Remote control of a member's models: Ollama and llama-server

### Facts: Ollama (v0.40.22)

Endpoints are registered in [`server/routes.go` L2444-2469](https://github.com/ollama/ollama/blob/v0.40.22/server/routes.go#L2444-L2469):
`POST /api/pull`, `GET|HEAD /api/tags`, `POST /api/show`, `DELETE /api/delete`, `GET /api/ps`.

**`POST /api/pull`** ([docs/api.md L1534-1610](https://github.com/ollama/ollama/blob/v0.40.22/docs/api.md#L1534-L1610)):
- Body: `model` (required), `insecure`, `stream` (default true).
- Streamed NDJSON objects of `api.ProgressResponse` with fields `status`, `digest`, `total`, `completed`
  ([`api/types.go` L998-1003](https://github.com/ollama/ollama/blob/v0.40.22/api/types.go#L998-L1003)). Sequence per docs: `pulling manifest`,
  then one or more `pulling <digest>` objects (`completed` may be absent until a layer has progress), `verifying sha256 digest`,
  `writing manifest`, `removing any unused layers`, `success`. `total` and `completed` are per layer, not per model; a model has several layers, so overall progress is a sum over digests.
- A failure mid-stream is an object `{"error": "..."}` in the stream, not an HTTP status
  ([`routes.go` L1552-1555](https://github.com/ollama/ollama/blob/v0.40.22/server/routes.go#L1552-L1555)). With `stream:false` the reply is one `{"status":"success"}`.
- Cancellation: there is no cancel endpoint. The pull runs under the request context
  ([`routes.go` L1549-1552](https://github.com/ollama/ollama/blob/v0.40.22/server/routes.go#L1549-L1552)), so closing the HTTP connection cancels it.
- Resume: docs say "Cancelled pulls are resumed from where they left off, and multiple calls will share the same download progress"
  ([docs/api.md L1537](https://github.com/ollama/ollama/blob/v0.40.22/docs/api.md#L1537)). In code, partial data lives in `<blob>-partial` and `<blob>-partial-N` files and is re-read on the next pull
  ([`server/download.go` L132, L223](https://github.com/ollama/ollama/blob/v0.40.22/server/download.go#L132)).
- No disk-space preflight endpoint is documented. **[unverified]** whether the pull fails cleanly when the disk fills; I did not read that path.

**`GET /api/ps`** ([docs/api.md L1765-1805](https://github.com/ollama/ollama/blob/v0.40.22/docs/api.md#L1765-L1805); type
[`ProcessModelResponse`](https://github.com/ollama/ollama/blob/v0.40.22/api/types.go#L1072-L1082)): `name`, `model`, `size` (bytes in memory),
`digest`, `details`, `expires_at`, `size_vram` (bytes on GPU), `context_length`, `runner`. `size_vram < size` means part runs on CPU
(the FAQ shows this as the `PROCESSOR` column, e.g. `100% GPU`, [docs/faq.mdx](https://github.com/ollama/ollama/blob/v0.40.22/docs/faq.mdx)). The docs example omits `context_length`, but the struct has it.

**`GET /api/tags`** ([`ListModelResponse` L1059-1069](https://github.com/ollama/ollama/blob/v0.40.22/api/types.go#L1059-L1069)): `name`, `model`, `modified_at`, `size` (file bytes on disk), `digest`, `details`, `capabilities`.

**`POST /api/show`** ([docs/api.md L1410-1480](https://github.com/ollama/ollama/blob/v0.40.22/docs/api.md#L1410-L1480); [`ShowResponse`](https://github.com/ollama/ollama/blob/v0.40.22/api/types.go#L927-L949)):
`details.parameter_size` (string, e.g. `"8.0B"`), `details.quantization_level` (e.g. `"Q4_0"`), and a `model_info` map with
architecture-prefixed GGUF keys: `general.parameter_count` (integer), `<arch>.context_length`, `<arch>.block_count`, `<arch>.embedding_length`,
`<arch>.attention.head_count`, `<arch>.attention.head_count_kv` (example uses `llama.`). `ModelDetails` also has `context_length` and `embedding_length` ([L1171-1179](https://github.com/ollama/ollama/blob/v0.40.22/api/types.go#L1171-L1179)).
`/api/show` works on a model already on the machine; I found no documented way to ask it about an unpulled model.

**`DELETE /api/delete`** ([docs/api.md L1505-1515](https://github.com/ollama/ollama/blob/v0.40.22/docs/api.md#L1505-L1515)): body `{"model": "name"}`; handler returns 404 if absent
([`routes.go` L1725-1752](https://github.com/ollama/ollama/blob/v0.40.22/server/routes.go#L1725-L1752)).

**Keep-alive and loaded-model limits.**
- `keep_alive` on `/api/generate` and `/api/chat`: default `5m`; `0` unloads right after the request; `-1` keeps loaded; an empty prompt with `keep_alive: 0` unloads
  ([docs/api.md L58, L461](https://github.com/ollama/ollama/blob/v0.40.22/docs/api.md#L58), [docs/faq.mdx L322-343](https://github.com/ollama/ollama/blob/v0.40.22/docs/faq.mdx#L322-L343)). `OLLAMA_KEEP_ALIVE` sets the server default; the request parameter overrides it.
- `OLLAMA_MAX_LOADED_MODELS` (default 0 = automatic; FAQ: 3 per GPU, or 3 for CPU), `OLLAMA_NUM_PARALLEL` (0 = backend default), `OLLAMA_MAX_QUEUE` (512)
  ([`envconfig/config.go` L284-289](https://github.com/ollama/ollama/blob/v0.40.22/envconfig/config.go#L284-L289), [docs/faq.mdx L371-385](https://github.com/ollama/ollama/blob/v0.40.22/docs/faq.mdx#L371-L385)). When a new model does not fit alongside loaded ones, requests queue and idle models are unloaded.
- Default context by GPU memory: under 24 GiB 4k, 24-48 GiB 32k, 48 GiB or more 256k
  ([docs/context-length.mdx](https://github.com/ollama/ollama/blob/v0.40.22/docs/context-length.mdx)).

**How Ollama estimates memory (v0.40.22).** `llm/memory.go` no longer exists; Ollama now launches an embedded llama-server
(`LLAMA_CPP_VERSION` b13085, [file](https://github.com/ollama/ollama/blob/v0.40.22/LLAMA_CPP_VERSION)). The scheduler's pre-flight uses
[`PredictServerVRAM`](https://github.com/ollama/ollama/blob/v0.40.22/llm/llama_server.go#L2919-L2939), documented as "intentionally conservative":
```
predicted = file_size(weights)
          + 2 * block_count * head_count_kv * (embedding_length / head_count) * num_ctx * 2   // f16 K and V
```
plus a batch allowance of 0, 768 MiB or 2 GiB ([`LlamaServerBatchMemory`](https://github.com/ollama/ollama/blob/v0.40.22/llm/llama_server.go#L113-L123)). The model is treated as fitting a device only if
`predicted <= 80 % of free memory` ([`sched.go` L610-620](https://github.com/ollama/ollama/blob/v0.40.22/server/sched.go#L610-L620); single-GPU choice [L1117-1131](https://github.com/ollama/ollama/blob/v0.40.22/server/sched.go#L1117-L1131)). For an integrated GPU, available memory is `min(system free, gpu free)`
([L1176-1182](https://github.com/ollama/ollama/blob/v0.40.22/server/sched.go#L1176-L1182)). On macOS, free memory is `physical - (active + inactive + speculative + wired + compressor - purgeable - external)`
([`discover/gpu_info_darwin.m` L28-47](https://github.com/ollama/ollama/blob/v0.40.22/discover/gpu_info_darwin.m#L28-L47)). The real load is done by llama-server with its own fitting; a failed load with out-of-memory is retried once with a smaller automatic context ([`sched.go` L700-720](https://github.com/ollama/ollama/blob/v0.40.22/server/sched.go#L700-L720)).

To size a model that is not yet pulled: the pull path fetches `GET <registry>/v2/<namespace>/<model>/manifests/<tag>`; each manifest layer has `size`
([`server/images.go` L1655-1677](https://github.com/ollama/ollama/blob/v0.40.22/server/images.go#L1655-L1677), [`manifest/layer.go` L12-19](https://github.com/ollama/ollama/blob/v0.40.22/manifest/layer.go#L12-L19)); default registry host `registry.ollama.ai`
([`types/model/name.go` L39](https://github.com/ollama/ollama/blob/v0.40.22/types/model/name.go#L39)). This is an internal protocol, not a documented public API: **[unverified]** stability.

### Facts: llama.cpp llama-server (b13235)

All from [`tools/server/README.md`](https://github.com/ggml-org/llama.cpp/blob/b13235/tools/server/README.md).
- `GET /props` (L955-1050): `total_slots`, `model_path`, `modalities`, `build_info`, `is_sleeping`, `default_generation_settings.n_ctx`. Read-only unless started with `--props`.
- `GET /slots` (L1100): per-slot state; on by default, `--no-slots` disables; `?fail_on_no_slot=1` gives 503 when none free.
- `GET /v1/models` (L1371-1425): exactly one entry; `meta` may be `null` while loading; `meta.n_params` and `meta.size` (bytes) when present.
- `GET /health` (L491), `GET /metrics` (L1248, Prometheus).
- Single-model mode has no load, unload or download endpoint. **Router mode** (start `llama-server` with no model, L2079) adds `GET /models`, `POST /models/load`, `POST /models/unload` (`?wait=1`), `POST /models` (non-blocking download, progress on `GET /models/sse`, pause by unloading, cancel with `DELETE /models`), and `DELETE /models?model=` (L2263-2600).
- Router memory prediction (L2229-2262): `--models-max` limits count; `--models-memory-margin N` enables LRU unloading by device memory. Per model, `GET /models` returns `memory.{status,min,max,effective}` with per-device `total`, `free`, `model`, `context`, `compute` bytes. Measurement is done by short-lived child processes that read metadata without allocating. `mmproj` is not included. This is the only first-party "will it fit" number I found for llama.cpp.
- Apple GPU limit: llama.cpp's Metal backend reports `total = recommendedMaxWorkingSetSize` and `free = total - currentAllocatedSize`
  ([`ggml-metal-device.m` L1519-1527](https://github.com/ggml-org/llama.cpp/blob/b13235/ggml/src/ggml-metal/ggml-metal-device.m#L1519-L1527)).

### Implications for barnraise (judgement)

- The suggestion check can be computed from data barnraise already collects plus two cheap additions: `size_vram`/`size`/`expires_at` from `/api/ps` and `/api/show` for a model that exists on at least one other machine. Today `Backend::loaded` keeps only names.
- Adopt Ollama's own rule as the "will it fit" predictor: `weights + KV(ctx) <= 80 % of free memory`, with KV computed from `/api/show` keys instead of the fixed 0.125 MB/token in spec 13. That constant equals `2 * 32 * 8 * 128 * 2` bytes (Llama-3-8B shape); models with other shapes differ. Spec 13 uses `x 1.2` headroom (i.e. 83 %); Ollama's is `/ 0.8` (125 %). Pick one and state the difference.
- Suggest only models whose size is known from a machine already in the pool (`/api/tags` `size`). This avoids depending on the registry manifest protocol. Registry-sized suggestions for models nobody has can wait.
- "Load it" = `POST /api/pull` with `stream:true` on that machine, tracked by summing `completed/total` per `digest`; "stop" = close the connection, which keeps partial files. Pull on its own does not load into memory; a warm-up needs a follow-up `/api/generate` with an empty prompt and `keep_alive`. **Decide whether "Load it" means pull only or pull and warm.**
- Free disk is not exposed by Ollama; the agent must check it itself (section 2, sysinfo `Disks::available_space`) before offering a pull.
- For llama-server in single-model mode there is nothing to remote-load: suggestions for those machines can only say "restart with model X", which the owner does by hand. Router mode could support "Load it" via `POST /models/load` (and `POST /models` first for a download). **[unverified]** how many members run router mode; assume few.
- Do not rely on `OLLAMA_MAX_LOADED_MODELS` knowledge: the effective limit is "what fits", and it is not readable over HTTP.

---

## 2. Hardware facts from Rust, per OS

### Facts

| Fact | macOS (Apple Silicon) | Linux | Windows |
|---|---|---|---|
| Total memory | `sysctl hw.memsize` | `/proc/meminfo` `MemTotal` | `GlobalMemoryStatusEx` **[unverified]** which call sysinfo uses |
| Available memory | see below | `MemAvailable` | no separate value |
| Chip / CPU name | `sysctl machdep.cpu.brand_string` | `/proc/cpuinfo` **[unverified]** | registry/WMI **[unverified]** |
| GPU name, VRAM | name via IOKit `IOAccelerator`; VRAM `None` (unified) | NVML, `/sys/class/drm`, Vulkan | DXGI `DedicatedVideoMemory` |
| GPU memory limit | `recommendedMaxWorkingSetSize` (Metal) | NVML `memory_info` free/total | DXGI |
| Power source | IOKit power sources | `/sys/class/power_supply/*/online` | `GetSystemPowerStatus` |

**sysinfo 0.40.5** (MIT, MSRV 1.95, updated 2026-11-30, 272 M downloads; [crates.io](https://crates.io/crates/sysinfo), [repo](https://github.com/GuillaumeGomez/sysinfo), [tag v0.40.5](https://github.com/GuillaumeGomez/sysinfo/tree/v0.40.5)):
- `System::total_memory()`, `free_memory()`, `available_memory()`, `used_memory()`; Windows does not report a separate available value, so both return the same number ([`src/common/system.rs`](https://github.com/GuillaumeGomez/sysinfo/blob/v0.40.5/src/common/system.rs), docs on `free_memory`).
- macOS: total from `HW_MEMSIZE`; `available_memory` is `active + inactive + free + speculative` pages (comment "AVAILABLE_NON_COMPRESSED_MEMORY", [`src/unix/apple/system.rs` L174-206](https://github.com/GuillaumeGomez/sysinfo/blob/6cbf26f/src/unix/apple/system.rs#L174-L206)). This counts active pages as available, so it is more optimistic than Ollama's macOS formula above, which subtracts active, wired and compressed memory.
- Linux: `MemAvailable` ([`src/unix/linux/system.rs` L207-232](https://github.com/GuillaumeGomez/sysinfo/blob/6cbf26f/src/unix/linux/system.rs#L207-L232)); `System::cgroup_limits()` gives container limits.
- `Cpu::brand()`, `vendor_id()`, `frequency()`; on macOS from `machdep.cpu.brand_string` ([`src/unix/apple/cpu.rs` L383-387](https://github.com/GuillaumeGomez/sysinfo/blob/6cbf26f/src/unix/apple/cpu.rs#L383-L387)).
- `gpu` feature is in `default` features (Cargo.toml L17): `Gpus` with `total_memory()` and `used_memory()` as `Option<u64>`; "on macOS GPUs share memory with the system, it always returns None" ([`src/common/gpu.rs` L268-292](https://github.com/GuillaumeGomez/sysinfo/blob/6cbf26f/src/common/gpu.rs#L268-L292)). Linux tries NVML (loaded at runtime), sysfs for AMD, then Vulkan; Windows uses DXGI.
- `Disks::available_space()` (L131 of `src/common/disk.rs`); no battery or power-source API (`Components` is temperature only). **[unverified]** that `Components` has no AC state; I searched the README and source only for battery terms.

**starship-battery 0.12.0** (ISC, MSRV 1.89, updated 2026-09-27, 2.9 M downloads; [crates.io](https://crates.io/crates/starship-battery), [repo](https://github.com/starship/rust-battery), tag `v0.12.0`): `Manager::batteries()`, per battery `state_of_charge()`, `state()` (`Unknown`, `Charging`, `Discharging`, `Empty`, `Full`, and a "Not Charging" variant), `energy_rate()`, `time_to_empty()`, `cycle_count()`, `temperature()`. Linux 2.6.39+, macOS 10.10+, Windows 7+ ([README](https://github.com/starship/rust-battery/blob/master/README.md)). It exposes batteries, not the mains adapter: a desktop returns zero batteries. The original `battery` crate (0.7.8) was last updated 2020-11-01 and should not be used.

**nvml-wrapper 0.13.0** (MIT OR Apache-2.0, updated 2026-08-31, [crates.io](https://crates.io/crates/nvml-wrapper), [repo](https://github.com/Cldfire/nvml-wrapper)): `Nvml::init()` loads the NVML library at runtime and returns an error when absent; `Device::name()`, `memory_info()` (`free`, `reserved`, `total`, `used`) ([source](https://github.com/Cldfire/nvml-wrapper/blob/master/nvml-wrapper/src/device.rs), [README](https://github.com/Cldfire/nvml-wrapper/blob/master/README.md)). Nvidia only.

**Metal bindings.** `metal` 0.33.0 (MIT OR Apache-2.0, updated 2025-12-17) is marked deprecated by its own README in favour of `objc2` and `objc2-metal` ([README](https://github.com/gfx-rs/metal-rs/blob/master/README.md)); it exposes `Device::recommended_max_working_set_size()` ([`src/device.rs` L1617](https://github.com/gfx-rs/metal-rs/blob/master/src/device.rs#L1617)). `objc2-metal` 0.3.2 (Zlib OR Apache-2.0 OR MIT, updated 2025-10-04) exposes `MTLDevice::recommendedMaxWorkingSetSize` ([docs.rs](https://docs.rs/objc2-metal/0.3.2/objc2_metal/trait.MTLDevice.html)). Apple defines it as "an approximation of how much memory, in bytes, this GPU device can allocate without affecting its runtime performance"
([Apple docs](https://developer.apple.com/documentation/metal/mtldevice/recommendedmaxworkingsetsize)). `objc2-io-kit` 0.3.2 has an `ps` feature (IOKit power sources, [crates.io API](https://crates.io/crates/objc2-io-kit/0.3.2)); **[unverified]** which functions it covers.

**Apple wired limit.** The only first-party text I found on `iogpu.wired_limit_mb` is the MLX docstring: the system wired limit can be raised with `sudo sysctl iogpu.wired_limit_mb=<MB>`, and `device_info()["max_recommended_working_set_size"]` reports the current limit
([exo vendored MLX typings, `.typings/mlx/core/__init__.pyi` L4570-4590](https://github.com/exo-explore/exo/blob/a60b95698ca81737d367443674dd5563cbc9559b/.typings/mlx/core/__init__.pyi#L4570-L4590); Ollama wraps the same value in [`mlx/memory.go` L89-92](https://github.com/ollama/ollama/blob/v0.40.22/mlx/memory.go#L89-L92)). The default fraction of RAM is **[unverified]**: no primary source found, and it is reported to vary with machine size.

**Power on Linux and Windows.** Linux: `/sys/class/power_supply/<supply>/online`, "Indicates if VBUS is present for the supply"
([kernel ABI `sysfs-class-power`](https://www.kernel.org/doc/Documentation/ABI/testing/sysfs-class-power)); supply class intro in [power_supply_class.txt](https://www.kernel.org/doc/Documentation/power/power_supply_class.txt). Windows: `SYSTEM_POWER_STATUS.ACLineStatus` 0 offline, 1 online, 255 unknown; `BatteryFlag` 128 means no battery
([Microsoft docs](https://learn.microsoft.com/en-us/windows/win32/api/winbase/ns-winbase-system_power_status)); callable via `windows-sys` 0.101.0 (MIT OR Apache-2.0).

**What barnraise already depends on:** none of the above. `Cargo.toml` has `tokio`, `reqwest`, `rusqlite`, `rustls`, `chrono`, `getrandom`; hardware facts come from subprocesses (spec 13: "No new crate"). Note `sysinfo` MSRV 1.95 is high relative to edition 2024 baseline 1.85; the current toolchain used by the repo was not checked.

### Implications for barnraise (judgement)

- The no-new-crate rule in spec 13 holds for the facts already shown. Adding the pod's switches (memory, chip, power source, disk, GPU name) is a reason to review it once: `sysinfo` replaces `sysctl`/`vm_stat`/`/proc/meminfo` parsing and adds free disk and Windows, at the cost of a large dependency tree and MSRV 1.95. Subprocess code stays viable for macOS and Linux only.
- Keep one definition of "free memory" per OS and use it in both the placement filter and the suggestion check. sysinfo's macOS value (includes active pages) disagrees with Ollama's (excludes them); the Ollama definition is the safer predictor for "will it load".
- Apple GPU limit is the better capacity for a loaded model than total RAM: use Metal `recommendedMaxWorkingSetSize` (`objc2-metal`) or `ollama ps` results as ground truth. Avoid the deprecated `metal` crate. A subprocess alternative on macOS is `sysctl iogpu.wired_limit_mb` **[unverified]** whether it is readable when unset (value 0 means default).
- Power source: use `starship-battery` plus a mains read per OS only if the owner enables that switch; the battery crate alone cannot say "on AC" for a desktop or a full battery.
- Each fact has its own switch (feature decision). Implement the profile as a list of independent optional fields, matching `Option<...>` in `src/profile.rs`; the new fields are disk, chip, GPU limit and per-fact flags.

---

## 3. Prior art: many machines as one endpoint, and placement suggestions

| Project | Placement | What the user sees | Borrow / avoid |
|---|---|---|---|
| [exo](https://github.com/exo-explore/exo/tree/a60b95698ca81737d367443674dd5563cbc9559b) (Apache-2.0) | Master filters candidate node groups by free memory vs model size, prefers the smallest group ([`placement_utils.py` L21-44](https://github.com/exo-explore/exo/blob/a60b95698ca81737d367443674dd5563cbc9559b/src/exo/master/placement_utils.py#L21-L44)). Shards across nodes. | Dashboard of cluster; `GET /instance/previews` lists all valid placements with `memory_delta_by_node` and an `error` field, and the user posts one ([README L408-445](https://github.com/exo-explore/exo/blob/a60b95698ca81737d367443674dd5563cbc9559b/README.md#L408-L445)). | Borrow: a preview step that returns the memory delta per machine and a reason when impossible. Avoid: sharding (out of scope in v1) and nodes of differing versions refusing to join. |
| [Petals](https://github.com/bigscience-workshop/petals/tree/22afba627a7eb4fcfe9418c49472c6a51334b8ac) (MIT, last commit 2024-08-25) | Each server picks the block span that is least covered by summed throughput; re-balances itself when `balance_quality` says it would help, unless that would split the swarm ([`block_selection.py`](https://github.com/bigscience-workshop/petals/blob/22afba627a7eb4fcfe9418c49472c6a51334b8ac/src/petals/server/block_selection.py)). | Public health monitor (not read). | Borrow: "load the least-covered thing" as the scoring rule for which model is scarce. Avoid: fully automatic moves, which ADR 0001 rejects; project is dormant. |
| [llm-d](https://github.com/llm-d/llm-d/tree/b47cd4652ad74b44184abc66682cd346ee5fffcf) (Apache-2.0, CNCF sandbox) | Kubernetes inference stack: request routing by prefix-cache and load; "priority- and fairness-aware flow control"; "SLO-aware autoscaling" ([README](https://github.com/llm-d/llm-d/blob/b47cd4652ad74b44184abc66682cd346ee5fffcf/README.md)). Datacentre GPUs, vLLM/SGLang. | Prometheus-style operator dashboards (not read). | Borrow: flow control with priorities and per-tenant fairness as the vocabulary for the queue. Avoid: autoscaling that adds replicas; barnraise members are people. Detailed behaviour of its autoscaler **[unverified]**, only the README was read. |
| [Olla](https://github.com/thushan/olla/tree/d1935161ab266985777d53b67452ec9538e3c972) (Apache-2.0, active) | Request routing: priority-based with failover, sticky sessions, model unification across endpoints; endpoints listed by an operator ([README L46-48](https://github.com/thushan/olla/blob/d1935161ab266985777d53b67452ec9538e3c972/README.md#L46-L48)). | Read-only dashboard: fleet health, herd table, discovered model inventory (README L66). | Borrow: a unified model catalogue view across machines. No placement suggestions found. |
| Other Ollama routers | `ollama-router` as a named project: **[unverified]**, not checked; the small balancers in `docs/research.md` are hobby-scale single-operator proxies. | | Ignore. |
| [Kubernetes VPA](https://kubernetes.io/docs/concepts/workloads/autoscaling/vertical-pod-autoscale/) (docs) | A recommender computes target, lower bound and upper bound from history and OOM events and writes them to the object's `.status.recommendation`. | In `updateMode: "Off"` recommendations "are not automatically applied to Pods. The recommendations are only stored in the VPA object's `.status` field", visible with `kubectl`. | Borrow: recommend with bounds, never apply (matches ADR 0001); `Initial` and `Recreate` are the later "owner switch" modes. Also borrow `minAllowed`/`maxAllowed` per resource as owner limits. |

### Implications for barnraise (judgement)

- The Pod card suggestion should look like exo's preview plus VPA's status object: `{model, machine, memory_delta, predicted_wait_saved?, reason, bounds}` shown, nothing applied. "Not now" is a field on the suggestion with a hide-until time.
- Rank candidate (model, machine) pairs by Petals' rule: the least-covered model (fewest machines serving it, most queue wait or most "no machine has it" 404s) goes to the machine with most free memory that still leaves headroom.
- Each of the surveyed systems that places models does it without per-machine consent because one operator owns the machines. The consent step is barnraise's differentiator and should be a clear line in the README.

---

## 4. Contribution credit prior art

### Facts

**BOINC** ([CreditNew wiki](https://github.com/BOINC/boinc/wiki/CreditNew), page edit date not shown):
- Credit unit ("cobblestone"): `C = F * (200 / 86400e9)`, so one day of a 1 GFLOPS machine earns 200. `F` is the job's "claimed PFC" (peak FLOP count) = elapsed time x estimated peak FLOPS of the processor (Whetstone for CPUs, manufacturer formula for GPUs).
- Cheat resistance: PFC alone "is not reliable; cheaters can falsify elapsed time or device attributes". Controls: only validated jobs count; per host-app-version averages (`host_scale` capped at 10); a job whose PFC exceeds `wu.fpops_bound` is put on "scale probation" with replication and a default credit; replication takes the average of non-approximate claims; the page lists "It doesn't prevent credit cheating when single replication is used" as a flaw of the previous system. Single-replica jobs get credit scaled against the app version's average, so a host cannot inflate beyond its peers.
- Work units are server-generated, so a volunteer cannot create load for itself. **[unverified]** credit expiry: the page read does not discuss it.

**Folding@home** ([points FAQ](https://foldingathome.org/faq/stats)): base credit is proportional to the time a reference benchmark machine takes for the work unit; `final_points = base_points * max(1, sqrt(k * deadline_length / elapsed_time))`, with `k` default 0.75. The quick-return bonus needs a passkey, at least 10 bonus-eligible units, an overall return rate of 80 percent or more, and return before the timeout; no bonus for partial returns. Timeout `20 * daysPerWU + 2`, deadline `max(30 * daysPerWU + 2, 10)`. Work comes from the server.

**AI Horde kudos** ([repo](https://github.com/Haidra-Org/AI-Horde/tree/469a9b65d3f3e46009fffa6536dc92ce244aea4c), AGPL-3.0-or-later; pricing in [`horde/classes/kobold/pricing.py`](https://github.com/Haidra-Org/AI-Horde/blob/469a9b65d3f3e46009fffa6536dc92ce244aea4c/horde/classes/kobold/pricing.py)):
- A text generation on a known model costs and pays `output_tokens x parameter_bonus x model_params_in_billions / 125 x context_factor`, rounded to cents. `parameter_bonus = (max(params, 13) / 13)^0.2`. `context_factor = 1.2 + 2.2^log2(context_tokens / 1024)`, clamped to at most 30 ("a longer context needs more VRAM"). The price "is also the worker's reward".
- Unvalidated backends get 30 percent. An unknown model pays a trusted worker `output x context_factor x 0.027` and an untrusted worker only the context factor. Each generation burns 1 extra kudos from the requester (`GENERATION_BURN`).
- It is a transfer system: the requester is debited and the worker owner credited in event-sourced ledger rows ([`docs/explanation/kudos_accounting.md`](https://github.com/Haidra-Org/AI-Horde/blob/469a9b65d3f3e46009fffa6536dc92ce244aea4c/docs/explanation/kudos_accounting.md)); a request holds its worst-case cost up front and releases the remainder on completion. Rewards to untrusted worker owners go wholly or partly to `evaluating_kudos` until the owner passes a threshold and is promoted to trusted (same file, "Compatibility rules").
- Priority: the queue is read `ORDER BY extra_priority DESC, created ASC` ([`functions.py` L3777-3780](https://github.com/Haidra-Org/AI-Horde/blob/469a9b65d3f3e46009fffa6536dc92ce244aea4c/horde/database/functions.py#L3777-L3780)), and a request's `extra_priority` is set from the requester's kudos balance at activation (balance, `-50` for anonymous, `-100` for flagged users) ([`base/waiting_prompt.py` L488-501](https://github.com/Haidra-Org/AI-Horde/blob/469a9b65d3f3e46009fffa6536dc92ce244aea4c/horde/classes/base/waiting_prompt.py#L488-L501)). Strict priority with first-come ties; no aging in that query.
- Expiry: **[unverified]**; I found event retention for accounting rows but no balance expiry in the docs searched.
- Abuse handling visible in code: price depends on whether the model is in a model reference, whether the backend is validated and whether the owner is trusted; shared keys and linked accounts have their own limits ([`shared_keys_and_linked_accounts.md`](https://github.com/Haidra-Org/AI-Horde/blob/469a9b65d3f3e46009fffa6536dc92ce244aea4c/docs/explanation/shared_keys_and_linked_accounts.md)). Self-dealing is bounded by the transfer design (the same account paying and earning nets to minus the burn). Direct evidence of specific abuse cases: **[unverified]**.

**Petals** has no credit system in the code read (block selection and throughput only).

### Implications for barnraise (judgement)

- Weighting: the AI Horde formula is the closest published precedent for "per token, weighted by model size". The shape `tokens x (params/13)^0.2 x params` is nearly linear in params above 13B; for barnraise's simple promise "weighted by model size" use `tokens x params_b` or a gentler exponent, with published numbers. Cap long-context inflation as the context factor does.
- Self-dealing is the main risk, because ADR 0002 mints points per served token and does not debit the requester. Exclude any request where the requesting key's member owns the serving machine, and where the key is the owner's. Without a debit, two colluding members can still trade requests; mitigate with a per-pair or per-key daily earning cap and the owner's ability to turn points off or revoke a grant. BOINC's lesson: do not trust the server-side claim of the worker; the pool counts tokens itself (already in the ADR), and `estimated` rows in the ledger (tokens not reported by the member) should earn less or nothing.
- Only credit validated work: a finished HTTP 200 with at least one token and counts from the pool's own streaming reader. Optionally re-run a small sample on another machine and compare length only; BOINC's replication costs 2x, which barnraise cannot afford, so use sampling at most. **Decision for design.**
- Priority use: AI Horde spends the balance as a priority level, not per request. Prefer spending per request (burn points when a request jumps) so balances cannot be held as permanent top rank. See section 5.
- Expiry: no precedent found; the 90-day rule needs lots (earned-at, amount) so expiry removes the oldest first. A simple ledger table `points_lot(key_id, earned_at, remaining)` is enough.

---

## 5. Queue priority without starvation

### Facts

- **Kubernetes API Priority and Fairness**: requests are classified into priority levels with separate concurrency limits "so that requests assigned to different priority levels cannot starve each other"; within a level "a fair-queuing algorithm prevents requests from different flows from starving each other". Queueing uses shuffle sharding; `queues = 1` disables fair queuing. Levels have nominal concurrency shares and can lend and borrow within bounds ([docs](https://kubernetes.io/docs/concepts/cluster-administration/flow-control/)). The design uses virtual time and virtual finish times, and is work-conserving ([KEP-1040](https://github.com/kubernetes/enhancements/blob/master/keps/sig-api-machinery/1040-priority-and-fairness/README.md)).
- **Linux EEVDF**: distributes CPU "equally among all runnable tasks with the same priority" by tracking per-task lag; picks the eligible task (lag >= 0) with the earliest virtual deadline; decaying lag stops tasks gaming the system by sleeping ([kernel docs](https://docs.kernel.org/scheduler/sched-eevdf.html)). Weights (niceness) change the share, not eligibility.
- **vLLM**: `--scheduling-policy priority` handles requests "based on given priority (lower value means earlier handling) and time of arrival deciding any ties" ([`config/scheduler.py` L201-207](https://github.com/vllm-project/vllm/blob/b859e6d01b3101ced422c1fa5de7059c3beb8f3e/vllm/config/scheduler.py#L201-L207)); the queue is a heap on `(priority, arrival_time)` ([`request_queue.py` L132-157](https://github.com/vllm-project/vllm/blob/b859e6d01b3101ced422c1fa5de7059c3beb8f3e/vllm/v1/core/sched/request_queue.py#L132-L157)). I found no aging in that file.
- **AI Horde**: strict priority by balance (section 4), also no aging.
- **barnraise today** (spec 10): per-key round-robin, "deficit round-robin with equal weights", maximum wait 60 s, per-key cap 64, "Weights per key ... are an obvious extension".

### Recommended approach (judgement)

**Weighted deficit round-robin over keys, with points setting a bounded weight.** Each key with waiting jobs gets a weight `w = 1 + tier` where `tier` is purchased per request or per day and capped (for example `w <= 4`). The dispatcher serves keys in proportion to `w` using a deficit counter (spec 10 already has the unit-cost round-robin; replace "one job per turn" with "`w` jobs per turn"). Properties, all from the fair-queuing sources above:
- A key with weight 1 still gets `1 / sum(w)` of dispatches while it has waiting jobs, so waiting time is bounded by queue depth times the weight sum, not unbounded. This is the APF within-level guarantee, with weights in place of equal shares.
- Priority is purchased as a capped share, not an absolute rank, so there is no starvation without needing aging. The existing `--queue-wait` expiry (60 s) is an upper bound on any wait.
- Points are spent when a request is placed above weight 1 (burn points per request or per priority-minute), not read as a balance. This avoids AI Horde's "highest balance always first" behaviour.
- The owner's own key has no limits (glossary) and can keep the highest weight.

If a simpler variant is wanted for v1: strict priority with aging (effective priority = `tier + wait_seconds / T`), which has no fairness guarantee between equal tiers; I do not recommend it since the code already has per-key fairness.

---

## 6. Deterministic simulation in Rust

### Facts

- **rand 0.10.5** (MIT OR Apache-2.0, MSRV 1.85, published 2026-12-09): `StdRng` is "non-portable: any future library version may replace the algorithm and results may be platform-dependent"; currently wraps `chacha20::ChaCha12Rng`
  ([`src/rngs/std.rs` L15-35, L78](https://github.com/rust-random/rand/blob/0.10.5/src/rngs/std.rs#L15-L35)). `SmallRng` is also non-portable ([reproducibility chapter](https://rust-random.github.io/book/crate-reprod.html)).
- The book's policy: portable items are reproducible across platforms and patch releases; "Minor releases ... may make value-breaking changes to portable items" if motivated and listed in the CHANGELOG; non-portable items opt out of every guarantee. Do not sample `usize` or `isize` directly; floats from transcendental functions in `rand_distr` may differ by platform ([book](https://rust-random.github.io/book/crate-reprod.html)).
- **rand_chacha 0.10.0** (MIT OR Apache-2.0, 2026-11-18) provides `ChaCha8Rng`, `ChaCha12Rng`, `ChaCha20Rng`: "These generators are all deterministic and portable ..., with testing against reference vectors" ([docs.rs](https://docs.rs/rand_chacha/0.10.0/rand_chacha/)).
- `SeedableRng::seed_from_u64`: "Changing the implementation of this function should be considered a value-breaking change", so it may change in a minor release ([rand_core 0.10.1 docs](https://docs.rs/rand_core/0.10.1/rand_core/trait.SeedableRng.html)).
- **tokio 1.54.2** `tokio::time::pause()`: needs the `test-util` feature (not part of `full`; [`tokio/Cargo.toml` L29-40, L84](https://github.com/tokio-rs/tokio/blob/tokio-1.54.2/tokio/Cargo.toml#L84)); requires a `current_thread` runtime and panics otherwise or if already paused; "When time is paused and the runtime has no work to do, the clock is auto-advanced to the next pending timer"; it "only affects the `Instant` type in Tokio, and the `Instant` in std continues to work as normal"; `#[tokio::test(start_paused = true)]` starts paused; `advance(duration)` moves it; a running `spawn_blocking` task inhibits auto-advance
  ([`src/time/clock.rs` L100-167](https://github.com/tokio-rs/tokio/blob/tokio-1.54.2/tokio/src/time/clock.rs#L100-L167)).
- **barnraise today**: 40 uses of `Instant::now`, `SystemTime` or similar in `src/`; `queue.rs`, `pool.rs`, `guard.rs`, `profile.rs` use `std::time::Instant`. `guard.rs` already has `check_at(ip, now)` style functions, and `db::day_start(now: f64)` takes the time as an argument.

### Implications for barnraise (judgement)

- Use `rand_chacha::ChaCha8Rng` (or 12) with an explicit 32-byte seed built by hand from the scenario seed, not `StdRng` and not `seed_from_u64`. Pin `rand_chacha` and `rand_core` with `=` in `[dev-dependencies]` and commit a golden-output test (first 8 numbers for seed 1) so a dependency bump that changes values fails loudly.
- Do not use `rand_distr` floats for anything that decides pass or fail across OSes; sample integers (arrival gaps in milliseconds, model choice by integer weights) and keep `f64` only for display.
- Because the code uses `std::time::Instant`, `tokio::time::pause()` will not move it. For the 20-machine, 500-request simulation, put the clock behind a trait or pass `now` into the pure functions (the `*_at` pattern); `tokio::time` pause is then only for tasks that sleep (fake backends answering after N ms). Turn on `tokio/test-util` in `[dev-dependencies]`; run simulation tests on `current_thread`.
- For the E2E test on one Mac plus 4 simulated machines, fake backends over HTTP (as in `tests/scheduler.rs`) need a real clock; keep E2E on the real clock and keep the 500-request run purely in-process with the virtual clock. **Decision for design.**

---

## Open questions for the design step

1. Does "Load it" mean pull only, or pull and warm the model into memory (extra `/api/generate` with `keep_alive`)? Who owns the warm model's `keep_alive` afterwards?
2. Which "will it fit" rule is canonical: spec 13's `(size + ctx x 0.125 MB) x 1.2 <= free` or Ollama's `weights + KV <= 80 % free`? Whether to compute KV from `/api/show` per model.
3. How is a model's size known for a model no machine has yet? Registry manifest (undocumented protocol) or restrict suggestions to models already in the pool?
4. Free disk before a pull: new fact, new switch? Is "disk" a shared hardware fact or always local?
5. Add `sysinfo` (and `starship-battery`, `objc2-metal`) or keep subprocesses? Impact on MSRV (sysinfo needs 1.95) and binary size.
6. Apple GPU limit: use `recommendedMaxWorkingSetSize` or Ollama's own `/api/ps` numbers as source of truth?
7. llama-server members: support router mode `POST /models/load`, or say "restart manually" for suggestions on single-model servers?
8. Points: per-token weight formula (size exponent), whether `estimated` token counts earn, per-pair and per-key earning caps, and whether any requester debit exists.
9. Points priority: confirm weighted deficit round-robin with capped weight, and whether points are burned per request or per hour of weight.
10. Expiry: lot-based (oldest first) with a daily sweep; is a balance shown to members with the expiry date of the oldest lot?
11. Keys to members migration: existing `key-create` keys that belong to people with machines need linking; which wins when a person has a standalone key and a member key?
12. Simulation clock: trait-injected clock across `pool`, `queue`, `guard`, or only for the new pod and points code?
13. The "1 suggestion per machine per hour" and "hidden 7 days" state: persist in SQLite or memory only (the queue is memory only today)?
