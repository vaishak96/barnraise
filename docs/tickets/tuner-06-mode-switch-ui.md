# tuner-06 My machine: tuner mode switch, advice cards, what the tuner did

Size M (2 d) | Depends on: tuner-04, tuner-05 | Status: done

## Why
The member must choose the mode and see every recommendation and action on their own machine.

## Scope
- `app.rs` My machine: three-way switch (Off, Suggest, Auto), limit sentence, loaded models with time to unload, advice cards ("Do it" for in-scope actions, copyable command for server settings, "Not now" hides 24 h), log of 50 actions.
- Actions `tuner-mode`, `tuner-do {id}`, `tuner-hide {id}` in `POST /api/do/{action}` with the same CSRF, Origin and JSON rules; mode persists in `agent.json`.
- `/api/state` gains `tuner`.

## Out of scope
Owner pool view (tuner-09).

## Interface
`GET /api/state` -> `tuner: {mode, limit, ceiling, loaded:[...], advice:[{id, text, command?, can_do}], log:[...]}`.

## Acceptance criteria
1. Default for a config without the field is Suggest; a non-Ollama backend shows Off with the reason.
2. Changing mode writes `agent.json` and takes effect on the next tick.
3. "Do it" (shown in Suggest, founder answer 2) runs only actions `gate` allows in Auto (limit, keep-alive, one unload, one pre-load) and logs them as manual.
4. "Not now" hides that advice for 24 h across restarts.
5. Texts use glossary words (no "max concurrent" in user-facing text).

## Test plan (write first)
`tests/app.rs`: `tuner_state_default_suggest`, `mode_switch_persists`, `do_runs_one_unload`, `hide_24h`, CSRF/Origin failure cases copied from existing action tests.

## Dependencies
tuner-04, tuner-05. Spec: [16 machine tuner](../specs/16-machine-tuner.md).

## Risks
- Advice that restarts Ollama is text only; the wording must not suggest barnraise can do it.
