# tuner-12 E2E on fake backends, then one real-hardware run

Size M (1.5 d) | Depends on: tuner-09, tuner-10, tuner-11 | Status: todo

## Why
End-to-end behaviour on the wire, then confirmation on real Ollama (founder Q7).

## Scope
- `tests/tuner.rs` (ports 8750-8759): pool, 4 agents, fake Ollama with detailed `/api/ps`, `keep_alive` recording, `/api/generate` unload; covers modes, ceiling, one unload under pressure, one pre-load on a hint in Auto, hints, no `options` on the wire.
- `#[ignore]` `BARNRAISE_E2E_OLLAMA=1` on this Mac (Ollama 0.34.0): a script of ~30 small requests twice (tuner Off, then Auto), prints wait, requests per minute, memory (`/api/ps` sizes); asserts nothing reloads that the tuner did not unload.

## Out of scope
A second machine; llama.cpp.

## Interface
None (tests only).

## Acceptance criteria
1. All modes behave as spec 16's table, on the wire.
2. No request body sent by the agent contains `options`.
3. The real run prints a before/after table and logs every tuner action; it is attached to the PR.
4. The real run leaves Ollama with no model loaded by the tuner beyond its keep-alive.

## Test plan (write first)
Fake-backend tests first, in the table order; the real run last, by hand, the founder is told the date (it uses this Mac's memory).

## Dependencies
tuner-09, tuner-10, tuner-11. Spec: [16 machine tuner](../specs/16-machine-tuner.md).

## Risks
- Ollama 0.34.0 behaviour for `keep_alive` on `/v1` and `context_length` in `/api/ps` is verified here for the first time; findings go to the research note.
