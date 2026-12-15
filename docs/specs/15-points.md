# 15 Points: earning, priority, daily limit, key-member linking

Status: built (after the virtual pod, [14](14-virtual-pod.md)). Decisions: [ADR 0002](../adr/0002-points-per-key-no-cash-value.md); sources: [research-virtual-pod.md](../research-virtual-pod.md) (R§n). Terms are those of [GLOSSARY.md](../../GLOSSARY.md). Fair use today: [05](05-fair-use.md); queue today: [10](10-queue.md).

## Purpose

A **member** whose **machines** serve **tokens** to other people earns **points**, counted by the pool and kept on the member's one **key**. Points buy **queue priority** and a higher **daily limit**. They have no cash value, cannot be transferred, belong to one **pool**, and expire after 90 days unused. The **owner** can grant points or turn points off, and is never limited.

**Guest key** (a key not linked to a member; earns nothing, has no points) is in the glossary. **Person** is not a glossary term (see Conflicts).

## Founder decisions this spec implements

- Earned per token served to OTHER people, weighted by model size, counted by the pool. One member = one key = one balance. No points when the requester and the serving machine belong to the same person (Q29, final): the owner's machines earn nothing, and members DO earn from the owner's requests. A daily cap on points earned from any one key.
- The owner key always has weight 4, free: no points are spent (Q31, final).
- Prioritised requests burn a small amount; non-priority requests are free. Priority = weighted round-robin by key, weight capped at 4x a normal key; the existing 60 s queue wait still bounds every wait. Points also buy a higher daily limit.
- No cash value, non-transferable, per pool, 90-day expiry. Owner can grant points or turn points off; the owner's own use is never limited.
- Keys are linked to members in one click, usage carried over; unlinked keys are guest keys that earn nothing.

## Technical choices

| Question (R open q.) | Choice | Why |
|---|---|---|
| Weight formula (q8) | `w = clamp(round(model file GiB), 1, 64)`; `points = ceil(completion_tokens x w / 1000)`. | R§4: Horde's price is near-linear in parameters; file size is what the pool knows (`model_bytes`) and tracks compute. Completion tokens only: prompt length is chosen by the requester and would be a farm lever (Horde clamps context for the same reason). |
| Estimated counts (q8) | Rows whose tokens were estimated, or status other than 200, earn 0. | R§4 (BOINC): do not trust a claim; only the pool's own streaming count of a finished answer counts. |
| Debit of requester (q8) | None. Self-dealing is blocked by rule and bounded by the cap. | ADR 0002 mints on serving only; a transfer system would add fraud surface (R§4). |
| Burn timing (q9) | Per prioritised request that actually enters the queue, not per hour; refunded if it leaves unserved: the points go back into the lots they came out of, so they expire when they would have. | R§5: avoids a held balance meaning permanent top rank (Horde). A request placed at once is free. |
| Weighting algorithm | Weighted fair queuing with virtual finish tags; equal weights reduce to today's round-robin. | R§5 (APF, EEVDF): per-key fairness exists already. Plain "w jobs per turn" does nothing when each key has one waiting job, which is the normal case; tags make a priority job go earlier even then. |
| Ledger shape (q10) | Lots: one row per key, UTC day and source; expiry `day + 90 d`; spending takes the oldest lot first; balance excludes expired lots at read time, a daily sweep only tidies. | R§4: oldest-first expiry needs lots. Daily lots keep rows few (a lot may expire up to 24 h early; documented). Read-time exclusion means correctness never depends on the sweep. |
| Clock (q12) | Pure modules take `now: Ts` (unix ms), as in spec 14; same `Clock` adapters. | One simulation clock for both features. |

## Modules

### 1. `points` (pure core plus a store seam)

