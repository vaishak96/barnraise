//! Points over many requests, with no network and no tokio runtime: 20 machines, 500 requests, a
//! colluding pair, a weight-1 key under a weight-4 backlog, then 120 idle days. The real
//! `Points<MemStore>` and the real weighted `Queue` run on a virtual clock; only the traffic is made up.
use barnraise::db::{DAY, KeyId};
use barnraise::points::{
    Burn, Cmd, Lot, MemStore, Outcome, PER_KEY_DAILY_CAP, PRIORITY_BURN, Points, PointsStore,
    Refusal, Served, Skip, Source, Tier, Who, day_of,
};
use barnraise::queue::{Job, Queue};
use rand_chacha::ChaCha8Rng;
use rand_core::{Rng, SeedableRng};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const GIB: u64 = 1 << 30;
const T0: f64 = 1_700_000_000.0;
const OWNER: i64 = 1;
const GUEST: i64 = 200;
/// Machine `m` (0..18) belongs to member key `10 + m`; machine 18 is the owner's, 19 a guest server.
const MEMBERS: i64 = 18;
const A: i64 = 10;
const B: i64 = 11;
/// Two keys of one person: serving each other earns nothing.
const TWIN_1: i64 = 26;
const TWIN_2: i64 = 27;
/// The weight-4 key spends points on priority; the weight-1 key has none.
const HEAVY: i64 = 29;
const LIGHT: i64 = 28;
const SEEDS: [u8; 3] = [0, 1, 2];
const P99_LIMIT_MS: u64 = 60_000;

fn below(rng: &mut ChaCha8Rng, n: u64) -> u64 {
    rng.next_u64() % n
}

fn person_of(key: KeyId) -> i64 {
    if key == TWIN_2 { TWIN_1 } else { key }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct PointsSummary {
    earned: u64,
    burned: u64,
    bought: u64,
    expired: u64,
    granted: u64,
    refunded: u64,
    skipped: BTreeMap<&'static str, u64>,
    /// Keys whose ledger differs from their balance.
    unbalanced: Vec<i64>,
    /// The most any key earned from one requester key on one UTC day.
    max_from_one_key_per_day: u64,
    /// Paid answers that went to the requester itself, its own person, the owner's machine or a guest server.
    paid_wrongly: u64,
    stray_points: u64,
    /// Lots alive after the jump that are older than 90 days, and whether the lot at 89 days is.
    old_lots_alive: u64,
    kept_at_89: bool,
    heavy_grants: u64,
    light_grants: u64,
    light_p99_ms: u64,
}

impl PointsSummary {
    fn hash(&self) -> u64 {
        format!("{self:?}")
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
            })
    }
}

#[derive(Default)]
struct Ledger {
    earned: u64,
    burned: u64,
    bought: u64,
    granted: u64,
    refunded: u64,
}

struct World {
    points: Points<Arc<MemStore>>,
    store: Arc<MemStore>,
    ledger: BTreeMap<i64, Ledger>,
    skipped: BTreeMap<&'static str, u64>,
    /// Earned by (earner, requester key, UTC day).
    cap: BTreeMap<(i64, i64, i64), u64>,
    paid_wrongly: u64,
    usage: i64,
}

impl World {
    fn new() -> World {
        let store = Arc::new(MemStore::default());
        store.add_key(OWNER, barnraise::points::KeyKind::Owner, 0);
        store.add_key(GUEST, barnraise::points::KeyKind::Guest, 0);
        for k in (10..10 + MEMBERS).chain([LIGHT, HEAVY]) {
            store.add_key(k, barnraise::points::KeyKind::Member, 100_000);
        }
        let mut w = World {
            points: Points::new(store.clone()),
            store,
            ledger: BTreeMap::new(),
            skipped: BTreeMap::new(),
            cap: BTreeMap::new(),
            paid_wrongly: 0,
            usage: 0,
        };
        for k in (10..10 + MEMBERS).chain([HEAVY]) {
            let n = if k == HEAVY { 10_000 } else { 50 };
            w.grant(k, n, T0);
        }
        w
    }

    fn grant(&mut self, key: KeyId, points: i64, now: f64) {
        let cmd = Cmd::Grant {
            key,
            points,
            note: "sim".into(),
        };
        assert_eq!(self.points.apply(cmd, now), Ok(Outcome::Granted));
        self.ledger.entry(key).or_default().granted += points as u64;
    }

