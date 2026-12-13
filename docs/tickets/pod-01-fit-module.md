# pod-01 One fit function, used by the scheduler

Size S (1 d) | Depends on: none | Status: todo

## Why
The **placement** rule and the future **placement suggestion** must agree on "will this **model** load on this **machine**". Today the rule lives inline in `rank_detail`; the pod needs it too (spec 14, module 1).

## Scope
- New `src/fit.rs` (add `pub mod fit;` in `src/lib.rs`): `KvShape`, `Fit`, `fits`.
- `src/pool.rs`: replace the inline `fits` closure in `rank_detail` (about lines 240-248) and delete `FIT_HEADROOM` and `KV_GIB_PER_TOKEN`; the closure keeps choosing the memory (graphics memory, else RAM; total memory for a warm model) and calls `fit::fits`.
- Amend `docs/specs/13-scheduler-v2.md` ("Choosing", step 1): rule becomes `weights + KV(ctx) <= 0.8 x free memory`; note the change from `x 1.2`.
- Release note line in `README.md` (borderline models are no longer placed).

## Out of scope
Reading `/api/show` shapes (pod-02); any pod code; changing what counts as free memory.

## Interface
```rust
pub struct KvShape { pub layers: u32, pub kv_heads: u32, pub head_dim: u32 }
pub enum Fit { Yes, No { need: u64, free: u64 }, Unknown }
pub fn fits(weights: u64, kv: Option<KvShape>, ctx_tokens: u32, free: Option<u64>) -> Fit;
```
KV with a shape = `2 x layers x kv_heads x head_dim x ctx x 2` bytes; without = 0.125 MB per token. `ctx_tokens` 0 counts as 1. Saturating arithmetic. `Unknown` when `free` is `None`.

## Acceptance criteria
1. `fits` returns `Unknown` when `free` is `None`, whatever the other arguments.
2. With a shape, KV bytes equal the formula; without, `ctx x 131072` bytes (0.125 MB).
3. `Yes` exactly when `weights + KV <= 0.8 x free` (boundary value is `Yes`, one byte more is `No` with `need` and `free` filled).
4. No overflow for `u64::MAX` inputs (saturates, returns `No`).
5. `rank_detail` never places a model on a machine that `fits` says `No`; unknown size or profile is still assumed able.
6. All existing `cargo test` results unchanged except the borderline test below, which is updated to the new rule.

## Test plan (write first)
1. `src/fit.rs` unit tests: table of (weights, shape, ctx, free) rows for criteria 1-4, including ctx 0 and `u64::MAX`.
2. `src/pool.rs` tests: the "14 GB model" test near line 2342 is rewritten for 0.8 (a 14 GB model needs 17.5 GB free); add one test that a machine with 12.4 GB free and a 10 GB model is eligible but not at 12.4 GB with 10.1 GB.
3. `tests/scheduler.rs`: no new test; run unchanged to prove no behaviour change for unmeasured sizes.

## Dependencies
None.

## Risks
- Stricter rule (125% vs 120%) changes placement for borderline machines: release note, not hidden.
- Inconsistency (flag, not fixed): spec 14/13 say 0.125 MB per token; code has `KV_GIB_PER_TOKEN = 0.000_125` GiB, which is 0.128 MB. Pick one when writing criterion 2 (this ticket uses 0.125 MB decimal per the spec; confirm).
- Spec 14 `fits` takes one `free`; the warm-model rule (total memory) stays in the caller.
