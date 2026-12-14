# tuner-09 Owner Pool tab: tuner row per machine

Size S (1 d) | Depends on: tuner-06, tuner-08 | Status: todo

## Why
The owner needs to see what the tuner does across the pool without changing members' settings.

## Scope
- `/api/state` pool section: per machine mode, limit of ceiling, spare capacity, loaded models, last action, advice waiting; app table below the Pod card with a filter for advice waiting.

## Out of scope
Changing a member's mode; member overview.

## Interface
`pod.machines[].tuner: {mode, limit, ceiling, spare, loaded, last_action, advice_count}`.

## Acceptance criteria
1. The owner cannot change mode (no action exists).
2. A machine on an old agent shows "not reporting".
3. A machine in Off shows mode only, no loaded detail.
4. Members' `/pool/overview` is unchanged.

## Test plan (write first)
`tests/app.rs`: `owner_sees_tuner_rows`, `old_agent_not_reporting`, `off_shows_mode_only`, `member_overview_unchanged`.

## Dependencies
tuner-06, tuner-08. Spec: [16 machine tuner](../specs/16-machine-tuner.md).

## Risks
- Open question 3 (owner viewing a member's tuner log) is not implemented here.
