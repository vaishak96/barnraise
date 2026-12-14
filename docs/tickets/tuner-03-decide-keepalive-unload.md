# tuner-03 Decide: keep-alive from request gaps, one unload when tight

Size M (1.5 d) | Depends on: tuner-02 | Status: todo

## Why
Keep popular models loaded and free memory from idle ones, without any model option.

## Scope
- Extend `tune::decide`: keep-alive per model, unload choice, pre-load choice (founder answer 1), advice for tight memory with nothing to unload and for KV/flash attention/context settings.
- `History` ring type (200 entries, 60 min).

## Out of scope
Applying the plan and sending the pre-load request (tuner-04); pool hints beyond reading them from `TuneInput.hints` (tuner-08 produces them).

## Interface
As spec 16 module 1; `KeepAlive::{Default, Secs(u32)}`.

## Acceptance criteria
1. Under 3 requests in 60 min: `Default`. Else `clamp(2 x p90(gap), 300, 3600)` seconds.
2. Tight caps at 120 s; `KeepHot` hint (not tight) raises to at least 1800 s; `Release` caps at 120 s; never above 3600.
3. Unload only when tight; candidate is idle, unused 60 s or more, served by barnraise in 24 h, in the owner's list; least recently used, ties largest; at most one; none with in-flight work.
4. A model outside barnraise's use is never in the output.
5. Nothing to unload while tight gives the "other programs use memory" advice.
6. Pre-load: only the model of a `KeepHot` hint that is installed, in the owner's list, not loaded, not tight, with `free - need >= reserve`; at most one; never when memory is hidden.
7. Same input and now give the same output on repeated calls and shuffled inputs.

## Test plan (write first)
`keepalive_from_gaps`, `keepalive_tight_and_hints`, `unload_choice_order`, `unload_never_in_flight`, `unload_never_foreign_model`, `tight_without_candidate_advises`, `preload_rules`, `deterministic_under_shuffle`; all in `src/tune.rs` tests.

## Dependencies
tuner-02. Spec: [16 machine tuner](../specs/16-machine-tuner.md).

## Risks
- Unloading a model that a request needs seconds later costs a reload; counted by `reloads_total` (tuner-10) and measured in tuner-11.