    /// The requester asks for priority; returns the tier it got and the points that paid for it.
    /// A burn is booked on the ledger.
    fn priority(&mut self, key: KeyId, now: f64) -> (Tier, Vec<Burn>) {
        match self.points.apply(Cmd::Priority { key }, now) {
            Ok(Outcome::Tier(t)) => (t, vec![]),
            Ok(Outcome::Burned(b)) => {
                self.ledger.entry(key).or_default().burned += PRIORITY_BURN;
                (Tier::Priority, b)
            }
            other => panic!("priority: {other:?}"),
        }
    }

    fn refund(&mut self, key: KeyId, burned: Vec<Burn>, now: f64) {
        assert_eq!(
            self.points.apply(Cmd::Refund { key, burned }, now),
            Ok(Outcome::Refunded)
        );
        if key != OWNER {
            // the owner's priority was free, so there is nothing to give back
            self.ledger.entry(key).or_default().refunded += PRIORITY_BURN;
        }
    }

    fn buy(&mut self, key: KeyId, tokens: u64, now: f64) {
        match self.points.apply(Cmd::BuyLimit { key, tokens }, now) {
            Ok(Outcome::Bought { points }) => self.ledger.entry(key).or_default().bought += points,
            Err(Refusal::Insufficient { .. } | Refusal::OverMax) => {}
            other => panic!("buy: {other:?}"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn serve(
        &mut self,
        requester: Who,
        server: Who,
        model_bytes: u64,
        tokens: u32,
        estimated: bool,
        status: u16,
        now: f64,
    ) {
        self.usage += 1;
        let cmd = Cmd::Earn(Served {
            usage_id: self.usage,
            requester,
            server,
            model_bytes: Some(model_bytes),
            completion_tokens: tokens,
            estimated,
            status,
        });
        match self.points.apply(cmd, now) {
            Ok(Outcome::Earned(n)) => {
                let (Some(earner), Some(from)) = (server.key, requester.key) else {
                    self.paid_wrongly += 1;
                    return;
                };
                if earner == from
                    || person_of(earner) == person_of(from)
                    || server.owner
                    || earner == GUEST
                {
                    self.paid_wrongly += 1;
                }
                self.ledger.entry(earner).or_default().earned += n;
                *self.cap.entry((earner, from, day_of(now))).or_default() += n;
            }
            Ok(Outcome::Skipped(why)) => *self.skipped.entry(why.reason()).or_default() += 1,
            other => panic!("earn: {other:?}"),
        }
    }
}

fn member(key: KeyId) -> Who {
    Who {
        key: Some(key),
        person: Some(person_of(key)),
        owner: false,
    }
}

/// Machine `m`: 0..18 a member's, 18 the owner's, 19 a guest server.
fn machine(m: u64) -> Who {
    match m {
        0..=17 => member(10 + m as i64),
        18 => Who {
            key: None,
            person: None,
            owner: true,
        },
        _ => Who::default(),
    }
}

/// 500 requests over about two and a half days, with a colluding pair among them.
fn traffic(w: &mut World, rng: &mut ChaCha8Rng) -> f64 {
    let mut now = T0;
    for _ in 0..500 {
        now += 100.0 + below(rng, 600) as f64;
        let r = below(rng, 100);
        let (requester, server, bytes, tokens) = if r >= 80 {
            // the pair serve each other's long answers from a big model, again and again
            let (a, b) = if r.is_multiple_of(2) { (A, B) } else { (B, A) };
            (
                member(a),
                member(b),
                32 * GIB,
                3000 + below(rng, 1000) as u32,
            )
        } else {
            let who = match r {
                0..=59 => member(10 + below(rng, MEMBERS as u64) as i64),
                60..=69 => Who {
                    key: Some(OWNER),
                    person: None,
                    owner: true,
                },
                _ => Who {
                    key: Some(GUEST),
                    person: None,
                    owner: false,
                },
            };
            (
                who,
                machine(below(rng, 20)),
                [1, 2, 4, 8][below(rng, 4) as usize] * GIB,
                50 + below(rng, 1950) as u32,
            )
        };
        // some requests ask for priority first, and some of those leave the queue unserved
        if let Some(k) = requester.key
            && below(rng, 10) == 0
            && let (Tier::Priority, burned) = w.priority(k, now)
            && below(rng, 3) == 0
        {
            w.refund(k, burned, now);
        }
        if let Some(k) = requester.key
            && (10..10 + MEMBERS).contains(&k)
            && below(rng, 25) == 0
        {
            w.buy(k, 10_000, now);
        }
        let estimated = below(rng, 20) == 0;
        let status = if below(rng, 33) == 0 { 500 } else { 200 };
        w.serve(requester, server, bytes, tokens, estimated, status, now);
    }
    now
}

fn job() -> Job {
    Job::Chat {
        model: "m0".into(),
        keep_local: false,
        affinity: None,
        out_tokens: 200,
        ctx_tokens: 400,
    }
}

/// One machine takes a job a second. `heavy_fill` and `light_fill` keep that many jobs of each key
/// waiting; with `light_every_ms` set the light key instead sends one job that often. Returns
/// (heavy grants, light grants, the light key's waits in ms).
fn serve_queue(w: &mut World, now: f64, light_backlog: bool, steps: u64) -> (u64, u64, Vec<u64>) {
    let base = Instant::now();
    let at = |ms: u64| base + Duration::from_millis(ms);
    let mut q: Queue<()> = Queue::default();
    let (mut heavy, mut light, mut waits) = (0, 0, vec![]);
    for s in 0..steps {
        let ms = s * 1000;
        while q.depth(HEAVY) < 40 {
            let weight = w.priority(HEAVY, now).0.weight();
            q.push(HEAVY, job(), weight, at(ms), usize::MAX).unwrap();
        }
        let want = if light_backlog {
            40
        } else {
            usize::from(s % 15 == 0)
        };
        while q.depth(LIGHT) < want {
            let weight = w.priority(LIGHT, now).0.weight();
            q.push(LIGHT, job(), weight, at(ms), usize::MAX).unwrap();
        }
        let (waiter, ()) = q.grant_next(|_| Some(())).expect("something waits");
        if waiter.key == HEAVY {
            heavy += 1;
        } else {
            light += 1;
            waits.push((at(ms) - waiter.since).as_millis() as u64);
        }
    }
    (heavy, light, waits)
}

fn p99(mut v: Vec<u64>) -> u64 {
    v.sort_unstable();
    v.get((v.len() * 99).div_ceil(100).saturating_sub(1))
        .copied()
        .unwrap_or(0)
}

pub fn run_points(seed: [u8; 32]) -> PointsSummary {
    let mut rng = ChaCha8Rng::from_seed(seed);
    let mut w = World::new();
    let end = traffic(&mut w, &mut rng);
    let (heavy, light, _) = serve_queue(&mut w, end, true, 1000);
    let (_, _, waits) = serve_queue(&mut w, end, false, 1000);

    // 120 idle days; two grants made 89 and 90 days before the jump
    let jday = day_of(T0) + 120;
    let jump = (jday as f64 + 0.5) * DAY;
    w.grant(A, 7, (jday - 89) as f64 * DAY + 3600.0);
    w.grant(A, 11, (jday - 90) as f64 * DAY + 3600.0);

    let mut s = PointsSummary {
        heavy_grants: heavy,
        light_grants: light,
        light_p99_ms: p99(waits),
        paid_wrongly: w.paid_wrongly,
        skipped: w.skipped.clone(),
        max_from_one_key_per_day: w.cap.values().copied().max().unwrap_or(0),
        ..PointsSummary::default()
    };
    let store = &w.store;
    for (key, l) in &w.ledger {
        let lots: Vec<Lot> = store.lots(*key);
        let expired: u64 = lots
            .iter()
            .filter(|x| x.expires <= jump)
            .map(|x| x.remaining)
            .sum();
        let balance = w.points.view(*key, jump).balance;
        if l.earned + l.granted + l.refunded != balance + l.burned + l.bought + expired {
            s.unbalanced.push(*key);
        }
        s.earned += l.earned;
        s.burned += l.burned;
        s.bought += l.bought;
        s.granted += l.granted;
        s.refunded += l.refunded;
        s.expired += expired;
    }
    s.stray_points = [OWNER, GUEST]
        .iter()
        .flat_map(|k| store.lots(*k))
        .map(|l| l.amount)
        .sum();
    let alive = store.book(A, jump).expect("key A").lots;
    s.old_lots_alive = alive
        .iter()
        .filter(|l| jump - l.day as f64 * DAY > 90.0 * DAY)
        .count() as u64;
    s.kept_at_89 = alive
        .iter()
        .any(|l| l.day == jday - 89 && l.source == Source::Grant && l.remaining == 7);
    s
}

fn every_run() -> Vec<(u8, PointsSummary)> {
    SEEDS.iter().map(|b| (*b, run_points([*b; 32]))).collect()
}

#[test]
fn chacha_seeds_pinned() {
    // the first output of ChaCha8 on an all-zero seed, the same stream tests/sim.rs pins in full
    let mut rng = ChaCha8Rng::from_seed([0; 32]);
    assert_eq!(rng.next_u64(), 0xd6405f892fef003e);
}

#[test]
fn conservation() {
    for (b, s) in every_run() {
        assert!(s.unbalanced.is_empty(), "seed {b}: {:?}", s.unbalanced);
        assert!(
            s.earned > 0 && s.burned > 0 && s.refunded > 0,
            "seed {b}: {s:?}"
        );
    }
}

#[test]
fn collusion_capped() {
    for (b, s) in every_run() {
        assert!(
            s.max_from_one_key_per_day <= PER_KEY_DAILY_CAP,
            "seed {b}: {}",
            s.max_from_one_key_per_day
        );
        assert!(
            s.skipped
                .get(Skip::CapReached.reason())
                .copied()
                .unwrap_or(0)
                > 0,
            "seed {b}: the pair must hit the cap for this to mean anything"
        );
    }
}

#[test]
fn no_points_for_self_owner_or_guest() {
    for (b, s) in every_run() {
        assert_eq!(s.paid_wrongly, 0, "seed {b}");
        assert_eq!(s.stray_points, 0, "seed {b}");
        for why in [Skip::SelfServed, Skip::OwnerMachine, Skip::GuestServer] {
            assert!(
                s.skipped.get(why.reason()).copied().unwrap_or(0) > 0,
                "seed {b}: no {why:?} case happened"
            );
        }
    }
}

#[test]
fn expiry_after_idle_jump() {
    for (b, s) in every_run() {
        assert_eq!(s.old_lots_alive, 0, "seed {b}");
        assert!(s.kept_at_89, "seed {b}: the lot at 89 days is kept");
        assert!(s.expired > 0, "seed {b}");
    }
}

#[test]
fn share_matches_weights() {
    for (b, s) in every_run() {
        let ratio = s.heavy_grants as f64 / s.light_grants as f64;
        assert!((3.6..=4.4).contains(&ratio), "seed {b}: {ratio}");
    }
}

#[test]
fn weight_one_p99() {
    for (b, s) in every_run() {
        assert!(
            s.light_p99_ms < P99_LIMIT_MS,
            "seed {b}: {}",
            s.light_p99_ms
        );
    }
}

/// `UPDATE_GOLDEN=1 cargo test --test sim_points golden` rewrites the file; it is never rewritten
/// otherwise, and any change to it should be read.
#[test]
fn deterministic_and_golden() {
    assert_eq!(run_points([1; 32]), run_points([1; 32]));
    assert_ne!(run_points([1; 32]).hash(), run_points([2; 32]).hash());
    let mut now: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    for (b, s) in every_run() {
        now.insert(
            format!("seed {b}"),
            serde_json::json!({
                "earned": s.earned, "burned": s.burned, "bought": s.bought, "expired": s.expired,
                "granted": s.granted, "refunded": s.refunded, "heavy": s.heavy_grants,
                "light": s.light_grants, "light_p99_ms": s.light_p99_ms,
                "hash": format!("{:016x}", s.hash()),
            }),
        );
    }
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/sim/golden_points.json");
    if std::env::var("UPDATE_GOLDEN").as_deref() == Ok("1") {
        std::fs::write(path, serde_json::to_string_pretty(&now).unwrap() + "\n").unwrap();
    }
    let golden: BTreeMap<String, serde_json::Value> =
        serde_json::from_str(&std::fs::read_to_string(path).expect("tests/sim/golden_points.json"))
            .unwrap();
    assert_eq!(now, golden);
}
