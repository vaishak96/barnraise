# fix-01 Load it makes the model servable

Size S (0.5 d) | Depends on: pod-05 | Status: todo

## Why
Source: simulation report of 2026-12-13, bug 1. "Load it" on a suggestion downloads the model on the member machine, but a machine that joined with an explicit model list never adds it to what it shares. The pool still shows the model on the same machines, the card shows the download as loading for ever, and requests for the model keep waiting. Only machines that share all models (`*`) benefit. Founder decision (2026-12-14): Load it also adds the model to that machine's shared list; `allow_pull` is the owner's consent for that.

## Scope
- `src/agent.rs`: when the pool's pull request is accepted on a machine whose shared list is explicit (not `*`), the model name is added to the list (saved in the agent config) so that the next health report lists it. A machine that shares all models changes nothing.
- The model is added when the pull is accepted, so the machine lists it as soon as the backend has it; the existing rule that a model not in the backend is not listed still applies.
- `docs/specs/14-virtual-pod.md`: one as-built line.

## Out of scope
Removing the model from the list again when the download fails or is stopped (the next report simply does not list a model the backend lacks). A new switch in the app. Suggesting only all-models machines.

## Acceptance criteria
1. After Load it on a machine with an explicit list, the machine's shared list contains the model and `GET /v1/models` of the pool lists it once the backend has it.
2. A machine that shares all models keeps `*` and nothing else changes.
3. A machine with `allow_pull` off still refuses the pull and its list does not change.
4. A request for the model is then served by that machine.

## Test plan (write first)
`tests/pod.rs`: a member with `models: ["m1"]` and allow_pull on, the fake backend can pull `big`; Load it; assert the member's list and the pool's model list contain `big`. Second case: allow_pull off, list unchanged.

## Risks
- The owner of the machine did not name the model: allow_pull is the consent, decided by the founder.
- The list is saved to the agent config; a failed save must not fail the pull.
