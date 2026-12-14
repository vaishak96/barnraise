//! Points: what a member earns by serving other people, and what they buy with it.
//!
//! One place decides every earn, burn, grant and refund. [`decide`] is pure: it looks at a
//! [`Book`] (one key's unexpired lots, what it earned today, its boost) and says what happens
//! as a list of [`Event`]s. [`Points`] runs that against a [`PointsStore`]: [`MemStore`] in
//! tests and the simulation, the SQLite pool database in production. Points belong to one key,
//! have no cash value and move nowhere: nothing in here takes points from one key to give
//! them to another.

use crate::db::{DAY, KeyId, PersonId};
use std::collections::HashMap;
use std::sync::Mutex;

// Times in this module are seconds since the Unix epoch, as `util::now_ts` gives them.

/// Points a prioritised request burns.
pub const PRIORITY_BURN: u64 = 2;
/// Most points one key can earn from one other key in one UTC day.
pub const PER_KEY_DAILY_CAP: u64 = 2000;
/// Tokens of daily limit one point buys.
pub const TOKENS_PER_POINT: u64 = 500;
/// Days an unused point lives.
pub const EXPIRY_DAYS: i64 = 90;
/// Bought extra tokens a day may not pass this many times the key's daily limit.
pub const MAX_BOOST_FACTOR: u64 = 2;

/// The UTC day number of `now`.
pub fn day_of(now: f64) -> i64 {
    (now / DAY).floor() as i64
}

/// When a lot made on `day` expires: the start of the 90th day after it, so a lot may be
/// gone up to 24 hours before its 90th birthday.
pub fn expiry_of(day: i64) -> f64 {
    (day + EXPIRY_DAYS) as f64 * DAY
}

/// Points for `completion_tokens` served by a model of `model_bytes`: `ceil(tokens x w / 1000)`
/// with `w = clamp(round(GiB), 1, 64)`. A model of unknown size weighs 1.
pub fn points_for(completion_tokens: u32, model_bytes: Option<u64>) -> u64 {
    let w = model_bytes.map_or(1, |b| {
        ((b as f64 / (1u64 << 30) as f64).round() as u64).clamp(1, 64)
    });
    (u64::from(completion_tokens) * w).div_ceil(1000)
}

/// Where a lot of points came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    Earn,
    Grant,
    Refund,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Earn => "earn",
            Source::Grant => "grant",
            Source::Refund => "refund",
        }
    }

    pub fn parse(s: &str) -> Option<Source> {
        Some(match s {
            "earn" => Source::Earn,
            "grant" => Source::Grant,
            "refund" => Source::Refund,
            _ => return None,
        })
    }
}

/// What a key is: only a key linked to a member holds points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    Guest,
    Member,
    Owner,
}

/// The two queue shares: a normal key, and one that spent points (or is the owner's).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Normal,
    Priority,
}

impl Tier {
    /// The queue weight. The only place the 4 appears.
    pub fn weight(self) -> u32 {
        match self {
            Tier::Normal => 1,
            Tier::Priority => 4,
        }
    }
}

/// A party to a served request, resolved by the caller.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Who {
    pub key: Option<KeyId>,
    pub person: Option<PersonId>,
    /// The owner's key (for a requester) or the owner's machine (for a server).
    pub owner: bool,
}

/// A finished answer, as the pool counted it.
#[derive(Debug, Clone, Copy)]
pub struct Served {
    pub usage_id: i64,
    pub requester: Who,
    pub server: Who,
    pub model_bytes: Option<u64>,
    pub completion_tokens: u32,
    pub estimated: bool,
    pub status: u16,
}

#[derive(Debug, Clone)]
pub enum Cmd {
    /// After a finished answer.
    Earn(Served),
    /// A request is about to queue with priority.
    Priority { key: KeyId },
    /// That request left the queue unserved; `burned` is what its priority took.
    Refund { key: KeyId, burned: Vec<Burn> },
    /// Raise today's daily limit.
    BuyLimit { key: KeyId, tokens: u64 },
    /// The owner gives points; a negative number takes them back, never below 0.
    Grant {
        key: KeyId,
        points: i64,
        note: String,
    },
    /// The owner turns points off or on.
    SetEnabled(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    Off,
    SelfServed,
    OwnerMachine,
    GuestServer,
    Estimated,
    NotServed,
    CapReached,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Earned(u64),
    Skipped(Skip),
    Tier(Tier),
    /// Priority was paid for with these points.
    Burned(Vec<Burn>),
    Refunded,
    Bought {
        points: u64,
    },
    Granted,
    Set,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    UnknownKey,
    Guest,
    Insufficient {
        have: u64,
        need: u64,
    },
    Off,
    OverMax,
    /// The key has no daily limit, so there is nothing to raise.
    NoLimit,
    /// The store failed (SQLite busy or full); nothing changed.
    Store,
}

/// What the store could not do (SQLite busy or full).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError(pub String);

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One day's points of one source for one key.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Lot {
    pub day: i64,
    pub source: Source,
    pub amount: u64,
    pub remaining: u64,
    pub expires: f64,
}