```rust
pub struct Points<S: PointsStore> { /* store, policy */ }
impl<S: PointsStore> Points<S> {
    pub fn apply(&self, cmd: Cmd, now: Ts) -> Result<Outcome, Refusal>;   // one transaction
    pub fn view(&self, key: KeyId, now: Ts) -> KeyPoints;                  // balance, expiry, today's boost
}
pub enum Cmd {
    Earn(Served),                          // after a finished answer
    Priority { key: KeyId },               // a request is about to queue with priority
    Refund { key: KeyId, burned: Vec<Burn> }, // that request left the queue unserved; `burned` is what Priority took
    BuyLimit { key: KeyId, tokens: u64 },  // raise today's daily limit
    Grant { key: KeyId, points: i64, note: String },   // owner; negative claws back
    SetEnabled(bool),                      // owner: turn points off or on
}
pub enum Outcome { Earned(u64), Skipped(Skip), Tier(Tier), Burned(Vec<Burn>), Refunded, Bought { points: u64 }, Granted, Set }
pub enum Skip { Off, SelfServed, OwnerMachine, GuestServer, Estimated, NotServed, CapReached }
pub enum Tier { Normal, Priority }               // Tier::weight(): 1 or 4, the only place 4 appears
pub enum Refusal { UnknownKey, Guest, Insufficient { have: u64, need: u64 }, Off, OverMax, NoLimit }
pub struct Served { usage_id: i64, requester: Who, server: Who, model_bytes: Option<u64>,
                    completion_tokens: u32, estimated: bool, status: u16 }
pub struct Who { key: Option<KeyId>, person: Option<PersonId>, owner: bool }   // resolved by the caller
pub struct KeyPoints { balance: u64, oldest_expiry: Option<Ts>, earned_today: u64, boost_today: u64, enabled: bool }
```
Rules in `decide(book, cmd, now) -> Result<Vec<Event>, Refusal>` (internal, no I/O, used by its own tests):
- **Earn** `Skipped` unless all hold: points on; status 200; not estimated; `completion_tokens >= 1`; server is a linked member machine (`server.key` set, not owner machine: `OwnerMachine`; none: `GuestServer`); requester is not the same person as the server (`SelfServed`; also same key). Requester may be a guest key or the owner's key (it is "another person"). Then `p = ceil(tokens x w / 1000)`, reduced to what is left of the daily cap for this (earner, requester key, UTC day) pair (`PER_KEY_DAILY_CAP`, default 2000); 0 left is `CapReached`. Idempotent per `usage_id`.
- **Priority**: owner key gets `Tier::Priority` free. Guest key: `Tier::Normal` (no refusal; the request just does not jump). Linked key with `balance >= PRIORITY_BURN` (default 2): burn that, oldest lot first, `Tier::Priority`; else `Tier::Normal`. Points off: always `Normal`.
- **BuyLimit**: cost `ceil(tokens / 500)` points; refused for guests (`Guest`), when off, when insufficient, or when today's boost would pass `2 x daily_tokens` of the key (`OverMax`). A key with no daily limit is refused with `NoLimit` ("this key has no daily limit, so there is nothing to raise") and no points are spent. The boost applies for the current UTC day only.
- **Grant**: owner only (the HTTP layer enforces); creates a `grant` lot expiring in 90 days; negative values consume oldest lots down to 0 and never below.
- Invariants: balance never negative; `earned - burned - bought - expired + granted + refunded = balance` per key (a test property); nothing moves between keys; amounts are integers; the owner's key never holds points (`Earn` skips it as a server, there is no owner machine key).
Error modes: `Refusal` is returned to callers as 402 (`Insufficient`), 403 (`Guest`, `Off`), 422 (`OverMax`, `NoLimit`); a `StoreError` (SQLite busy or full) fails the command and, for `Earn`, is logged and the answer is not affected (the client already has it; the missed credit is counted in `barnraise_points_store_errors_total`).

**Seam and adapters.**
```rust
pub trait PointsStore {
    fn book(&self, key: KeyId, now: Ts) -> Book;                 // unexpired lots, earned-today per requester key, boost
    fn commit(&self, key: KeyId, events: &[Event]) -> Result<(), StoreError>;   // atomic; idempotent on usage_id
    fn enabled(&self) -> bool;
}
```
Adapters: `Db` (SQLite, one transaction, the `usage` row and the lot update commit together on `Earn`) and `MemStore` (simulation and unit tests). Two adapters, so the seam is real. `sweep(now)` (delete expired and empty lots, write `expire` events) is a method of the SQLite adapter run once a day by the pool; it is not part of the interface.

