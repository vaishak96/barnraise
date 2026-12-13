//! Scheduler v2 end to end: machines of different speeds, exploration, the "why" header, and an
//! ignored benchmark (`cargo test --test scheduler bench -- --ignored --nocapture`).
mod common;
use common::*;
use serde_json::json;
use std::collections::HashMap;
use std::time::Instant;

fn talk(i: usize) -> serde_json::Value {
    // every request its own conversation, so stickiness never decides
    json!({"model": "m1", "messages": [{"role": "user", "content": format!("question number {i}")}]})
}

fn speed(delay: f64, serial: bool) -> AddOpts {
    let mut o = AddOpts::default();
    o.backend.delay = delay;
    o.backend.pad = 12; // 16 tokens an answer: enough to be timed
    o.backend.serial = serial;
    o.max_concurrent = 2;
    o
}

fn who(h: &HashMap<String, String>) -> String {
    h["x-barnraise-member"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_fast_machine_ends_up_with_most_of_the_work_and_the_slow_one_still_gets_timed() {
    let mut c = Cluster::new().await;
    c.add_with("fast", speed(0.02, false)).await;
    c.add_with("slow", speed(0.30, false)).await;
    c.refresh().await;
    let mut seen: Vec<String> = vec![];
    for i in 0..30 {
        let (s, h, _) = c.request(&talk(i), None, &[]).await;
        assert_eq!(s, 200);
        seen.push(who(&h));
    }
    assert!(
        seen[..10].contains(&"slow".to_string()),
        "the slow machine was tried early: {seen:?}"
    );
    let late_fast = seen[10..].iter().filter(|m| *m == "fast").count();
    assert!(
        late_fast >= 17,
        "after exploring, the fast machine takes most: {seen:?}"
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unmeasured_machines_are_all_tried_quickly() {
    let mut c = Cluster::new().await;
    for n in ["a", "b", "c"] {
        c.add_with(n, speed(0.01, false)).await;
    }
    c.refresh().await;
    let mut seen = std::collections::HashSet::new();
    for i in 0..9 {
        seen.insert(who(&c.request(&talk(i), None, &[]).await.1));
    }
    assert_eq!(seen.len(), 3, "{seen:?}");
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_answer_says_why_that_machine() {
    let mut c = Cluster::new().await;
    c.add_with("only", speed(0.0, false)).await;
    c.refresh().await;
    let (_, h, _) = c.request(&talk(0), None, &[]).await;
    assert!(
        h["x-barnraise-why"].contains("only free machine"),
        "{:?}",
        h["x-barnraise-why"]
    );
    c.add_with("second", speed(0.0, false)).await;
    c.refresh().await;
    let (_, h, _) = c.request(&talk(1), None, &[]).await;
    assert!(!h["x-barnraise-why"].is_empty());
    // the same text is private to the operator's own client: it names no addresses or keys
    assert!(!h["x-barnraise-why"].contains("127.0.0.1"));
    c.close().await;
}

/// Three single-GPU-like machines of different speed under 8 parallel clients.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn bench() {
    let mut c = Cluster::new().await;
    c.add_with("fast", speed(0.05, true)).await;
    c.add_with("mid", speed(0.15, true)).await;
    c.add_with("slow", speed(0.50, true)).await;
    c.refresh().await;
    let key =
        c.db.create_key(
            "bench",
            barnraise::db::NewKey {
                max_concurrent: 16,
                ..Default::default()
            },
        )
        .unwrap();
    c.pool.set_queue(64, std::time::Duration::from_secs(60));
    let workers: usize = std::env::var("BENCH_WORKERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8);
    let n = 240usize;
    let next = std::sync::atomic::AtomicUsize::new(0);
    let t0 = Instant::now();
    let worker = || async {
        let mut lat = vec![];
        let mut by: HashMap<String, usize> = HashMap::new();
        loop {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if i >= n {
                return (lat, by);
            }
            let t = Instant::now();
            let (s, h, _) = c.request(&talk(i), Some(&key), &[]).await;
            assert_eq!(s, 200);
            lat.push(t.elapsed().as_secs_f64());
            *by.entry(who(&h)).or_default() += 1;
        }
    };
    let mut lat = vec![];
    let mut by: HashMap<String, usize> = HashMap::new();
    for (l, b) in futures_util::future::join_all((0..workers).map(|_| worker())).await {
        lat.extend(l);
        for (k, v) in b {
            *by.entry(k).or_default() += v;
        }
    }
    let wall = t0.elapsed().as_secs_f64();
    lat.sort_by(|a, b| a.total_cmp(b));
    let q = |p: f64| lat[((lat.len() as f64 * p) as usize).min(lat.len() - 1)];
    let mut shares: Vec<_> = by.into_iter().collect();
    shares.sort();
    println!(
        "BENCH {}",
        json!({"requests": n, "workers": workers, "wall_s": (wall * 100.0).round() / 100.0,
               "req_per_s": ((n as f64 / wall) * 10.0).round() / 10.0,
               "p50_s": (q(0.5) * 1000.0).round() / 1000.0, "p95_s": (q(0.95) * 1000.0).round() / 1000.0,
               "share": shares})
    );
    let mut c = c;
    c.close().await;
}