/// What `decide` needs to know about one key.
#[derive(Debug, Clone)]
pub struct Book {
    pub kind: KeyKind,
    /// The key's daily token limit; 0 means none.
    pub daily_tokens: u64,
    /// Lots that have not expired and still hold points.
    pub lots: Vec<Lot>,
    /// Points earned today from each requesting key (0 for none).
    pub earned_today: HashMap<KeyId, u64>,
    /// Tokens of limit bought today.
    pub boost_today: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebitKind {
    Burn,
    Buy,
    Claw,
}

/// Points a priority request took out of one lot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Burn {
    pub day: i64,
    pub source: Source,
    pub amount: u64,
}

/// A change to one key's book. A store applies a list of them atomically.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Add points to the lot of (`day`, `source`); an earn also counts against the cap for
    /// `from_key` and marks `usage_id` as paid.
    Credit {
        day: i64,
        source: Source,
        amount: u64,
        usage_id: Option<i64>,
        from_key: Option<KeyId>,
        note: Option<String>,
    },
    /// Take points out of one lot.
    Debit {
        day: i64,
        source: Source,
        amount: u64,
        kind: DebitKind,
    },
    /// Raise today's limit by `tokens`.
    Boost { day: i64, tokens: u64 },
}

impl Event {
    /// Points put back where a burn took them from: a credit that no answer, no other key and
    /// no owner note stands behind. A store logs it as a refund.
    pub fn is_refund(&self) -> bool {
        matches!(
            self,
            Event::Credit {
                usage_id: None,
                from_key: None,
                note: None,
                ..
            }
        )
    }
}

pub trait PointsStore {
    /// The book of `key`, or `None` when there is no such key.
    fn book(&self, key: KeyId, now: f64) -> Option<Book>;
    /// Apply `events` to `key` all or nothing; an earn for a `usage_id` already paid does nothing.
    fn commit(&self, key: KeyId, events: &[Event]) -> Result<(), StoreError>;
    fn enabled(&self) -> bool;
    fn set_enabled(&self, on: bool) -> Result<(), StoreError>;
    /// Has this answer already been paid?
    fn earned(&self, usage_id: i64) -> bool;
}

/// A shared store is a store: the pool and its tests hold one behind an `Arc`.
impl<T: PointsStore + ?Sized> PointsStore for std::sync::Arc<T> {
    fn book(&self, key: KeyId, now: f64) -> Option<Book> {
        (**self).book(key, now)
    }
    fn commit(&self, key: KeyId, events: &[Event]) -> Result<(), StoreError> {
        (**self).commit(key, events)
    }
    fn enabled(&self) -> bool {
        (**self).enabled()
    }
    fn set_enabled(&self, on: bool) -> Result<(), StoreError> {
        (**self).set_enabled(on)
    }
    fn earned(&self, usage_id: i64) -> bool {
        (**self).earned(usage_id)
    }
}

impl Skip {
    /// The label of `barnraise_points_skipped_total`.
    pub fn reason(self) -> &'static str {
        match self {
            Skip::Off => "off",
            Skip::SelfServed => "self_served",
            Skip::OwnerMachine => "owner_machine",
            Skip::GuestServer => "guest_server",
            Skip::Estimated => "estimated",
            Skip::NotServed => "not_served",
            Skip::CapReached => "cap_reached",
        }
    }

    pub const ALL: [Skip; 7] = [
        Skip::Off,
        Skip::SelfServed,
        Skip::OwnerMachine,
        Skip::GuestServer,
        Skip::Estimated,
        Skip::NotServed,
        Skip::CapReached,
    ];
}

/// What a member sees about their points.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct KeyPoints {
    pub balance: u64,
    /// How many of the points expire on `oldest_expiry`.
    pub expiring: u64,
    pub oldest_expiry: Option<u64>,
    pub earned_today: u64,
    pub boost_today: u64,
    pub enabled: bool,
}

fn balance(book: &Book) -> u64 {
    book.lots.iter().map(|l| l.remaining).sum()
}

/// Debits that take up to `amount` from the oldest lots first.
fn take(book: &Book, amount: u64, kind: DebitKind) -> Vec<Event> {
    let mut lots = book.lots.clone();
    lots.sort_by(|a, b| {
        (a.expires.total_cmp(&b.expires))
            .then(a.day.cmp(&b.day))
            .then(a.source.as_str().cmp(b.source.as_str()))
    });
    let mut left = amount;
    let mut out = vec![];
    for l in lots {
        if left == 0 {
            break;
        }
        let n = l.remaining.min(left);
        if n > 0 {
            out.push(Event::Debit {
                day: l.day,
                source: l.source,
                amount: n,
                kind,
            });
            left -= n;
        }
    }
    out
}

