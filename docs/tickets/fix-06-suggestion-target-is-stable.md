# fix-06 A shown suggestion keeps its machine

Size S (0.5 d) | Depends on: pod-04 | Status: done

## Why
Source: simulation report, bug 6. Spec 14 rule 4: a visible suggestion keeps showing until acted on. The target machine for a model changed between views (ann, dev, ann) because machines are ranked by free memory, then fewest requests in flight, and the in-flight count changes all the time. A click on a card that has just flipped answers "out of date".

## Scope
- `src/pod.rs` `advise`: for a model, a machine that already has a remembered suggestion for that model (the `memory` list) is tried before the others. The ranking rule is unchanged for models without one.

## Out of scope
Changing how a first suggestion is ranked.

## Acceptance criteria
1. Given a remembered suggestion (machine A, model M) and a ranking that now prefers machine B, `advise` still returns (A, M).
2. If A can no longer take the model (hidden, cannot fit, not accepting) the usual ranking applies.
3. The existing ranking tests pass unchanged.

## Test plan (write first)
`src/pod.rs` unit tests with a `Seen` entry and machines whose in-flight counts swap.

## Risks
- A machine that stays the target while another became much freer: accepted; the owner already saw it.
