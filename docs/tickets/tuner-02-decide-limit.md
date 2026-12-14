# tuner-02 Pure tune module: memory, parallel limit, mode gate

Size M (2 d) | Depends on: tuner-01 | Status: done

## Why
The parallel limit and the mode switch are the heart of the tuner; as pure functions they are testable without Ollama.

## Scope
- New `src/tune.rs` (`pub mod tune;`): `TuneInput`, `Decision`, `Plan`, `Mode`, `OwnerState`, `TuneCfg`, `decide` (limit rule, tight with hysteresis, advice for the limit), `gate`.
- Uses `fit` for KV per token. No I/O, no clock, no randomness.

## Out of scope
keep-alive and unload rules (tuner-03), applying anything, HTTP, UI.

## Interface
`pub fn decide(&TuneInput, now: f64) -> Decision; pub fn gate(Decision, Mode, &OwnerState) -> Plan;` as in spec 16, module 1.

## Acceptance criteria
1. Tight at `free < reserve`, not tight again only at `>= 1.25 x reserve`; reserve is 2 GiB or 15% (unified), 1 GiB or 10% (discrete GPU).
2. `mem_slots = 1 + floor((free - reserve) / slot_kv)`; `slot_ctx` defaults to 4096 under 10 samples.
3. `P_eff` rule: with 5 samples at n in flight and TTFB median above `1.5 x` the 1-in-flight median plus 0.5 s, the limit does not exceed n-1.
4. Limit is always within 1..ceiling, moves 1 per call, drops to 1 when tight.
5. Hidden free memory: limit unchanged, advice says memory is hidden.
6. Advice `OLLAMA_NUM_PARALLEL=N` only when `mem_slots > P_eff` and slot waits over 5 s; N at most 4.
7. `gate`: Off gives empty plan; Suggest gives no apply and turns actions into advice; Auto passes them; paused, idle-blocked or off schedule gives no actions in any mode.
8. `Decision` has no field for a model option (compile-time: a test that constructs it exhaustively).

## Test plan (write first)
All in `src/tune.rs` `#[cfg(test)]` through `decide` and `gate` only: `tight_edges_and_hysteresis`, `mem_slots_table`, `p_eff_caps_limit`, `limit_within_ceiling_one_step`, `hidden_memory_no_action`, `advice_parallel_command`, `gate_modes_table`, `gate_owner_state`, `decision_has_no_options_field`.

## Dependencies
tuner-01. Spec: [16 machine tuner](../specs/16-machine-tuner.md).

## Risks
- The `P_eff` thresholds (5 samples, 1.5, 0.5 s) are guesses until tuner-11 and tuner-12; they live in `TuneCfg`.
- macOS free memory is not the GPU limit (research gap 5): the rule is conservative by the reserve, not exact.
