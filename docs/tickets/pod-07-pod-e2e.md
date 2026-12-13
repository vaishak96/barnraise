# pod-07 E2E: this Mac plus 4 simulated machines

Size S (1 d) | Depends on: pod-06 | Status: todo

## Why
Proves the whole **placement suggestion** loop on a real **pool** with real agents, and that the **owner** stays in control (ADR 0001).

## Scope
- New `tests/pod.rs` (ports 8740-8749 via `tests/common` `bind_free`, serialised through `common::serial()`): 1 pool, 4 agents, 4 fake Ollama-like backends = 9 of 10 ports. "This Mac" is the machine running the test: all processes are local, one agent plays the owner's Mac.
- `tests/common/mod.rs`: `BackendOpts` gains `sizes`, `disk_free`, `pull_ms`; `Cluster` gets `wait_trigger_ms` through `Cfg` (test uses 300 ms).
- Ignored variant `#[ignore]` in the same file, enabled by `BARNRAISE_E2E_OLLAMA=1`: one fake is replaced by this Mac's Ollama at `127.0.0.1:11434`, pulls one small model (default `qwen3.5:0.5b`, override `BARNRAISE_E2E_MODEL`).

## Out of scope
Real second-machine run (this ticket's ignored variant uses only this Mac); simulation (pod-08); UI rendering.

## Interface
No new product interfaces; test helpers only.

## Acceptance criteria
1. With one slow machine, requests that wait over 300 ms produce a suggestion in `/api/state` naming a machine that lacks the model.
2. `pod-load` makes that machine list the model within the test timeout; a request then lands on it.
3. `pod-hide` removes the suggestion and it does not return inside the test's virtual week (clock set via `Cfg`).
4. A second suggestion for the same machine within an hour is not shown.
5. Agent refusals reach the owner: `allow_pull` off (403), concurrent pull (409), small disk (507).
6. The ignored variant passes on a Mac with Ollama and does nothing when the env var is unset.
7. `cargo test` stays green and `tests/pod.rs` needs at most 9 ports.

## Test plan (write first)
1. `tests/pod.rs::suggestion_appears_for_waiting_model` (criterion 1).
2. `::load_it_pulls_and_machine_lists_model` (2).
3. `::not_now_hides_and_hourly_throttle` (3, 4).
4. `::agent_refusals_surface` (5) with three small clusters in sequence, not parallel.
5. `::real_ollama_pull` `#[ignore]` (6).
Write the harness additions first, each with a smoke test.

## Dependencies
pod-06.

## Risks
- Wall-clock tests are slow and flaky: lower trigger to 300 ms, poll with deadlines, never `sleep` for a fixed time.
- All fake processes share the Mac; timing assertions are about ordering, not speeds.
- Flag: `common::serial()` makes tests in a binary run one at a time; budget the runtime.
