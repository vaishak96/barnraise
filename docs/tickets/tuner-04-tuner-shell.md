# tuner-04 Tuner shell: tick loop, unload, keep_alive on requests

Size M (2 d) | Depends on: tuner-03 | Status: done

## Why
Make decisions real on one machine, in Auto, with every action reversible within the hour.

## Scope
- First check, written as a test against the real Ollama on this Mac: is `keep_alive` accepted on `/v1/chat/completions`? If not, after a finished request the agent sends a native `/api/generate` with an empty prompt and the value (fallback; open question 4 in spec 16). Record the finding in the spec.
- `trait Ps { loaded_detail; unload; preload }` with an Ollama adapter and an in-memory fake; `Tuner::tick()` run every 5 s from the agent; keep the last `Plan` and a log of 50 actions.
- `keep_alive` injected for the request's model when the plan has one and it is not the default.
- `AgentCfg.tuner_mode` (`serde(default)` Suggest; `--tuner` CLI flag off|suggest|auto) so it can be tested; UI in tuner-06.

## Out of scope
Parallel limit applied (tuner-05), UI, pool hints.

## Interface
```rust
pub trait Ps { async fn loaded_detail(&self) -> Result<Vec<LoadedModel>, PsError>; async fn unload(&self, model: &str) -> Result<(), PsError>; async fn preload(&self, model: &str, keep_alive_s: u32) -> Result<(), PsError>; }
impl Tuner { pub async fn tick(&self); pub fn plan(&self) -> Plan; pub fn log(&self) -> Vec<Action>; }
```

## Acceptance criteria
1. In Auto under pressure exactly one idle model is unloaded per tick window and the log records why.
2. In Suggest and Off nothing is sent to the backend (checked on the fake).
3. No body the agent sends carries `options`, `num_ctx`, `num_batch` or `num_gpu`. Ollama 0.34.0's OpenAI route ignores `keep_alive` (verified), so in Auto the keep-alive goes in one native empty-prompt call after the request; the chat body is untouched.
4. `Ps` failure or unknown memory means no action and a log line.
5. Switching Auto to Off stops the keep-alive calls on the next request.
6. Paused agent: no action.
7. Auto pre-load sends an empty-prompt generate with `keep_alive` and no options; nothing in Suggest or Off.

## Test plan (write first)
`tick_unloads_one`, `suggest_sends_nothing`, `body_never_has_options` (all through the fake backend and manual clock), `ps_error_no_action`, `off_stops_injection`; ignored test `real_ollama_keep_alive_on_v1`.

## Dependencies
tuner-03. Spec: [16 machine tuner](../specs/16-machine-tuner.md).

## Risks
- If the OpenAI-compatible route ignores `keep_alive`, the fallback adds one backend call per request; confirm it is cheap.
- Request forwarding code is shared with other paths (`agent.rs` `proxy`): the change must be small and covered by existing controls tests.
