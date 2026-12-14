# fix-03 The owner key cannot be linked to a member

Size S (0.5 d) | Depends on: points-02 | Status: done

## Why
Source: simulation report, bug 3. The owner's key is never a member's key and must never hold points (spec 15, People). `key-link` with the owner key and a member returned 200; the key then carried a points object and the member could no longer get a key of their own. Founder decision (2026-12-14): block it, with a clear refusal.

## Scope
- `src/db.rs`: `link_key` refuses a key whose `owner` flag is set, with a new `LinkError::OwnerKey` ("the owner's key cannot be linked to a member").
- The app and the CLI already show the error text of `LinkError`; no other change.

## Out of scope
Unlinking or repairing a database where it already happened (`key-unlink` works as before).

## Acceptance criteria
1. `key-link` with the owner key returns 400 and the text above; the key stays unlinked and carries no points.
2. Linking any other key behaves as before.
3. `LinkError` has the new variant and the unit test for each variant covers it.

## Test plan (write first)
`src/db.rs` unit test for the variant; `tests/app.rs`: `key-link` of the owner key through the app API, assert 400 and the text, state shows no `linked_to` and no points on the owner key.

## Risks
A `match` on `LinkError` elsewhere must handle the new variant (the compiler finds them).