fn earn(book: &Book, s: Served, enabled: bool, now: f64) -> (Outcome, Vec<Event>) {
    let skip = |why| (Outcome::Skipped(why), vec![]);
    if !enabled {
        return skip(Skip::Off);
    }
    if s.status != 200 || s.completion_tokens < 1 {
        return skip(Skip::NotServed);
    }
    if s.estimated {
        return skip(Skip::Estimated);
    }
    if s.server.owner {
        return skip(Skip::OwnerMachine);
    }
    let Some(earner) = s.server.key.filter(|_| book.kind == KeyKind::Member) else {
        return skip(Skip::GuestServer);
    };
    let same_person = s.server.person.is_some() && s.server.person == s.requester.person;
    if same_person || s.requester.key == Some(earner) {
        return skip(Skip::SelfServed);
    }
    let from = s.requester.key.unwrap_or(0);
    let left = PER_KEY_DAILY_CAP.saturating_sub(book.earned_today.get(&from).copied().unwrap_or(0));
    let pay = points_for(s.completion_tokens, s.model_bytes).min(left);
    if pay == 0 {
        return skip(Skip::CapReached);
    }
    (
        Outcome::Earned(pay),
        vec![Event::Credit {
            day: day_of(now),
            source: Source::Earn,
            amount: pay,
            usage_id: Some(s.usage_id),
            from_key: Some(from),
            note: None,
        }],
    )
}

/// What happens to a key's book under `cmd`. No I/O. `SetEnabled` is not about a key and is
/// handled by [`Points::apply`].
fn decide(
    book: &Book,
    enabled: bool,
    cmd: Cmd,
    now: f64,
) -> Result<(Outcome, Vec<Event>), Refusal> {
    let day = day_of(now);
    match cmd {
        Cmd::Earn(s) => Ok(earn(book, s, enabled, now)),
        Cmd::Priority { .. } => Ok(match book.kind {
            // the owner's key always has weight 4 and pays nothing, even with points off (Q31)
            KeyKind::Owner => (Outcome::Tier(Tier::Priority), vec![]),
            _ if !enabled => (Outcome::Tier(Tier::Normal), vec![]),
            KeyKind::Member if balance(book) >= PRIORITY_BURN => {
                let ev = take(book, PRIORITY_BURN, DebitKind::Burn);
                let burned = ev
                    .iter()
                    .filter_map(|e| match e {
                        Event::Debit {
                            day,
                            source,
                            amount,
                            ..
                        } => Some(Burn {
                            day: *day,
                            source: *source,
                            amount: *amount,
                        }),
                        _ => None,
                    })
                    .collect();
                (Outcome::Burned(burned), ev)
            }
            _ => (Outcome::Tier(Tier::Normal), vec![]),
        }),
        Cmd::Refund { burned, .. } => match book.kind {
            KeyKind::Guest => Err(Refusal::Guest),
            // the owner's priority was free: nothing to give back
            KeyKind::Owner => Ok((Outcome::Refunded, vec![])),
            // each point goes back into the lot it came out of, so it expires when it would have
            KeyKind::Member => Ok((
                Outcome::Refunded,
                burned
                    .into_iter()
                    .map(|b| Event::Credit {
                        day: b.day,
                        source: b.source,
                        amount: b.amount,
                        usage_id: None,
                        from_key: None,
                        note: None,
                    })
                    .collect(),
            )),
        },
        Cmd::BuyLimit { tokens, .. } => {
            if !enabled {
                return Err(Refusal::Off);
            }
            if book.kind != KeyKind::Member {
                return Err(Refusal::Guest);
            }
            if book.daily_tokens == 0 {
                return Err(Refusal::NoLimit);
            }
            if book.boost_today + tokens > MAX_BOOST_FACTOR * book.daily_tokens {
                return Err(Refusal::OverMax);
            }
            let need = tokens.div_ceil(TOKENS_PER_POINT);
            let have = balance(book);
            if have < need {
                return Err(Refusal::Insufficient { have, need });
            }
            let mut ev = take(book, need, DebitKind::Buy);
            ev.push(Event::Boost { day, tokens });
            Ok((Outcome::Bought { points: need }, ev))
        }
        Cmd::Grant { points, note, .. } => {
            if book.kind != KeyKind::Member {
                return Err(Refusal::Guest);
            }
            let ev = if points >= 0 {
                vec![Event::Credit {
                    day,
                    source: Source::Grant,
                    amount: points as u64,
                    usage_id: None,
                    from_key: None,
                    note: Some(note),
                }]
            } else {
                take(book, points.unsigned_abs(), DebitKind::Claw)
            };
            Ok((Outcome::Granted, ev))
        }
        Cmd::SetEnabled(_) => Ok((Outcome::Set, vec![])),
    }
}

/// The points of one pool.
pub struct Points<S: PointsStore> {
    store: S,
    /// One command at a time: a book read and its commit must not interleave.
    lock: Mutex<()>,
}

impl<S: PointsStore> Points<S> {
    pub fn new(store: S) -> Self {
        Points {
            store,
            lock: Mutex::new(()),
        }
    }

    pub(crate) fn store(&self) -> &S {
        &self.store
    }

