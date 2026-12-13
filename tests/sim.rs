//! The virtual pod over many requests, with no network and no tokio runtime: 20 machines,
//! 500 requests, fixed seeds. Runs the real `fit`, `rank_detail`, `Queue`, `advise` and
//! `PodService` with in-memory adapters on a virtual clock.
#[path = "sim/mod.rs"]
mod harness;
use harness::{Owner, Summary, run};
use rand_chacha::ChaCha8Rng;
use rand_core::{Rng, SeedableRng};
use std::collections::BTreeMap;

/// Hand-built seeds: ChaCha8Rng is portable and its stream is pinned below, `StdRng` is not.
fn seed(byte: u8) -> [u8; 32] {
    [byte; 32]
}

#[test]
fn chacha_golden() {
    // first 16 outputs for the all-zero seed, computed with an independent ChaCha8 implementation
    // (its first bytes, 3e 00 ef 2f 89 5f 40 d6, match the published ChaCha8 zero-key keystream)
    let want: [u64; 16] = [
        0xd6405f892fef003e,
        0xa1a5091fe8b85b7f,
        0x3b7f9acec30e842c,
        0x1e1a71ef88e11b18,
        0x416f21b972e14c98,
        0x19566d456753449f,
        0x01b086daa3424a31,
        0x42fe0c0eb8fd7b38,
        0x51c1a5ea0dfaaed2,
        0xada5f2016cdb0abf,
        0xaaa2f9591258fdc0,
        0x6ba266d58f0ff2dc,
        0x98dac5bb38ec3250,
        0x652a878b566f0cee,
        0xbb21eb1d25bf8aa0,
        0xaa681e82d8e5564b,
    ];
    let mut rng = ChaCha8Rng::from_seed(seed(0));
    let got: Vec<u64> = (0..16).map(|_| rng.next_u64()).collect();
    assert_eq!(got, want);
}

#[test]
fn same_seed_same_summary() {
    let a = run(seed(1), Owner::Obedient);
    let b = run(seed(1), Owner::Obedient);
    assert_eq!(a, b);
    assert_eq!(a.hash(), b.hash());
    assert_ne!(
        a.hash(),
        run(seed(2), Owner::Obedient).hash(),
        "the seed matters"
    );
    assert_eq!(a.requests, 500);
}

const SEEDS: [u8; 3] = [0, 1, 2];
const HOUR_MS: u64 = 3_600_000;
const WEEK_MS: u64 = 7 * 24 * HOUR_MS;

fn every_run() -> Vec<(u8, Owner, Summary)> {
    let mut out = vec![];
    for b in SEEDS {
        for o in [Owner::Obedient, Owner::Ignores, Owner::Declines] {
            out.push((b, o, run(seed(b), o)));
        }
    }
    out
}

#[test]
fn throttle_holds() {
    for (b, o, s) in every_run() {
        for (i, x) in s.shown.iter().enumerate() {
            for y in &s.shown[..i] {
                if x.machine == y.machine && x.model != y.model {
                    assert!(
                        x.at_ms - y.at_ms >= HOUR_MS,
                        "seed {b} {o:?}: {} was shown {} and {} only {} ms apart",
                        x.machine,
                        y.model,
                        x.model,
                        x.at_ms - y.at_ms
                    );
                }
            }
        }
        assert!(
            s.suggestions > 0,
            "seed {b} {o:?}: the check needs suggestions to mean anything"
        );
    }
}

#[test]
fn unknown_size_never() {
    for (b, o, s) in every_run() {
        assert!(
            s.unservable > 0,
            "seed {b}: requests for the model nobody has do happen"
        );
        assert!(
            s.shown.iter().all(|x| x.model != "ghost" && x.bytes > 0),
            "seed {b} {o:?}"
        );
    }
}

#[test]
fn hide_seven_days() {
    let mut came_back_after_a_week = 0;
    for b in SEEDS {
        let s = run(seed(b), Owner::Declines);
        assert!(s.hides > 0, "seed {b}: someone said Not now");
        for (t, machine, model) in &s.hidden {
            for x in s
                .shown
                .iter()
                .filter(|x| &x.machine == machine && &x.model == model && x.at_ms > *t)
            {
                assert!(
                    x.at_ms - t >= WEEK_MS,
                    "seed {b}: {machine} {model} came back {} ms after Not now",
                    x.at_ms - t
                );
                came_back_after_a_week += 1;
            }
        }
    }
    assert!(
        came_back_after_a_week > 0,
        "the scenario runs long enough to see the week end"
    );
}

#[test]
fn obedient_beats_ignoring() {
    for b in SEEDS {
        let (yes, no) = (run(seed(b), Owner::Obedient), run(seed(b), Owner::Ignores));
        assert!(
            yes.wait_p95_ms < no.wait_p95_ms,
            "seed {b}: p95 {} ms with Load it against {} ms without",
            yes.wait_p95_ms,
            no.wait_p95_ms
        );
        assert!(yes.loads > 0);
    }
}

/// Counts per seed and policy, compared exactly. `UPDATE_GOLDEN=1 cargo test --test sim golden`
/// rewrites the file; it is never rewritten otherwise, and any change to it should be read.
#[test]
fn golden_counts() {
    let mut now: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    for (b, o, s) in every_run() {
        now.insert(
            format!("seed {b} {o:?}").to_lowercase(),
            serde_json::json!({"suggestions": s.suggestions, "loads": s.loads, "hides": s.hides,
                               "p95_ms": s.wait_p95_ms}),
        );
    }
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/sim/golden.json");
    if std::env::var("UPDATE_GOLDEN").as_deref() == Ok("1") {
        std::fs::write(path, serde_json::to_string_pretty(&now).unwrap() + "\n").unwrap();
    }
    let golden: BTreeMap<String, serde_json::Value> =
        serde_json::from_str(&std::fs::read_to_string(path).expect("tests/sim/golden.json"))
            .unwrap();
    assert_eq!(now, golden);
}

/// `cargo test --test sim headline -- --ignored --nocapture` prints the numbers behind the golden file.
#[test]
#[ignore = "prints, asserts nothing"]
fn headline() {
    for (b, o, s) in every_run() {
        let busiest = s.placements.iter().max().unwrap();
        println!(
            "seed {b} {o:?}: requests {} served {} 404s {} | wait p50 {} ms p95 {} ms p99 {} ms mean {} ms | suggestions {} loads {} hides {} | placements: busiest {} of {}, machines used {} | {} virtual hours",
            s.requests,
            s.served,
            s.unservable,
            s.wait_p50_ms,
            s.wait_p95_ms,
            s.wait_p99_ms,
            s.wait_mean_ms,
            s.suggestions,
            s.loads,
            s.hides,
            busiest,
            s.served,
            s.placements.iter().filter(|n| **n > 0).count(),
            s.end_ms / HOUR_MS
        );
    }
}
