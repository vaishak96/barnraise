# tuner-01 Loaded model details from /api/ps

Size S (1 d) | Depends on: none | Status: done

## Why
The tuner and the pool cannot see CPU spill, loaded context or when a model will unload, because only names are read (research gap 3).

## Scope
- `src/backend.rs`: `loaded()` also reads `size`, `size_vram`, `context_length`, `expires_at` per model; new `loaded_detail() -> Vec<LoadedModel>`; `loaded()` keeps its signature.
- `src/agent.rs`: `/barnraise/info` gains `loaded_detail` (`serde(default)`), sent only when the tuner mode is not Off (until tuner-06 exists the mode is a constant Suggest).

## Out of scope
Any tuner decision, mode setting, UI, pool use of the new field.

## Interface
```rust
pub struct LoadedModel { pub name: String, pub size: u64, pub size_vram: u64, pub context_length: Option<u32>, pub expires_at: Option<f64> }
impl Backend { pub async fn loaded_detail(&self) -> Vec<LoadedModel>; }
```

## Acceptance criteria
1. Missing optional fields (older Ollama, no `context_length`) parse to `None`, never an error.
2. `size_vram < size` is visible to callers (`LoadedModel::spills()`).
3. `expires_at` parsed to seconds since the Unix epoch; a far-future value (keep_alive -1) is kept as is.
4. An old pool reading the new info ignores the field; an old agent's info parses with an empty list.
5. llama-server returns an empty list (not Ollama).

## Test plan (write first)
At the `Backend` seam with the fake backend in `tests/common/mod.rs` (extend its `/api/ps`): `ps_detail_full`, `ps_detail_missing_fields`, `info_old_agent_parses`, `llama_server_empty`.

## Dependencies
none. Spec: [16 machine tuner](../specs/16-machine-tuner.md).

## Risks
- Real Ollama `context_length` is confirmed only by the Go struct (research); the E2E on this Mac (tuner-12) is the first live check.