    /// Run one command as one transaction.
    pub fn apply(&self, cmd: Cmd, now: f64) -> Result<Outcome, Refusal> {
        let _one_at_a_time = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let key = match &cmd {
            Cmd::SetEnabled(on) => {
                return self
                    .store
                    .set_enabled(*on)
                    .map(|()| Outcome::Set)
                    .map_err(|_| Refusal::Store);
            }
            Cmd::Earn(s) => match s.server.key {
                Some(k) => k,
                None => {
                    // no earner: skip without a book (guest or owner machine)
                    let book = Book {
                        kind: KeyKind::Guest,
                        daily_tokens: 0,
                        lots: vec![],
                        earned_today: HashMap::new(),
                        boost_today: 0,
                    };
                    return decide(&book, self.store.enabled(), cmd, now).map(|(o, _)| o);
                }
            },
            Cmd::Priority { key }
            | Cmd::Refund { key, .. }
            | Cmd::BuyLimit { key, .. }
            | Cmd::Grant { key, .. } => *key,
        };
        if let Cmd::Earn(s) = &cmd
            && self.store.earned(s.usage_id)
        {
            return Ok(Outcome::Earned(0));
        }
        let book = self.store.book(key, now).ok_or(Refusal::UnknownKey)?;
        let (outcome, events) = decide(&book, self.store.enabled(), cmd, now)?;
        if !events.is_empty() {
            self.store
                .commit(key, &events)
                .map_err(|_| Refusal::Store)?;
        }
        Ok(outcome)
    }

    pub fn view(&self, key: KeyId, now: f64) -> KeyPoints {
        let enabled = self.store.enabled();
        match self.store.book(key, now) {
            None => KeyPoints {
                enabled,
                ..KeyPoints::default()
            },
            Some(b) => {
                let oldest = b.lots.iter().map(|l| l.expires).min_by(f64::total_cmp);
                KeyPoints {
                    balance: balance(&b),
                    expiring: b
                        .lots
                        .iter()
                        .filter(|l| Some(l.expires) == oldest)
                        .map(|l| l.remaining)
                        .sum(),
                    oldest_expiry: oldest.map(|e| e as u64),
                    earned_today: b.earned_today.values().sum(),
                    boost_today: b.boost_today,
                    enabled,
                }
            }
        }
    }
}

/// An in-memory book of every key: for unit tests and the simulation.
pub struct MemStore {
    state: Mutex<MemState>,
}

struct MemState {
    keys: HashMap<KeyId, MemKey>,
    paid: std::collections::HashSet<i64>,
    enabled: bool,
}

#[derive(Clone)]
struct MemKey {
    kind: KeyKind,
    daily_tokens: u64,
    lots: Vec<Lot>,
    caps: HashMap<(KeyId, i64), u64>,
    boost: HashMap<i64, u64>,
}

impl Default for MemStore {
    fn default() -> Self {
        MemStore {
            state: Mutex::new(MemState {
                keys: HashMap::new(),
                paid: Default::default(),
                enabled: true,
            }),
        }
    }
}

impl MemStore {
    fn st(&self) -> std::sync::MutexGuard<'_, MemState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn add_key(&self, key: KeyId, kind: KeyKind, daily_tokens: u64) {
        self.st().keys.insert(
            key,
            MemKey {
                kind,
                daily_tokens,
                lots: vec![],
                caps: HashMap::new(),
                boost: HashMap::new(),
            },
        );
    }

    /// Every lot of `key`, expired or empty ones too.
    pub fn lots(&self, key: KeyId) -> Vec<Lot> {
        self.st()
            .keys
            .get(&key)
            .map(|k| k.lots.clone())
            .unwrap_or_default()
    }
}

impl PointsStore for MemStore {
    fn book(&self, key: KeyId, now: f64) -> Option<Book> {
        let st = self.st();
        let k = st.keys.get(&key)?;
        let day = day_of(now);
        Some(Book {
            kind: k.kind,
            daily_tokens: k.daily_tokens,
            lots: k
                .lots
                .iter()
                .filter(|l| l.expires > now && l.remaining > 0)
                .copied()
                .collect(),
            earned_today: k
                .caps
                .iter()
                .filter(|((_, d), _)| *d == day)
                .map(|((from, _), n)| (*from, *n))
                .collect(),
            boost_today: k.boost.get(&day).copied().unwrap_or(0),
        })
    }

    fn commit(&self, key: KeyId, events: &[Event]) -> Result<(), StoreError> {
        let mut st = self.st();
        let paid: Vec<i64> = events
            .iter()
            .filter_map(|e| match e {
                Event::Credit { usage_id, .. } => *usage_id,
                _ => None,
            })
            .collect();
        if paid.iter().any(|u| st.paid.contains(u)) {
            return Ok(());
        }
        let mut k = st
            .keys
            .get(&key)
            .ok_or(StoreError("no such key".into()))?
            .clone();
        for e in events {
            match e {
                Event::Credit {
                    day,
                    source,
                    amount,
                    from_key,
                    ..
                } => {
                    match k
                        .lots
                        .iter_mut()
                        .find(|l| l.day == *day && l.source == *source)
                    {
                        Some(l) => {
                            l.amount += amount;
                            l.remaining += amount;
                        }
                        None => k.lots.push(Lot {
                            day: *day,
                            source: *source,
                            amount: *amount,
                            remaining: *amount,
                            expires: expiry_of(*day),
                        }),
                    }
                    if let Some(from) = from_key {
                        *k.caps.entry((*from, *day)).or_default() += amount;
                    }
                }
                Event::Debit {
                    day,
                    source,
                    amount,
                    ..
                } => {
                    let l = k
                        .lots
                        .iter_mut()
                        .find(|l| l.day == *day && l.source == *source && l.remaining >= *amount)
                        .ok_or(StoreError("lot too small".into()))?;
                    l.remaining -= amount;
                }
                Event::Boost { day, tokens } => *k.boost.entry(*day).or_default() += tokens,
            }
        }
        st.keys.insert(key, k);
        st.paid.extend(paid);
        Ok(())
    }