### 2. `queue` weights (spec 10 amendment)

```rust
Queue::push(key, job, weight: u32 /* clamped 1..=4 */, now, cap) -> Result<(id, rx), Full>
```
Each waiting job carries a finish tag: `tag = max(v, last_tag[key]) + 12 / weight`, where `v` is the start of the job served last (so a key that arrives into a backlog is next in line, and a priority job goes earlier even when every key has one waiting job). `grant_next` serves the placeable job with the smallest tag (ties by id), as today skipping jobs that cannot be placed. Properties: equal weights give today's round-robin; a backlogged key of weight 4 gets four times the grants of a backlogged key of weight 1; a weight-1 key still gets `1 / sum(weights)` of grants, so waits stay bounded by depth times the weight sum and, above all, by `--queue-wait` (60 s), which is unchanged. The queue never calls `points`: the weight arrives with the job (locality: the queue stays in memory, pure, and free of database locks). `Tier::weight()` is the only source; the cap of 4 is asserted in `push` and in tests.

### 3. `people` (keys linked to members)

A **member** is a row in `people`; machines point to it. SQLite keeps calling machines `members` (see Conflicts).
```rust
Db::link_key(key: KeyId, person: PersonId) -> Result<(), LinkError>;     // one click in the app
Db::unlink_key(key: KeyId) -> Result<(), LinkError>;
pub enum LinkError { NoSuchKey, Revoked, PersonHasKey, KeyAlreadyLinked, OwnerPerson, HasPoints }
```
Rules: one key per person and one person per key; an owner person cannot be linked; a revoked key cannot be linked. A key's link is permanent once it holds points: `unlink_key` fails with `HasPoints` unless the balance is 0 (otherwise relinking would move points between people). Usage rows keep their `key_id`, so linking carries usage over unchanged; there is no backfill of points for earlier serving.

## Data (additive migration)

```sql
CREATE TABLE IF NOT EXISTS people(id INTEGER PRIMARY KEY, name TEXT UNIQUE NOT NULL, owner INTEGER NOT NULL DEFAULT 0, created REAL NOT NULL);
-- members(machines): ALTER ADD person_id INTEGER;  keys: ALTER ADD person_id INTEGER, ADD owner INTEGER NOT NULL DEFAULT 0;
CREATE UNIQUE INDEX IF NOT EXISTS keys_person ON keys(person_id) WHERE person_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS points_lot(id INTEGER PRIMARY KEY, key_id INTEGER NOT NULL, day INTEGER NOT NULL, source TEXT NOT NULL,
  amount INTEGER NOT NULL, remaining INTEGER NOT NULL, expires INTEGER NOT NULL, UNIQUE(key_id, day, source));
CREATE TABLE IF NOT EXISTS points_cap(key_id INTEGER NOT NULL, from_key INTEGER NOT NULL, day INTEGER NOT NULL, earned INTEGER NOT NULL,
  PRIMARY KEY(key_id, from_key, day));
CREATE TABLE IF NOT EXISTS points_event(id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, key_id INTEGER NOT NULL, kind TEXT NOT NULL,
  delta INTEGER NOT NULL, usage_id INTEGER, note TEXT);        -- burn, refund, buy, grant, expire; audit only
CREATE TABLE IF NOT EXISTS points_boost(key_id INTEGER NOT NULL, day INTEGER NOT NULL, tokens INTEGER NOT NULL, PRIMARY KEY(key_id, day));
-- usage: ALTER ADD points INTEGER (the amount this answer earned; NULL = not earned). Idempotency: earn only if NULL.
-- meta: points_enabled = '1' | '0'
```
Migration, run in `Db::open` like the existing `fp` column: (1) create tables; (2) one owner person; (3) one person per existing machine name (`own` machines map to the owner person); (4) set `keys.owner = 1` on the live key named `app`, and set it in `reset_key("app")` from then on (the secret is new on every app start but the row and its id are kept, so usage stays under one id; ownership is also a flag); (5) all other keys stay unlinked guest keys. Nothing is deleted. `points_enabled` defaults on once the feature ships. `Replica` gains `people`, `points_lot`, `points_cap`, `points_boost`, `points_event` and the new columns, all `serde(default)`; a standby writing its own rows uses `STANDBY_ID_BASE` for `points_lot.id` and `points_event.id`.

