# tuner-13 Docs, glossary check, release note (tuner)

Size S (0.5 d) | Depends on: tuner-12 | Status: done

## Why
Members need to know what the tuner may change and how to switch it off.

## Scope
- `README.md`: section "Machine tuner" with the three modes, the list of things Auto may change, and the release note (spare-capacity routing changes placement slightly).
- `docs/specs/16-machine-tuner.md`: Status to built, open questions closed with the founder's answers, record the `keep_alive` route finding.
- `GLOSSARY.md`: wording check only.

## Out of scope
Code.

## Interface
None.

## Acceptance criteria
1. README names the modes exactly Off, Suggest, Auto and says Suggest is the default.
2. README says the tuner never changes Ollama's own settings and never sets context size.
3. Spec 16 has no "Open questions" left unanswered and no "design" status.
4. `grep -rn "max concurrent" README.md` shows only the owner-ceiling explanation.
5. Every link in edited files resolves; `cargo test` unchanged.

## Test plan (write first)
As pod-09: write the grep and link checks as shell commands in the PR description and run them before editing.

## Dependencies
tuner-12. Spec: [16 machine tuner](../specs/16-machine-tuner.md).

## Risks
- README must not promise that the tuner makes Ollama faster; it fits settings to memory and removes avoidable waiting.