    fn enabled(&self) -> bool {
        self.st().enabled
    }

    fn set_enabled(&self, on: bool) -> Result<(), StoreError> {
        self.st().enabled = on;
        Ok(())
    }

    fn earned(&self, usage_id: i64) -> bool {
        self.st().paid.contains(&usage_id)
    }
}

/// A reproducible random history, to run the same commands against two stores.
#[cfg(test)]
pub(crate) fn random_history<S: PointsStore>(p: &Points<S>, seed: u64) -> Vec<String> {
    let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut next = move |n: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng % n
    };
    // keys 1 and 2 are members, 3 a guest key, 4 the owner's
    let mut trace = vec![];
    let mut last_burn = vec![];
    let mut now = 100.0 * DAY + 3600.0;
    for step in 0..250 {
        now += next(60_000) as f64;
        let key = 1 + next(2) as i64;
        let r = match next(7) {
            0 | 1 => p.apply(
                Cmd::Earn(Served {
                    usage_id: step,
                    requester: Who {
                        key: Some(3 + next(2) as i64),
                        person: Some(50),
                        owner: false,
                    },
                    server: Who {
                        key: Some(key),
                        person: Some(10 + key),
                        owner: false,
                    },
                    model_bytes: Some(next(40) * (1 << 30)),
                    completion_tokens: next(900_000) as u32,
                    estimated: next(9) == 0,
                    status: 200,
                }),
                now,
            ),
            2 => p.apply(
                Cmd::Grant {
                    key,
                    points: next(80) as i64 - 20,
                    note: "t".into(),
                },
                now,
            ),
            3 => {
                let r = p.apply(
                    Cmd::Priority {
                        key: 1 + next(4) as i64,
                    },
                    now,
                );
                if let Ok(Outcome::Burned(b)) = &r {
                    last_burn = b.clone();
                }
                r
            }
            4 => p.apply(
                Cmd::Refund {
                    key,
                    burned: last_burn.clone(),
                },
                now,
            ),
            5 => p.apply(
                Cmd::BuyLimit {
                    key,
                    tokens: 1 + next(2500),
                },
                now,
            ),
            // a long idle stretch: points expire
            _ => {
                now += next(60) as f64 * DAY;
                p.apply(Cmd::Priority { key }, now)
            }
        };
        trace.push(format!("{r:?} {:?}", p.view(key, now)));
    }
    trace
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: f64 = 100.0 * DAY + 3600.0; // 01:00 UTC on day 100
    const GIB: u64 = 1 << 30;
    const ANN: KeyId = 1; // member keys
    const BOB: KeyId = 2;
    const GUEST: KeyId = 3;
    const OWNER: KeyId = 4;

    fn pool() -> Points<MemStore> {
        let s = MemStore::default();
        s.add_key(ANN, KeyKind::Member, 1000);
        s.add_key(BOB, KeyKind::Member, 0);
        s.add_key(GUEST, KeyKind::Guest, 0);
        s.add_key(OWNER, KeyKind::Owner, 0);
        Points::new(s)
    }

    fn who(key: KeyId, person: PersonId) -> Who {
        Who {
            key: Some(key),
            person: Some(person),
            owner: false,
        }
    }

    /// Ann's machine answers `requester`: 4 GiB model, 1500 tokens, so 6 points.
    fn served(id: i64, requester: Who) -> Served {
        Served {
            usage_id: id,
            requester,
            server: who(ANN, 10),
            model_bytes: Some(4 * GIB),
            completion_tokens: 1500,
            estimated: false,
            status: 200,
        }
    }

    fn guest_asks() -> Who {
        Who {
            key: Some(GUEST),
            ..Who::default()
        }
    }

    fn earn(p: &Points<MemStore>, s: Served, now: f64) -> Outcome {
        p.apply(Cmd::Earn(s), now).unwrap()
    }

    fn give(p: &Points<MemStore>, key: KeyId, n: i64, now: f64) {
        p.apply(
            Cmd::Grant {
                key,
                points: n,
                note: "test".into(),
            },
            now,
        )
        .unwrap();
    }

    #[test]
    fn a_member_earns_for_tokens_served_to_a_guest_key_weighted_by_model_size() {
        let p = pool();
        assert_eq!(earn(&p, served(1, guest_asks()), T0), Outcome::Earned(6));
        let small = Served {
            model_bytes: Some(GIB / 4),
            completion_tokens: 1,
            ..served(2, guest_asks())
        };
        assert_eq!(
            earn(&p, small, T0),
            Outcome::Earned(1),
            "weight and tokens round up"
        );
        let huge = Served {
            model_bytes: Some(200 * GIB),
            completion_tokens: 1000,
            ..served(3, guest_asks())
        };
        assert_eq!(
            earn(&p, huge, T0),
            Outcome::Earned(64),
            "weight stops at 64"
        );
        assert_eq!(p.view(ANN, T0).balance, 71);
        assert_eq!(p.view(ANN, T0).earned_today, 71);
    }

    #[test]
    fn the_owner_asking_is_another_person_so_the_member_earns() {
        let p = pool();
        let owner = Who {
            key: Some(OWNER),
            person: Some(1),
            owner: true,
        };
        assert_eq!(earn(&p, served(1, owner), T0), Outcome::Earned(6));
    }

    #[test]
    fn nothing_is_earned_when_points_are_off() {
        let p = pool();
        p.apply(Cmd::SetEnabled(false), T0).unwrap();
        assert_eq!(
            earn(&p, served(1, guest_asks()), T0),
            Outcome::Skipped(Skip::Off)
        );
        assert!(!p.view(ANN, T0).enabled);
        p.apply(Cmd::SetEnabled(true), T0).unwrap();
        assert_eq!(earn(&p, served(1, guest_asks()), T0), Outcome::Earned(6));
    }

    #[test]
    fn failed_and_empty_answers_are_not_served() {
        let p = pool();
        let failed = Served {
            status: 502,
            ..served(1, guest_asks())
        };
        let empty = Served {
            completion_tokens: 0,
            ..served(2, guest_asks())
        };
        assert_eq!(earn(&p, failed, T0), Outcome::Skipped(Skip::NotServed));
        assert_eq!(earn(&p, empty, T0), Outcome::Skipped(Skip::NotServed));
    }

    #[test]
    fn estimated_counts_earn_nothing() {
        let p = pool();
        let s = Served {
            estimated: true,
            ..served(1, guest_asks())
        };
        assert_eq!(earn(&p, s, T0), Outcome::Skipped(Skip::Estimated));
    }

    #[test]
    fn the_owners_machines_and_guest_machines_earn_nothing() {
        let p = pool();
        let on_owner = Served {
            server: Who {
                key: None,
                person: Some(1),
                owner: true,
            },
            ..served(1, guest_asks())
        };
        assert_eq!(earn(&p, on_owner, T0), Outcome::Skipped(Skip::OwnerMachine));
        let on_guest = Served {
            server: Who::default(),
            ..served(2, guest_asks())
        };
        assert_eq!(earn(&p, on_guest, T0), Outcome::Skipped(Skip::GuestServer));
        // a server whose key is not a member key cannot hold points either
        let owner_key = Served {
            server: who(OWNER, 1),
            ..served(3, guest_asks())
        };
        assert_eq!(earn(&p, owner_key, T0), Outcome::Skipped(Skip::GuestServer));
    }

    #[test]
    fn serving_your_own_requests_earns_nothing_by_person_or_by_key() {
        let p = pool();
        // another key of the same person
        assert_eq!(
            earn(&p, served(1, who(GUEST, 10)), T0),
            Outcome::Skipped(Skip::SelfServed)
        );
        // the very same key
        assert_eq!(
            earn(&p, served(2, who(ANN, 99)), T0),
            Outcome::Skipped(Skip::SelfServed)
        );
        assert_eq!(p.view(ANN, T0).balance, 0);
    }

    #[test]
    fn one_requester_key_can_earn_a_member_at_most_2000_points_a_day() {
        let p = pool();
        let big = |id, tokens| Served {
            model_bytes: Some(GIB),
            completion_tokens: tokens,
            ..served(id, guest_asks())
        };
        assert_eq!(earn(&p, big(1, 1_500_000), T0), Outcome::Earned(1500));
        assert_eq!(
            earn(&p, big(2, 1_000_000), T0),
            Outcome::Earned(500),
            "the remainder is paid"
        );
        assert_eq!(
            earn(&p, big(3, 1000), T0),
            Outcome::Skipped(Skip::CapReached)
        );
        // another requesting key has its own cap
        let other = Served {
            requester: who(BOB, 11),
            ..big(4, 1000)
        };
        assert_eq!(earn(&p, other, T0), Outcome::Earned(1));
        // and the next UTC day starts afresh
        assert_eq!(earn(&p, big(5, 1000), T0 + DAY), Outcome::Earned(1));
        assert_eq!(p.view(ANN, T0).earned_today, 2001);
    }

    #[test]
    fn the_same_answer_is_paid_once() {
        let p = pool();
        assert_eq!(earn(&p, served(7, guest_asks()), T0), Outcome::Earned(6));
        assert_eq!(earn(&p, served(7, guest_asks()), T0), Outcome::Earned(0));
        assert_eq!(p.view(ANN, T0).balance, 6);
    }

    #[test]
    fn points_expire_at_exactly_90_days_and_never_count_after() {
        let p = pool();
        earn(&p, served(1, guest_asks()), T0);
        let gone = expiry_of(day_of(T0));
        assert_eq!(gone, 190.0 * DAY);
        assert_eq!(p.view(ANN, gone - 0.001).balance, 6);
        assert_eq!(p.view(ANN, gone).balance, 0);
        assert_eq!(p.view(ANN, gone).oldest_expiry, None);
        assert_eq!(p.view(ANN, T0).oldest_expiry, Some(gone as u64));
    }

    #[test]
    fn priority_burns_the_oldest_points_first() {
        let p = pool();
        let (d1, d2) = (T0, T0 + DAY);
        give(&p, ANN, 1, d1); // lot of day 100: one point
        give(&p, ANN, 5, d2); // lot of day 101: five points
        let burned = p.apply(Cmd::Priority { key: ANN }, d2).unwrap();
        assert!(matches!(burned, Outcome::Burned(_)), "{burned:?}");
        let lots = p.store().lots(ANN);
        let left = |day| lots.iter().find(|l| l.day == day).unwrap().remaining;
        assert_eq!(
            (left(100), left(101)),
            (0, 4),
            "one from the old lot, one from the new"
        );
        assert_eq!(p.view(ANN, d2).balance, 4);
    }

    #[test]
    fn the_owner_key_gets_priority_free_a_guest_never_and_a_poor_member_not() {
        let p = pool();
        assert_eq!(
            p.apply(Cmd::Priority { key: OWNER }, T0).unwrap(),
            Outcome::Tier(Tier::Priority)
        );
        assert_eq!(
            p.apply(Cmd::Priority { key: GUEST }, T0).unwrap(),
            Outcome::Tier(Tier::Normal)
        );
        give(&p, ANN, 1, T0);
        assert_eq!(
            p.apply(Cmd::Priority { key: ANN }, T0).unwrap(),
            Outcome::Tier(Tier::Normal)
        );
        assert_eq!(p.view(ANN, T0).balance, 1, "nothing was burned");
        assert_eq!(
            p.apply(Cmd::Priority { key: 99 }, T0),
            Err(Refusal::UnknownKey)
        );
        assert_eq!((Tier::Normal.weight(), Tier::Priority.weight()), (1, 4));
    }

    #[test]
    fn with_points_off_only_the_owner_key_keeps_priority() {
        let p = pool();
        give(&p, ANN, 10, T0);
        p.apply(Cmd::SetEnabled(false), T0).unwrap();
        assert_eq!(
            p.apply(Cmd::Priority { key: ANN }, T0).unwrap(),
            Outcome::Tier(Tier::Normal)
        );
        assert_eq!(
            p.apply(Cmd::Priority { key: OWNER }, T0).unwrap(),
            Outcome::Tier(Tier::Priority)
        );
        assert_eq!(p.view(ANN, T0).balance, 10);
    }

    #[test]
    fn a_refund_gives_back_what_priority_burned() {
        let p = pool();
        give(&p, ANN, 5, T0);
        let Outcome::Burned(burned) = p.apply(Cmd::Priority { key: ANN }, T0).unwrap() else {
            panic!("priority should burn")
        };
        assert_eq!(p.view(ANN, T0).balance, 3);
        assert_eq!(
            p.apply(Cmd::Refund { key: ANN, burned }, T0).unwrap(),
            Outcome::Refunded
        );
        assert_eq!(p.view(ANN, T0).balance, 5);
        // the owner's priority cost nothing, so a refund gives nothing; a guest never had any
        assert_eq!(
            p.apply(
                Cmd::Refund {
                    key: OWNER,
                    burned: vec![]
                },
                T0
            )
            .unwrap(),
            Outcome::Refunded
        );
        assert_eq!(p.view(OWNER, T0).balance, 0);
        assert_eq!(
            p.apply(
                Cmd::Refund {
                    key: GUEST,
                    burned: vec![]
                },
                T0
            ),
            Err(Refusal::Guest)
        );
    }

    #[test]
    fn a_refund_keeps_the_expiry_of_the_points_that_were_burned() {
        let p = pool();
        let (d1, d2) = (T0, T0 + 5.0 * DAY);
        give(&p, ANN, 1, d1);
        give(&p, ANN, 5, d2);
        let Outcome::Burned(burned) = p.apply(Cmd::Priority { key: ANN }, d2).unwrap() else {
            panic!("priority should burn")
        };
        p.apply(Cmd::Refund { key: ANN, burned }, d2).unwrap();
        let v = p.view(ANN, d2);
        assert_eq!(v.balance, 6);
        assert_eq!(
            (v.oldest_expiry, v.expiring),
            (Some(expiry_of(day_of(d1)) as u64), 1),
            "the point that was burned from the oldest lot goes back to it"
        );
    }

    #[test]
    fn a_negative_grant_never_takes_a_balance_below_zero() {
        let p = pool();
        give(&p, ANN, 10, T0);
        give(&p, ANN, -4, T0);
        assert_eq!(p.view(ANN, T0).balance, 6);
        give(&p, ANN, -100, T0);
        assert_eq!(p.view(ANN, T0).balance, 0);
        assert_eq!(
            p.apply(
                Cmd::Grant {
                    key: GUEST,
                    points: 5,
                    note: String::new()
                },
                T0
            ),
            Err(Refusal::Guest),
            "guests and the owner hold no points"
        );
        assert_eq!(
            p.apply(
                Cmd::Grant {
                    key: 99,
                    points: 5,
                    note: String::new()
                },
                T0
            ),
            Err(Refusal::UnknownKey)
        );
    }

    #[test]
    fn buying_limit_costs_a_point_per_500_tokens_up_to_twice_the_daily_limit() {
        let p = pool(); // Ann's daily limit is 1000 tokens
        give(&p, ANN, 10, T0);
        let buy = |p: &Points<MemStore>, k, tokens| p.apply(Cmd::BuyLimit { key: k, tokens }, T0);
        assert_eq!(buy(&p, ANN, 750), Ok(Outcome::Bought { points: 2 }));
        assert_eq!(p.view(ANN, T0).balance, 8);
        assert_eq!(p.view(ANN, T0).boost_today, 750);
        assert_eq!(
            buy(&p, ANN, 1500),
            Err(Refusal::OverMax),
            "750 + 1500 passes 2 x 1000"
        );
        assert_eq!(buy(&p, ANN, 1250), Ok(Outcome::Bought { points: 3 }));
        assert_eq!(buy(&p, ANN, 1), Err(Refusal::OverMax));
        // tomorrow the boost is gone
        assert_eq!(p.view(ANN, T0 + DAY).boost_today, 0);
        // a key with no daily limit has nothing to raise, and nothing is spent
        give(&p, BOB, 10, T0);
        assert_eq!(buy(&p, BOB, 500), Err(Refusal::NoLimit));
        assert_eq!(p.view(BOB, T0).balance, 10);
        assert_eq!(buy(&p, GUEST, 500), Err(Refusal::Guest));
        assert_eq!(buy(&p, 99, 500), Err(Refusal::UnknownKey));
        p.apply(Cmd::SetEnabled(false), T0).unwrap();
        assert_eq!(buy(&p, ANN, 100), Err(Refusal::Off));
    }

    #[test]
    fn a_bought_limit_ends_at_midnight_utc() {
        let p = pool(); // Ann's daily limit is 1000 tokens
        give(&p, ANN, 10, T0);
        let late = 101.0 * DAY - 1.0; // one second before midnight, day 100
        let after = 101.0 * DAY + 1.0;
        let buy = |now| {
            p.apply(
                Cmd::BuyLimit {
                    key: ANN,
                    tokens: 2000,
                },
                now,
            )
        };
        assert_eq!(buy(late), Ok(Outcome::Bought { points: 4 }));
        assert_eq!(
            buy(late),
            Err(Refusal::OverMax),
            "the cap is twice the limit a day"
        );
        assert_eq!(p.view(ANN, late).boost_today, 2000);
        assert_eq!(
            p.view(ANN, after).boost_today,
            0,
            "the boost was for day 100 only"
        );
        assert_eq!(
            buy(after),
            Ok(Outcome::Bought { points: 4 }),
            "a new day, a new allowance"
        );
        assert_eq!(p.view(ANN, after).balance, 2);
    }

    #[test]
    fn buying_more_than_the_balance_pays_for_is_insufficient() {
        let p = pool();
        give(&p, ANN, 1, T0);
        assert_eq!(
            p.apply(
                Cmd::BuyLimit {
                    key: ANN,
                    tokens: 1000
                },
                T0
            ),
            Err(Refusal::Insufficient { have: 1, need: 2 })
        );
        assert_eq!(p.view(ANN, T0).balance, 1, "a refusal changes nothing");
    }

    /// Points never appear or vanish: for every key, earned + granted + refunded - burned -
    /// bought - clawed back equals what the lots hold, and expiry only moves points out of
    /// the balance, never into it.
    #[test]
    fn conservation_holds_for_every_key_over_random_histories() {
        for seed in 1..=40u64 {
            let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let mut next = move |n: u64| {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                rng % n
            };
            let p = pool();
            let mut in_out: HashMap<KeyId, i64> = HashMap::new();
            let mut now = T0;
            for step in 0..300 {
                now += next(40_000) as f64;
                let key = [ANN, BOB][next(2) as usize];
                let moved = &mut *in_out.entry(key).or_default();
                match next(6) {
                    0 | 1 => {
                        let s = Served {
                            server: who(key, key + 10),
                            completion_tokens: 1 + next(900_000) as u32,
                            model_bytes: Some(1 + next(70) * GIB),
                            ..served(step, who([GUEST, ANN, BOB][next(3) as usize], 50))
                        };
                        if let Outcome::Earned(n) = earn(&p, s, now) {
                            *moved += n as i64;
                        }
                    }
                    2 => {
                        let n = next(50) as i64;
                        give(&p, key, n, now);
                        *moved += n;
                    }
                    3 => {
                        let before = p.view(key, now).balance as i64;
                        give(&p, key, -(next(60) as i64), now);
                        *moved += p.view(key, now).balance as i64 - before;
                    }
                    4 => {
                        if let Outcome::Burned(burned) =
                            p.apply(Cmd::Priority { key }, now).unwrap()
                        {
                            *moved -= PRIORITY_BURN as i64;
                            if next(2) == 0 {
                                p.apply(Cmd::Refund { key, burned }, now).unwrap();
                                *moved += PRIORITY_BURN as i64;
                            }
                        }
                    }
                    _ => {
                        if let Ok(Outcome::Bought { points }) = p.apply(
                            Cmd::BuyLimit {
                                key,
                                tokens: 1 + next(900),
                            },
                            now,
                        ) {
                            *moved -= points as i64;
                        }
                    }
                }
            }
            for key in [ANN, BOB] {
                let lots = p.store().lots(key);
                let held: u64 = lots.iter().map(|l| l.remaining).sum();
                assert_eq!(held as i64, in_out[&key], "seed {seed}, key {key}");
                let expired: u64 = lots
                    .iter()
                    .filter(|l| l.expires <= now)
                    .map(|l| l.remaining)
                    .sum();
                assert_eq!(p.view(key, now).balance, held - expired, "seed {seed}");
            }
        }
    }
}
