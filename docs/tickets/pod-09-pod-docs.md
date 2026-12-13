# pod-09 Docs, glossary, release note for the virtual pod

Size S (0.5 d) | Depends on: pod-07, pod-08 | Status: todo

## Why
Members must know what the **owner** can ask their **machine** to do (download a **model**) and how to switch it off.

## Scope
- `README.md`: a short section "The pool as one computer" and the consent step: "Allow the pool to download models here" (on for new joins, off for older configs), plus the release note on the 0.8 fit rule.
- `docs/specs/14-virtual-pod.md`: change "Status: design" to "Status: built", remove "Proposed addition to the glossary", keep decisions Q29-Q32 as final.
- `docs/specs/13-scheduler-v2.md`: confirm the pod-01 amendment text.
- `GLOSSARY.md`: **Pod card** and **Placement suggestion** already exist; check wording only (see risks).

## Out of scope
Any code; points docs (points-11).

## Interface
None.

## Acceptance criteria
1. `README.md` names the setting exactly "Allow the pool to download models here" and says where it is (My machine).
2. Spec 14 has no "open", "proposed" or "confirm" wording left for Q29-Q32 or the glossary.
3. `grep -rn "Let the pool owner" docs README.md` finds nothing.
4. Every link in the edited files resolves (checked with a link script or by hand).
5. `cargo test` is unchanged (docs only).

## Test plan (write first)
Docs have no unit tests. First write the checks as shell commands in the PR description and run them before editing:
1. `grep -n "Proposed addition" docs/specs/14-virtual-pod.md` (must be empty after).
2. `grep -rn "Let the pool owner" docs README.md` (must be empty).
3. A link check over `docs/**/*.md` and `README.md`.

## Dependencies
pod-07, pod-08.

## Risks
- Inconsistency (flag): spec 14 and spec 15 call **Pod card** and **Guest key** "proposed glossary additions" but `GLOSSARY.md` already defines them. Also spec 15 conflict 1 says the glossary says "nearer the front" for **Queue priority**; the glossary already says "a larger share of turns".
- README must not promise automatic loading (ADR 0001).
