# points-01 People table and migration

Size S (1 d) | Depends on: none (built after all pod tickets) | Status: todo

## Why
**Points** belong to a **member**'s **key**, and a **member** is a person, not a **machine**. The database has only machines (`members` table); this ticket adds people without changing behaviour.

## Scope
- `src/db.rs`: `SCHEMA` gains `people`; `ALTER` adds `members.person_id`, `keys.person_id`, `keys.owner` (done in `Db::open` like the existing `fp` column); unique index `keys_person`; meta flag `points_enabled` is not written yet.
- Migration steps in `Db::open`: one owner person; one person per existing machine name (an **own machine** maps to the owner person); `keys.owner = 1` for the live key named `app`; every other key stays an unlinked **guest key**. `Db::reset_key("app", ..)` (line ~329) sets `owner = 1` from then on (the key id changes on every app start, so ownership is a flag).
- `Replica`, `MemberRow`, `KeyRow` (lines ~161-175) gain `people` and the new columns, all `serde(default)`; `export_replica` and `import_replica` copy them.
- New `PersonId` and `KeyId` aliases (`i64`) in `src/db.rs`.

## Out of scope
Linking keys (points-02), points tables (points-04), any use of `person_id` outside the database.

## Interface
```rust
pub type KeyId = i64; pub type PersonId = i64;
Db::people(&self) -> Vec<Person>;                 // Person { id, name, owner }
Db::person_of_member(&self, machine: &str) -> Option<PersonId>;
Db::owner_person(&self) -> PersonId;
```

## Acceptance criteria
1. Opening a database written by the previous release succeeds and changes no existing row.
2. After opening, there is exactly one owner person and one person per machine name; own machines point to the owner person.
3. The key named `app` has `owner = 1` before and after `reset_key("app")`; no other key has it.
4. Opening twice is a no-op (idempotent).
5. `export_replica` then `import_replica` into a fresh database reproduces people and links.
6. An old standby payload without the new fields imports without error.
7. `cargo test` is green with no other behaviour change.

## Test plan (write first)
1. `src/db.rs` test `migrates_previous_release_file`: build a database with the old `SCHEMA` text (kept in the test as a literal), open with the new code, assert criteria 1-4.
2. `src/db.rs` test `reset_key_app_keeps_owner_flag`.
3. `tests/standby.rs` (existing replica test): extend to carry people; plus a payload-without-new-fields case (criterion 6).

## Dependencies
None in code; scheduled after pod-09 (founder: points after pod v1).

## Risks
- Naming (flag): the `members` table holds machines while the glossary **member** is a person; renaming is a separate ticket (spec 15, conflict 3).
- Two machines of one person become two people until `person-merge` (points-02): by design.
- `Key` struct (`src/db.rs:49`) has no `owner` or `person_id` yet; adding fields touches every constructor.
