# fix-10 A member who never joined is not offered in "Link to member"

Size S (0.5 d) | Depends on: points-02, fix-09 | Status: done

## Why
Source: simulation report, bug 9 (second item). `invite --person ann` makes the person row at invite time. When the invite expires unused the row stays, and the "Link to member" menu fills with people who have no machine. Founder decision 2026-12-14: do not delete those rows; hide people who have no machine and no linked key from the menu.

## Scope
- `src/db.rs`: `Db::people_machines()` counts machines per person.
- `src/pool.rs`: each entry of `people` in the pool state gets `machines` (a number).
- `src/app.js`: the menu lists a person only when `machines > 0` (and still has no live key, as before).

## Out of scope
Deleting people rows; the `key-link` action itself (it still accepts any named person).

## Acceptance criteria
1. A person whose invite was never used has `machines` 0 in the pool state and is not in the menu.
2. A person with a machine has `machines` at least 1.
3. The row is kept.

## Test plan (write first)
`tests/app.rs` `a_member_who_never_joined_is_not_offered_in_the_link_menu`: one joined person, one never-joined person; check `machines` in the state.

## Risks
Older pages do not read `machines`; they keep showing the old menu.