## HTTP, CLI and app

- Client (Bearer key): `GET /v1/barnraise/points` returns `KeyPoints`; `POST /v1/barnraise/points/limit {"tokens": n}` buys; the header `X-Barnraise-Priority: 1` asks for priority and is answered with `x-barnraise-priority: unused|used|unavailable|off` on every request that asked: `unused` when the request was placed at once (nothing is burned), the others when it had to queue. `/v1/chat/completions` limit check uses `daily_tokens + boost_today`; the owner key skips it.
- Owner app actions in `POST /api/do/{action}`: `key-link {key_id, person}`, `key-unlink`, `person-merge {from, to}` (join two people when one member has several machines), `points-grant {key_id, points, note}`, `points-set {enabled}`. `GET /api/state` adds `people[]` and per key `points`, `linked_to`.
- Invites carry an optional member name (`invite {person}`); a machine that joins with it belongs to that person, else to a new person named after the machine. `--own` with a member name other than the owner's own person is refused (an own machine belongs to the owner); naming the owner's person is the same as naming no one. A person row made by an invite that was never used is kept, but the pool state gives it `machines: 0` and the menu leaves it out.
- UI. Keys table: a guest key shows "Guest" and a **Link to member** menu listing members who have a machine and no key; a linked key shows the member and its points. Pool tab: "Points are on / off" switch and a Grant box. Member view (`/pool/overview`): "Your points N, M expire on DATE, earned today". Ask: a "Priority" checkbox and a "Raise today's limit" button, both disabled with a reason when unavailable. New member join ends with "ask the owner for a key" or, for an owner-created invite, a key created for that member.
- CLI: `barnraise keys link ID MEMBER`, `barnraise points [list|grant|on|off]`.
- Metrics: `barnraise_points_earned_total`, `..._burned_total`, `..._refunded_total` (both only grow; net burn is the difference, fix-05), `..._skipped_total{reason}`, `..._store_errors_total`.

## How tests drive it

