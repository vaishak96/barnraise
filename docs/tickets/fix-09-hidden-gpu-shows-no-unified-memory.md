# fix-09 A hidden GPU hides unified memory as no value

Size S (0.5 d) | Depends on: pod-02 | Status: done

## Why
Source: simulation report, bug 9 (first item). With the GPU switch off, My machine shows `unified_memory: false`, a value, where every other hidden fact is empty. The other two items of that bug (people rows that stay after an unused invite expires, and an own invite with a member name that creates an own machine for a non-owner) were decided by the founder on 2026-12-14 and are fix-10 and fix-11. Open questions resolved: unused-invite people rows are kept and hidden from the menu (fix-10); an own invite for a non-owner is refused (fix-11).

## Scope
- `src/profile.rs`: `unified_memory` becomes `Option<bool>`; `agent::shared_profile_of` sets it to `None` with the GPU. Older senders that still send a bool keep working.

## Out of scope
The two other items of the report.

## Acceptance criteria
1. With the GPU switch off, `unified_memory` is null in My machine and absent from what the pool stores.
2. With it on, the value is as before.
3. A profile from an older member (bool) still deserialises.

## Test plan (write first)
`tests/pod.rs` or `src/agent.rs` unit test on `shared_profile_of`; a serde test for the bool.

## Risks
- Anything that reads the field must handle `None` (the compiler finds it).
