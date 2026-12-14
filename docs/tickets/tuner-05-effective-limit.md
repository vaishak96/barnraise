# tuner-05 Effective parallel limit replaces max concurrent at admission

Size S (1 d) | Depends on: tuner-02, tuner-04 | Status: todo

## Why
Barnraise admits as many requests as memory and Ollama's real parallelism allow, never more than the owner's ceiling.

## Scope
- Agent admission (`agent.rs` ~542) compares in-flight with the effective limit (`min(ceiling, plan limit)`); `info.max_concurrent` keeps meaning the ceiling and gains `limit`.
- Pool `MemberState` reads `limit` (default: `max_concurrent` when absent).

## Out of scope
UI, hints.

## Interface
`info`: `max_concurrent` (ceiling, unchanged), `limit` (new, `serde(default)`).

## Acceptance criteria
1. Mode Off or Suggest: admission identical to today for every existing test.
2. Auto: a limit below the ceiling is honoured (503 busy when in-flight reaches it).
3. A limit above the ceiling is impossible (property test over random plans).
4. The pool's slot accounting and queue dispatch use `limit`.

## Test plan (write first)
`tests/controls.rs` additions: `limit_below_ceiling_busy`, `limit_never_above_ceiling` (proptest-style loop with fixed seeds, no new dependency); existing `tests/*` unchanged and green.

## Dependencies
tuner-02, tuner-04. Spec: [16 machine tuner](../specs/16-machine-tuner.md).

## Risks
- Pool and agent can briefly disagree about the limit (3 s poll): a 503 busy is already handled by retry; confirm with one test.
