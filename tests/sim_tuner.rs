//! The machine tuner on a virtual pod: 20 machines, 500 requests, fixed seeds, no network and no
//! tokio runtime. Runs the real `decide`, `gate` (inside `Tuner`), `balance`, `rank_detail` and
//! `Queue`; only the machines' memory, speed and the clock are made up (constants in the golden
//! file header). Print the before/after table with `cargo test --test sim_tuner -- --nocapture`.
#[path = "sim/tuner.rs"]
mod harness;
use harness::{Policy, Scenario, Summary, run_tuner};

const SEEDS: [u8; 3] = [0, 1, 2];
const GOLDEN: &str = "tests/sim/golden_tuner.json";

fn seed(b: u8) -> [u8; 32] {
    [b; 32]
}

fn both(b: u8, sc: Scenario) -> (Summary, Summary) {
    (
        run_tuner(seed(b), sc, Policy::NoTuner),
        run_tuner(seed(b), sc, Policy::Tuner),
    )
}

#[test]
fn same_seed_same_summary() {
    for p in [Policy::NoTuner, Policy::Tuner] {
        let a = run_tuner(seed(1), Scenario::A, p);
        let b = run_tuner(seed(1), Scenario::A, p);
        assert_eq!(a, b);
        assert_eq!(a.hash(), b.hash());
        assert_ne!(a.hash(), run_tuner(seed(2), Scenario::A, p).hash());
        assert_eq!(a.requests, 500);
    }
}

#[test]
fn tuner_beats_baseline() {
    for sc in [Scenario::A, Scenario::B] {
        for b in SEEDS {
            let (no, yes) = both(b, sc);
            assert!(
                yes.wait_p95_ms < no.wait_p95_ms,
                "{sc:?} seed {b}: p95 wait {} ms with the tuner, {} ms without",
                yes.wait_p95_ms,
                no.wait_p95_ms
            );
        }
    }
}

/// The tuner cannot unload a model that is answering a request, so a peak that coincides with one
/// stays; what it lowers in every seed is the time spent past 97% of RAM (swapping).
#[test]
fn squeeze_peak_memory_lower() {
    let mut lower = 0;
    for b in SEEDS {
        let (no, yes) = both(b, Scenario::B);
        assert!(
            no.thrash_s > 0,
            "seed {b}: the squeeze must exist without the tuner"
        );
        assert!(
            yes.thrash_s < no.thrash_s,
            "seed {b}: {} s past 97% of RAM with the tuner, {} s without",
            yes.thrash_s,
            no.thrash_s
        );
        assert!(
            yes.mem_peak_permille <= no.mem_peak_permille,
            "seed {b}: peak memory {} with, {} without (per mille of RAM)",
            yes.mem_peak_permille,
            no.mem_peak_permille
        );
        lower += usize::from(yes.mem_peak_permille < no.mem_peak_permille);
    }
    assert!(lower > 0, "the peak is lower in at least one seed");
}

/// Past 97% of RAM the machine swaps. The tuner may not make that worse than no tuner, in any
/// scenario and seed, beyond the one tick (10 s in this simulation) it needs to see a spike that a
/// request's own memory causes; before the idle-model rule let it act at once while swapping, one
/// seed spent 55 s there.
#[test]
fn tuner_never_adds_time_past_97_percent_of_ram() {
    const ONE_TICK_S: u64 = 10;
    for sc in [Scenario::A, Scenario::B] {
        for b in SEEDS {
            let (no, yes) = both(b, sc);
            assert!(
                yes.thrash_s <= no.thrash_s + ONE_TICK_S,
                "{sc:?} seed {b}: {} s past 97% of RAM with the tuner, {} s without",
                yes.thrash_s,
                no.thrash_s
            );
        }
    }
}

#[test]
fn safety_invariants() {
    for sc in [Scenario::A, Scenario::B] {
        for b in SEEDS {
            let (_, s) = both(b, sc);
            assert_eq!(
                s.over_ceiling, 0,
                "{sc:?} {b}: a machine ran past its ceiling"
            );
            assert_eq!(
                s.unlisted_runs, 0,
                "{sc:?} {b}: a model not in the machine's list ran"
            );
            assert_eq!(s.unload_in_flight, 0, "{sc:?} {b}: unloaded a model in use");
            assert_eq!(
                s.unload_gap_violations, 0,
                "{sc:?} {b}: two unloads under 30 s apart"
            );
            assert_eq!(
                s.served + s.unservable,
                s.requests,
                "{sc:?} {b}: a request got lost"
            );
        }
    }
}

#[test]
fn reload_bound() {
    for sc in [Scenario::A, Scenario::B] {
        for b in SEEDS {
            let (_, s) = both(b, sc);
            assert!(
                u64::from(s.tuner_reloads) * 20 <= u64::from(s.requests),
                "{sc:?} {b}: {} reloads of models the tuner unloaded, over 5% of {} requests",
                s.tuner_reloads,
                s.requests
            );
        }
    }
}

fn row(s: &Summary) -> serde_json::Value {
    serde_json::json!({
        "wait_p50_ms": s.wait_p50_ms, "wait_p95_ms": s.wait_p95_ms,
        "latency_p95_ms": s.latency_p95_ms, "requests_per_min_x100": s.req_per_min_x100,
        "mem_mean_mib": s.mem_mean_mib, "mem_peak_permille": s.mem_peak_permille,
        "thrash_s": s.thrash_s, "cold_loads": s.cold_loads, "tuner_reloads": s.tuner_reloads,
        "tuner_unloads": s.tuner_unloads, "tuner_preloads": s.tuner_preloads,
        "served": s.served, "unservable": s.unservable,
    })
}

fn current() -> serde_json::Value {
    let mut runs = serde_json::Map::new();
    for sc in [Scenario::A, Scenario::B] {
        for b in SEEDS {
            let (no, yes) = both(b, sc);
            runs.insert(
                format!("{sc:?}-seed{b}"),
                serde_json::json!({"no_tuner": row(&no), "tuner": row(&yes)}),
            );
        }
    }
    serde_json::json!({"model": harness::MODEL_CONSTANTS, "runs": runs})
}

#[test]
fn golden_counts() {
    let now = current();
    // the before/after table, for the PR
    println!(
        "\nscenario seed policy     wait p50   wait p95  latency p95  req/min  mem mean  peak%  thrash s  loads  reloads"
    );
    for (k, v) in now["runs"].as_object().unwrap() {
        for p in ["no_tuner", "tuner"] {
            let r = &v[p];
            println!(
                "{k:<14} {p:<9} {:>8} {:>10} {:>12} {:>8.1} {:>9} {:>6.1} {:>9} {:>6} {:>8}",
                r["wait_p50_ms"],
                r["wait_p95_ms"],
                r["latency_p95_ms"],
                r["requests_per_min_x100"].as_f64().unwrap() / 100.0,
                r["mem_mean_mib"],
                r["mem_peak_permille"].as_f64().unwrap() / 10.0,
                r["thrash_s"],
                r["cold_loads"],
                r["tuner_reloads"],
            );
        }
    }
    if std::env::var("UPDATE_GOLDEN").is_ok() {
        std::fs::write(GOLDEN, serde_json::to_string_pretty(&now).unwrap() + "\n").unwrap();
        return;
    }
    let want: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(GOLDEN).expect("run once with UPDATE_GOLDEN=1"),
    )
    .unwrap();
    assert_eq!(
        now, want,
        "the simulation changed: review, then UPDATE_GOLDEN=1"
    );
}
