# points-02 Link keys to members

Size M (1.5 d) | Depends on: points-01 | Status: todo

## Why
A **member** has exactly one **key**; today owners create keys with `key-create` and members paste one in. Linking makes a **guest key** a member's key, usage carried over.

## Scope
- `src/db.rs`: `link_key`, `unlink_key`, `merge_people`, `LinkError`; `create_invite(.., person: Option<&str>)` stores a member name on the invite (new column `invites.person`, `ALTER` in `open`); `consume_invite` and the join path assign the machine to that person, else a new person named after the machine.
- `src/app.rs`: actions `key-link {key_id, person}`, `key-unlink {key_id}`, `person-merge {from, to}`; `invite` action takes `person`; `GET /api/state` adds `people[]` and per key `linked_to`.
- `src/cli.rs` (`Cmd::Keys`, ~line 182 and 1174): `barnraise keys link ID MEMBER`, `keys unlink ID`; `invite --person NAME`.
- `src/app.js`: Keys table shows "Guest" and a **Link to member** menu listing members without a key.

## Out of scope
Points, balances, backfill of earlier serving, renaming the `members` table.

## Interface
```rust
Db::link_key(key: KeyId, person: PersonId) -> Result<(), LinkError>;
Db::unlink_key(key: KeyId) -> Result<(), LinkError>;
pub enum LinkError { NoSuchKey, Revoked, PersonHasKey, KeyAlreadyLinked, OwnerPerson, HasPoints }
```
`HasPoints` is returned once points-04 exists (always allowed before that).

## Acceptance criteria
1. Linking a key to a member makes the key theirs; `keys_with_usage` still returns the same usage totals.
2. One key per person and one person per key: a second link returns `PersonHasKey` or `KeyAlreadyLinked`.
3. A key cannot be linked to the owner person (`OwnerPerson`) or when revoked (`Revoked`).
4. `unlink_key` returns the key to a guest key; with a balance above 0 it fails with `HasPoints`.
5. `person-merge` moves all machines and the key of `from` to `to`; fails if both have keys.
6. An invite created with a member name puts the joining machine on that person.
7. Existing keys remain guest keys and keep working (no behaviour change for requests).

## Test plan (write first)
1. `src/db.rs` tests: each `LinkError` variant; usage unchanged after link; merge rules.
2. `tests/app.rs`: `key-link` through the app API with CSRF; Keys table JSON shows `linked_to`.
3. `tests/misc.rs`: CLI `keys link` and `invite --person` round trip using the existing `run` helper.
4. `tests/controls.rs`: a linked key still passes quota and routing (no change).

## Dependencies
points-01.

## Risks
- Consequence of ADR 0002: every member needs exactly one key; this ticket only makes it possible, the "key created on invite" flow ships in points-06.
- Relinking must never move points between people: enforced by `HasPoints`.
- `Replica` needs the `invites.person` change only if invites replicate (they do not today; confirm).
