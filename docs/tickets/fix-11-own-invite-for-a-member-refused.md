# fix-11 An own invite for someone who is not the owner is refused

Size S (0.5 d) | Depends on: points-01 | Status: done

## Why
Source: simulation report, bug 9 (third item). `invite --own --person ann` made an own machine owned by a non-owner person, an inconsistent state. Founder decision 2026-12-14: refuse it with a plain message. An own machine always belongs to the owner, so `--own` with any `--person` is refused (the owner's name was already refused).

## Scope
- `src/db.rs` `create_invite`, the one place the CLI and the app's `invite` action share: `own` with a person returns "an own machine belongs to the owner: leave out the member name".

## Out of scope
Changing existing rows.

## Acceptance criteria
1. CLI `invite --own --person ann` exits non-zero with the message and creates no invite and no people row.
2. The app `invite` action with `own` and `person` returns 400 with the same text.
3. `--own` alone and `--person` alone work as before.

## Test plan (write first)
`tests/app.rs` `an_own_invite_for_a_member_is_refused`: 400, plain text, no `ann` in people; the two valid forms still work.

## Risks
None.