- **Unit**: `decide` per rule (each `Skip`, cap arithmetic, oldest-first burn, expiry at exactly 90 days, negative grant floor, refund, boost cap); queue tag tests (equal weights equal to today's round-robin tests, 4x share, no starvation of weight 1, unplaceable jobs skipped); migration test on a database file written by the previous release.
- **E2E** (`tests/points.rs`, ports 8740-8749): pool plus 3 fake machines; member A serves a request sent by a guest key and earns; A serving A's own key earns nothing; owner key earns nothing for the owner machine; linking a key keeps its usage; a priority request under load goes before a normal one and burns 2; off switch; grant; the buy-limit path changes a 429 into 200.
- **Simulation** (shared harness with spec 14, `ChaCha8Rng`, virtual clock, 20 machines, 500 requests, plus a 120-day idle jump): real `Points<MemStore>` and `Queue`. Checks: conservation per key; a collusion pair is capped per day; no points to self or guest servers; 90-day expiry at the virtual date; share of grants within 10 % of the weight ratio under backlog; the weight-1 key's p99 wait stays below the queue-wait limit; same seed gives the same result; golden file.

## Rollout and compatibility

- Releases in order: schema and linking first (no behaviour change), then earning (shows balances, nothing to spend), then priority and limit purchase. Each is behind `points_enabled`.
- Old pools and agents: no wire change except the optional `Replica` fields; standbys on the older version ignore them and lose points on failover until updated (release note).
- Existing keys keep working unchanged as guest keys; no member is penalised for lacking a key.
- Weights change spec 10's "Fair share" rule; spec 10's text is amended by the weighting ticket.

## Conflicts and decisions

1. Fixed: the glossary now says **Queue priority** is "a larger share of turns", which is the weighted share the founder asked for.
2. Decided (Q29, final): no points when the requester and the serving machine belong to the same person; the owner's machines earn nothing; members DO earn from the owner's requests.
3. **Naming.** The `members` table holds machines and the glossary's **member** is a person. This spec adds `people` and leaves the table name; renaming it to `machines` is a separate ticket.
4. **Guest key** is defined in the glossary. The amounts (burn 2, cap 2000 a day per requester key, 500 tokens per point, boost at most 2x) are constants in `src/points.rs`; the fixed-seed simulation (`tests/sim_points.rs`) checks them and was not a reason to change any.
5. Decided (Q31, final): the owner key always has weight 4, free (no points spent).

## Out of scope

Cash value, transfers, cross-pool balances, requester debit, automatic purchases, per-model prices set by owners, backfill of past serving, leaderboards, points on the standby while the primary is up, refunds of bought limit, rate tuning by the owner.

## Ticket outline (ordered, each independently shippable)

1. Migration and `people`: tables, owner flag, one person per machine, `Replica` fields, migration test. (none; 1 d)
2. Key-member linking: `link_key`, `unlink_key`, invites with member name, `person-merge`, CLI, Keys table menu. (1; 1.5 d)
3. Weighted queue: finish tags, `push(weight)`, amend spec 10, tests; weights all 1 in production. (none; 1 d)
4. `points` core: `decide`, `MemStore`, `SqlitePoints`, lots, cap, expiry, sweep; unit tests. (1; 2 d)
5. Earning in the answer path: build `Served`, `Earn` beside `record_usage`, metrics, Skip counters. (2, 4; 1 d)
6. Member and owner views: `/v1/barnraise/points`, overview card, Keys column, owner grant and off switch. (5; 1.5 d)
7. Priority: header, `Priority` and `Refund`, tier into the queue, owner key weight, Ask checkbox. (3, 5; 1.5 d)
8. Daily limit purchase: `BuyLimit`, quota check with boost, Ask button. (5; 1 d)
9. E2E `tests/points.rs`. (7, 8; 1 d)
10. Simulation checks, shared harness from spec 14 ticket 8, golden file. (7, 8; 1.5 d)
11. Docs: README, spec 05 and 10 amendments, glossary entries, release notes. (9, 10; 0.5 d)

## As built

- A sharded model is answered by several machines at once, so nobody earns points for it. The founder decided to keep this rule.
- The "Raise today's limit" button on the Ask tab buys 1000 tokens of limit (2 points) for each click. The founder decided to keep it. The route takes any whole number of tokens.
- A named invite does not make a key. The owner clicks "Create key for NAME" in the Keys table; the key is linked to that member, its secret is shown once (only its hash is stored), and the owner sends it. The member view says "Ask the owner for a key" until the member has one.
- The 4 times share holds while both keys are backlogged (always something waiting). A key that sends less than its share, or whose requests are placed at once, simply uses less; the surplus goes to the others. A place that frees up goes to the job with the smallest tag; the queue no longer tries later jobs of a kind that has just found no place (fix-02), which had let a place freed during the scan go to a lower-ranked job and cut the measured share to about 2 times.
- The owner's key cannot be linked to a member (`key-link` answers 400, fix-03); it never holds points.
- `/metrics` keeps the counters of revoked keys; a failed answer (for example one that broke mid-stream) is in the ledger but not in the request counters, which count answered requests (fix-05).
- "Create key for NAME" on a member who already has a key answers "NAME already has a key"; a name clash says "a key named X already exists" (fix-07).
- A refund is written to `points_event` as `refund` (it used to leave no row, or a `grant` row when the points came from a grant), so burns and refunds add up to the balance change (fix-08).
