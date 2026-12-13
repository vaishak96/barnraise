# pod-05 PodService: waits, facts, store, puller

Size M (1.5 d) | Depends on: pod-03, pod-04 | Status: todo

## Why
Connects the pure **virtual pod** logic to the **pool**: records how long **requests** waited, snapshots **machine** facts, remembers what the **owner** hid, and starts the download.

## Scope
- New `src/pod_service.rs` (`pub mod pod_service;`): `PodService`, `Puller`, `SuggestStore`, `Clock`, `facts(&Pool) -> Vec<MachineFacts>` (the only code that reads `Info`).
- `src/db.rs`: `pod_suggestions` table in `SCHEMA`, `impl SuggestStore for Db`, delete rows older than 30 days in `Db::open`. Not part of `Replica`.
- `src/pool.rs`: `Pool` owns an `Arc<PodService>`; `record_wait` called where a queued job finishes (`Waiting::finish`, ~line 1035) and on the 404/503 path (~line 1667); `MemberState` already carries `Info`.
- Production `Puller`: `Pool::call(member, POST, "/barnraise/pull", ..)` (line ~653).

## Out of scope
HTTP routes, UI, metrics (pod-06); simulation (pod-08).

## Interface
```rust
impl PodService {
    pub fn record_wait(&self, w: Wait);
    pub fn view(&self) -> PodView;
    pub async fn load(&self, id: &str) -> Result<(), LoadError>;
    pub fn hide(&self, id: &str) -> Result<(), LoadError>;
}
pub enum LoadError { UnknownSuggestion, MachineGone, Refused(String), Unreachable }
pub trait Puller { async fn pull(&self, machine: &str, model: &str, bytes: u64) -> Result<(), Refusal>; async fn status(&self, machine: &str) -> Option<Pulling>; }
pub trait SuggestStore { fn load(&self) -> Vec<Seen>; fn save(&self, s: &Seen); }
pub trait Clock { fn now(&self) -> Ts; }
```

## Acceptance criteria
1. `record_wait` keeps only the last 10 minutes of waits.
2. `view()` returns the card plus `advise` output with `Seen` applied; calling it marks new suggestions `shown` and persists them.
3. `hide(id)` persists 7-day hiding; it survives reopening the database.
4. `load(id)` re-runs `advise`; a suggestion no longer produced returns `UnknownSuggestion` (stale card).
5. `load` maps agent 403/409/507 to `Refused(reason)`, a dead link to `Unreachable`, a removed machine to `MachineGone`.
6. A successful `load` sets `loaded_at` and makes the machine show `pulling` in `view()` until `status` says done.
7. Opening an existing database from the previous release succeeds (additive table).

## Test plan (write first)
1. `src/pod_service.rs` unit tests with in-memory `Puller`, `SuggestStore`, manual `Clock`: criteria 1, 2, 4, 5, 6.
2. `src/db.rs` test: `pod_suggestions` round trip, reopen persistence, 30-day cleanup, old-schema file opens.
3. `tests/queue.rs`: a queued request that waits 300 ms with trigger 200 ms records one `Wait` (via a `Pool::pod()` accessor).

## Dependencies
pod-03 (agent endpoint to call), pod-04.

## Risks
- Time conversion: `Pool::clock()` is `f64` seconds, `Ts` is u64 ms; centralise the conversion in `Clock`. Flag.
- Hot path: `record_wait` must not take the queue lock or touch SQLite.
- A standby starts with an empty table (documented in spec 14).
- Async trait methods: use a boxed future or `async fn in trait` (edition 2024 is fine).
