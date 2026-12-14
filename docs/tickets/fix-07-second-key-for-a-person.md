# fix-07 A second "Create key for" gives a plain message

Size S (0.5 d) | Depends on: points-06 | Status: todo

## Why
Source: simulation report, bug 7. Pressing "Create key for bob" twice answers `cannot create key: UNIQUE constraint failed: keys.name`.

## Scope
- `src/db.rs`: `Db::person_has_key(person)` (a live key linked to the person).
- `src/app.rs` `key-create-for`: refuse before creating when the person has a key: "<name> already has a key"; a name clash with another key says "a key named X already exists" instead of the SQL text.

## Out of scope
Rotating a member's key.

## Acceptance criteria
1. The second "Create key for bob" returns 400 "bob already has a key" and creates no row.
2. A name clash returns a plain sentence without "UNIQUE".
3. The first call works as before.

## Test plan (write first)
`tests/app.rs`: extend the existing key-create-for test: second call returns 400 and the body has no "UNIQUE" and says the member has a key.

## Risks
None.
