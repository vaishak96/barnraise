# pod-02 Agent facts and per-fact share switches

Size M (1.5 d) | Depends on: pod-01 | Status: done

## Why
The **virtual pod** needs more **shared hardware facts** (chip, free disk) plus the backend kind and model shapes, each with its own switch, so a **member** controls exactly what the pool learns.

## Scope
- `src/profile.rs`: add `chip: Option<String>` (`sysctl -n machdep.cpu.brand_string`, `/proc/cpuinfo` "model name") and `free_disk_gb: Option<f64>` (`df -Pk <models dir>`, parser `parse_df_kb`), re-read at most every 30 s like free memory.
- `src/backend.rs`: `Backend::shape(model) -> Option<KvShape>` from Ollama `/api/show` (`model_info`), cached per model digest; `Backend::models_dir()` hint (`OLLAMA_MODELS` or default).
- `src/agent.rs`: `AgentCfg.share: Share {cores, chip, memory, free_memory, gpu, power, disk}` (serde default all true; `share_profile=false` still masks everything); `shared_profile(cfg)` is the only place that masks; `info()` (line ~311) adds `backend`, `model_shapes`.
- `src/pool.rs` `Info`: add `backend: String`, `model_shapes: HashMap<String, KvShape>` (serde default). `src/app.rs` (line ~606, ~939) and `src/app.js` (My machine, lines ~356, ~443): list of seven switches.
- `tests/common/mod.rs`: fake backend answers `/api/show` and returns sizes in `/api/tags`.

## Out of scope
`allow_pull` and pull endpoints (pod-03); using the facts in the pool (pod-04/05).

## Interface
```rust
pub struct Share { pub cores: bool, pub chip: bool, pub memory: bool, pub free_memory: bool, pub gpu: bool, pub power: bool, pub disk: bool }
pub fn shared_profile(cfg: &AgentCfg) -> Option<Profile>;   // masks each unshared fact to None
```

## Acceptance criteria
1. `/barnraise/info` of an unchanged config still lists the old fields; new fields appear (`backend`, `model_shapes`, `profile.chip`, `profile.free_disk_gb`).
2. Turning one switch off removes only that fact from `info`; others remain.
3. `share_profile = false` / `--no-profile` removes all facts; a config with no `share` block reads as all on.
4. My machine lists exactly the facts in `info` (same masking function).
5. `model_shapes` is read once per digest (second `info` call makes no `/api/show` request).
6. An old agent's `info` (no new fields) still parses in the pool (`serde(default)`).
7. Unreadable facts are absent, never guessed.

## Test plan (write first)
1. `src/profile.rs`: `parse_df_kb` and chip parser tests on captured macOS and Linux output.
2. `src/agent.rs`: `shared_profile` masking table, one test per switch, plus the legacy config.
3. `tests/app.rs` (extend the share/not-share test): My machine JSON lists the seven switches and matches `info`.
4. `tests/misc.rs`: `Info` parse test with and without new fields.
5. `tests/common/mod.rs` first: `/api/show` fake; then a counting test that `/api/show` is hit once.

## Dependencies
pod-01 per spec 14 outline (only for ordering: no code from `fit` is used; it can start in parallel).

## Risks
- Existing `profile_shared` boolean in the app JSON must stay for the current UI until the new list replaces it.
- Mapping to existing fields (flag): "memory" = `ram_gb`; "free_memory" = `free_gb`; "gpu" = `gpu`, `vram_gb`, `unified_memory`; "power" = `on_ac`, `battery_pct`. Confirm.
- Pool cannot tell hidden from unreadable (by design).
