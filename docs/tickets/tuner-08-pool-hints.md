# tuner-08 Pool hints: keep hot, release cold

Size M (2 d) | Depends on: tuner-04, tuner-07 | Status: todo

## Why
Keep popular models loaded on enough machines and give back memory held by rarely used ones, across the pool.

## Scope
- `balance::plan` (pure) and `TunerService` (pool): demand per model from existing waits and request records; send hints each poll through `HintSink` to machines in Suggest or Auto.
- Agent: `POST /barnraise/tune` (authenticated like `/barnraise/info`); hints stored with a 60 s expiry and passed to `decide` as `TuneInput.hints`; Off ignores them (403).

## Out of scope
Loading a model nobody asked for; downloads.

## Interface
`pub fn plan(&[MachineView], &[ModelDemand], &BalanceCfg, now: f64) -> Vec<Hint>;` `POST /barnraise/tune {hints:[{model, kind, until}]}` -> 204 | 403 off | 422.

## Acceptance criteria
1. `copies_wanted = clamp(ceil(per_min x service_s / 60 / (0.7 x mean_limit)), 1, 3)`; fewer loaded copies gives `KeepHot` to holders.
1b. If copies are still short, `KeepHot` also goes to Auto machines that list the model, have it unloaded and the most `spare`, one per poll (the agent decides whether it pre-loads; founder answer 1).
2. A model with no request in 30 min and loaded on an Auto machine gets `Release`.
3. A waiting model that is installed but does not fit on a machine gets `Release` for that machine's idle cold models when that makes it fit; never for one with in-flight work.
4. No hint for Off machines, for models not listed there, or ever as a download.
5. Hints expire in 60 s; repeated hints do not stack.
6. A Suggest machine shows the hint as advice; Auto applies it; both only through `decide`/`gate`.

## Test plan (write first)
`plan` unit tests per criterion in `src/balance.rs`; `tests/tuner.rs` (ports 8750-8759): `hint_applied_in_auto`, `hint_advice_in_suggest`, `hint_refused_in_off`.

## Dependencies
tuner-04, tuner-07. Spec: [16 machine tuner](../specs/16-machine-tuner.md).

## Risks
- Pre-loading is allowed (founder answer 1) but only through `decide`: a wrong hint costs a load, so tuner-11 counts pre-loads and reloads.
