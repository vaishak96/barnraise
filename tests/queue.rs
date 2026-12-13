//! The job queue: waiting instead of failing, per-key caps, expiry, fair share, cancellation.
#![allow(dead_code, clippy::await_holding_lock)]

mod common;

use barnraise::db::NewKey;
use common::*;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What a client task needs, so tasks need not own the whole cluster.
#[derive(Clone)]
struct Api {
    http: reqwest::Client,
    port: u16,
    key: String,
}

impl Api {
    fn of(c: &Cluster) -> Api {
        Api {
            http: c.http.clone(),
            port: c.port,
            key: c.key.clone(),
        }
    }

    async fn chat_as(&self, key: Option<&str>) -> Resp {
        let r = self
            .http
            .post(format!(
                "http://127.0.0.1:{}/v1/chat/completions",
                self.port
            ))
            .bearer_auth(key.unwrap_or(&self.key))
            .json(&chat())
            .send()
            .await
            .unwrap();
        collect(r).await
    }

    async fn chat(&self) -> Resp {
        self.chat_as(None).await
    }
}

fn busy(delay: f64) -> AddOpts {
    AddOpts {
        max_concurrent: 1,
        backend: BackendOpts {
            delay,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn sleep(ms: u64) -> tokio::time::Sleep {
    tokio::time::sleep(Duration::from_millis(ms))
}

#[tokio::test(flavor = "multi_thread")]
async fn jobs_wait_for_a_free_member_instead_of_failing() {
    let mut c = Cluster::new().await;
    c.add_with("a", busy(0.3)).await;
    c.pool.set_queue(8, Duration::from_secs(10));
    c.refresh().await;
    let t = Instant::now();
    let api = Api::of(&c);
    let tasks: Vec<_> = (0..3)
        .map(|_| {
            let api = api.clone();
            tokio::spawn(async move { api.chat().await.0 })
        })
        .collect();
    let mut codes = vec![];
    for t in tasks {
        codes.push(t.await.unwrap());
    }
    assert_eq!(
        codes,
        [200, 200, 200],
        "nobody gets a 503 while a member is merely busy"
    );
    assert!(
        t.elapsed() >= Duration::from_millis(850),
        "one at a time: {:?}",
        t.elapsed()
    );
    let counts = c.db.queue_counts_today();
    assert_eq!(counts.get("served"), Some(&2), "{counts:?}");
    assert_eq!(c.pool.snapshot()["queue"]["depth"], 0);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn each_key_may_queue_only_up_to_its_cap() {
    let mut c = Cluster::new().await;
    c.add_with("a", busy(1.0)).await;
    c.pool.set_queue(1, Duration::from_secs(10));
    c.refresh().await;
    let api = Api::of(&c);
    let mut tasks = vec![];
    for _ in 0..3 {
        let api = api.clone();
        tasks.push(tokio::spawn(async move { api.chat().await }));
        sleep(150).await;
    }
    let mut res = vec![];
    for t in tasks {
        res.push(t.await.unwrap());
    }
    assert_eq!(
        res.iter().map(|r| r.0).collect::<Vec<_>>(),
        [200, 200, 429],
        "running, queued, over the cap"
    );
    assert!(res[2].1.contains_key("retry-after"));
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_that_waits_too_long_gets_503_with_retry_after() {
    let mut c = Cluster::new().await;
    c.add_with("a", busy(3.0)).await;
    c.pool.set_queue(8, Duration::from_millis(800));
    c.refresh().await;
    let api = Api::of(&c);
    let first = {
        let api = api.clone();
        tokio::spawn(async move { api.chat().await.0 })
    };
    sleep(200).await;
    let t = Instant::now();
    let (s, h, body) = c.chat().await;
    assert_eq!(s, 503);
    assert!(h.contains_key("retry-after"), "{h:?}");
    assert!(
        t.elapsed() >= Duration::from_millis(700) && t.elapsed() < Duration::from_secs(2),
        "{:?}",
        t.elapsed()
    );
    assert!(String::from_utf8_lossy(&body).contains("within"));
    assert_eq!(c.db.queue_counts_today().get("expired"), Some(&1));
    assert_eq!(c.pool.snapshot()["queue"]["depth"], 0);
    assert_eq!(first.await.unwrap(), 200, "the running job is unaffected");
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_keys_share_a_busy_member_fairly() {
    let mut c = Cluster::new().await;
    c.add_with("a", busy(0.25)).await;
    c.pool.set_queue(16, Duration::from_secs(20));
    let key_b = c.db.create_key("light", NewKey::default()).unwrap();
    c.refresh().await;
    let api = Api::of(&c);
    let done = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
    let mut tasks = vec![];
    // the heavy key queues four jobs first, then the light key arrives with two
    for (label, key) in [
        ("A", None),
        ("A", None),
        ("A", None),
        ("A", None),
        ("B", Some(key_b.clone())),
        ("B", Some(key_b.clone())),
    ] {
        let (api, done) = (api.clone(), done.clone());
        tasks.push(tokio::spawn(async move {
            let r = api.chat_as(key.as_deref()).await;
            assert_eq!(r.0, 200);
            done.lock().unwrap().push(label);
        }));
        sleep(60).await;
    }
    for t in tasks {
        t.await.unwrap();
    }
    let order = done.lock().unwrap().clone();
    // A1 was already running; then the keys alternate: A2, B1, A3, B2, A4
    assert_eq!(order, ["A", "A", "B", "A", "B", "A"], "{order:?}");
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_disconnects_while_queued_cancels_its_job() {
    let mut c = Cluster::new().await;
    c.add_with("a", busy(1.0)).await;
    c.pool.set_queue(8, Duration::from_secs(30));
    c.refresh().await;
    let api = Api::of(&c);
    let first = {
        let api = api.clone();
        tokio::spawn(async move { api.chat().await.0 })
    };
    sleep(200).await;
    // a client with a short patience: it drops the connection while its job is queued
    let impatient = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(300))
        .build()
        .unwrap();
    let r = impatient
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", c.port))
        .bearer_auth(&c.key)
        .json(&chat())
        .send()
        .await;
    assert!(r.is_err(), "the client should have given up");
    sleep(200).await;
    assert_eq!(
        c.pool.snapshot()["queue"]["depth"],
        0,
        "the abandoned job left the queue"
    );
    assert_eq!(first.await.unwrap(), 200);
    sleep(300).await;
    assert_eq!(
        c.members["a"].backend.requests(),
        1,
        "the cancelled job never reached a member"
    );
    assert_eq!(c.db.queue_counts_today().get("cancelled"), Some(&1));
    assert_eq!(c.members["a"].agent.in_flight(), 0);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_queues_leaves_one_wait_for_the_pod() {
    use barnraise::pod::WaitKind;
    let mut c = Cluster::new().await;
    c.add_with("a", busy(0.3)).await;
    c.pool.set_queue(8, Duration::from_secs(10));
    c.refresh().await;
    let api = Api::of(&c);
    let first = {
        let api = api.clone();
        tokio::spawn(async move { api.chat().await.0 })
    };
    sleep(100).await; // the first request holds the only place
    assert_eq!(api.chat().await.0, 200);
    assert_eq!(first.await.unwrap(), 200);
    let waits = c.pool.pod().waits();
    assert_eq!(waits.len(), 1, "{waits:?}");
    assert_eq!(
        (waits[0].model.as_str(), waits[0].kind),
        ("m1", WaitKind::Queued)
    );
    assert!(
        waits[0].waited_s > 0.15 && waits[0].waited_s < 5.0,
        "{waits:?}"
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_404_leaves_a_no_machine_wait_whether_the_model_is_too_big_or_unknown() {
    use barnraise::pod::WaitKind;
    let mut c = Cluster::new().await;
    // listed, but 1 PB cannot fit this machine's memory: `listed` stays false after `fits`
    let big = AddOpts {
        backend: BackendOpts {
            size: 1_000_000_000_000_000,
            ..Default::default()
        },
        ..Default::default()
    };
    c.add_with("a", big).await;
    c.refresh().await;
    assert_eq!(c.chat().await.0, 404);
    let ghost =
        serde_json::json!({"model": "ghost", "messages": [{"role": "user", "content": "hi"}]});
    assert_eq!(c.request(&ghost, None, &[]).await.0, 404);
    let waits = c.pool.pod().waits();
    let got: Vec<_> = waits.iter().map(|w| (w.model.as_str(), w.kind)).collect();
    assert_eq!(
        got,
        [("m1", WaitKind::NoMachine), ("ghost", WaitKind::NoMachine)]
    );
    c.close().await;
}
