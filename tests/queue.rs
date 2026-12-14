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
        self.chat_with(key, &[]).await
    }

    async fn chat_with(&self, key: Option<&str>, headers: &[(&str, &str)]) -> Resp {
        let mut r = self
            .http
            .post(format!(
                "http://127.0.0.1:{}/v1/chat/completions",
                self.port
            ))
            .bearer_auth(key.unwrap_or(&self.key))
            .json(&chat());
        for (k, v) in headers {
            r = r.header(*k, *v);
        }
        collect(r.send().await.unwrap()).await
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

/// Wait (up to 5 s) until `ready` holds; a race on a fixed sleep proves nothing under load.
async fn until(what: &str, ready: impl Fn() -> bool) {
    for _ in 0..500 {
        if ready() {
            return;
        }
        sleep(10).await;
    }
    panic!("gave up waiting for {what}");
}

/// The `n`th request (from 0) of a run has been sent: the first holds the only place, each
/// later one is waiting in the queue behind it.
async fn is_placed_or_queued(c: &Cluster, n: usize) {
    if n == 0 {
        until("the first request to be running", || {
            c.members["a"].agent.in_flight() == 1
        })
        .await;
    } else {
        until("the request to join the queue", || {
            c.pool.queue_depth() >= n
        })
        .await;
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
    for (n, (label, key)) in [
        ("A", None),
        ("A", None),
        ("A", None),
        ("A", None),
        ("B", Some(key_b.clone())),
        ("B", Some(key_b.clone())),
    ]
    .into_iter()
    .enumerate()
    {
        let (api, done) = (api.clone(), done.clone());
        tasks.push(tokio::spawn(async move {
            let r = api.chat_as(key.as_deref()).await;
            assert_eq!(r.0, 200);
            done.lock().unwrap().push(label);
        }));
        is_placed_or_queued(&c, n).await;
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

/// A member called `name` with a key and `points` points.
fn member_with_points(c: &Cluster, name: &str, points: i64) -> String {
    member_with_key(c, name, points, NewKey::default())
}

fn member_with_key(c: &Cluster, name: &str, points: i64, new: NewKey) -> String {
    use barnraise::points::Cmd;
    c.db.create_invite(1, 1.0, false, Some(name)).unwrap();
    let key = c.db.create_key(&format!("{name}-key"), new).unwrap();
    let id = c.db.key_by_secret(&key).unwrap().id;
    let person =
        c.db.people()
            .into_iter()
            .find(|p| p.name == name)
            .unwrap()
            .id;
    c.db.link_key(id, person).unwrap();
    c.pool
        .points()
        .apply(
            Cmd::Grant {
                key: id,
                points,
                note: "test".into(),
            },
            barnraise::util::now_ts(),
        )
        .unwrap();
    key
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_that_spends_points_is_served_ahead_of_normal_requests_queued_earlier() {
    let mut c = Cluster::new().await;
    c.add_with("a", busy(0.25)).await;
    c.pool.set_queue(16, Duration::from_secs(20));
    let pat = member_with_points(&c, "pat", 12);
    c.refresh().await;
    let api = Api::of(&c);
    let done = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let mut tasks = vec![];
    // a normal key queues four requests, then pat asks three times for priority
    let plan: Vec<(String, Option<String>, bool)> = (1..=4)
        .map(|i| (format!("A{i}"), None, false))
        .chain((1..=3).map(|i| (format!("P{i}"), Some(pat.clone()), true)))
        .collect();
    for (n, (label, key, priority)) in plan.into_iter().enumerate() {
        let (api, done) = (api.clone(), done.clone());
        tasks.push(tokio::spawn(async move {
            let h: &[(&str, &str)] = if priority {
                &[("x-barnraise-priority", "1")]
            } else {
                &[]
            };
            let r = api.chat_with(key.as_deref(), h).await;
            assert_eq!(r.0, 200);
            done.lock().unwrap().push(label);
            r.1.get("x-barnraise-priority").cloned()
        }));
        is_placed_or_queued(&c, n).await;
    }
    let mut said = vec![];
    for t in tasks {
        said.push(t.await.unwrap());
    }
    let order = done.lock().unwrap().clone();
    let at = |l: &str| order.iter().position(|x| x == l).unwrap();
    assert!(
        at("P3") < at("A3"),
        "priority requests go before normal ones queued earlier: {order:?}"
    );
    assert!(
        said[..4].iter().all(Option::is_none),
        "no header asked, none answered"
    );
    assert!(
        said[4..].iter().all(|s| s.as_deref() == Some("used")),
        "{said:?}"
    );
    assert_eq!(
        c.points_of(&pat),
        6,
        "three served requests burned two points each"
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_priority_request_that_times_out_in_the_queue_gets_its_points_back() {
    let mut c = Cluster::new().await;
    c.add_with("a", busy(2.0)).await;
    c.pool.set_queue(16, Duration::from_millis(600));
    let pat = member_with_points(&c, "pat", 10);
    c.refresh().await;
    let api = Api::of(&c);
    let running = {
        let api = api.clone();
        tokio::spawn(async move { api.chat().await.0 })
    };
    sleep(200).await;
    let r = api
        .chat_with(Some(&pat), &[("x-barnraise-priority", "1")])
        .await;
    assert_eq!(r.0, 503, "nobody became free in time");
    assert_eq!(
        c.points_of(&pat),
        10,
        "the two points burned for the wait came back"
    );
    // the audit table shows both, and they cancel out
    let rows = c.db.export_replica(0, 100).points_event;
    let rows: Vec<(&str, i64)> = rows.iter().map(|e| (e.kind.as_str(), e.delta)).collect();
    assert!(rows.contains(&("burn", -2)), "{rows:?}");
    assert!(rows.contains(&("refund", 2)), "{rows:?}");
    // /metrics tells both: 2 burned and 2 given back
    *c.pool.metrics_token.lock().unwrap() = "bra_q".into();
    let (_, text) = raw(c.port, "GET", "/metrics", None, &auth("bra_q")).await;
    let text = String::from_utf8_lossy(&text).to_string();
    assert!(
        text.contains("\nbarnraise_points_burned_total 2\n"),
        "{text}"
    );
    assert!(
        text.contains("\nbarnraise_points_refunded_total 2\n"),
        "{text}"
    );
    running.await.unwrap();
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_priority_header_says_why_priority_was_not_used() {
    use barnraise::points::PointsStore;
    let mut c = Cluster::new().await;
    c.add_with("a", busy(0.3)).await;
    c.pool.set_queue(16, Duration::from_secs(20));
    let rich = member_with_points(&c, "rich", 10);
    let poor = member_with_points(&c, "poor", 1);
    let owner = c.db.reset_key("app", NewKey::default()).unwrap();
    c.refresh().await;
    let api = Api::of(&c);
    let ask = |key: String| {
        let api = api.clone();
        async move {
            let r = api
                .chat_with(Some(&key), &[("x-barnraise-priority", "1")])
                .await;
            assert_eq!(r.0, 200);
            r.1.get("x-barnraise-priority").cloned()
        }
    };
    // each request below has to queue: keep the machine busy before it
    let hold = || {
        let api = api.clone();
        tokio::spawn(async move {
            api.chat().await;
        })
    };
    let mut held = vec![];
    for (key, why, expect) in [
        (c.key.clone(), "a guest key", "unavailable"),
        (poor.clone(), "fewer than 2 points", "unavailable"),
        (owner.clone(), "the owner's key, free", "used"),
    ] {
        held.push(hold());
        until("the machine to be busy", || {
            c.members["a"].agent.in_flight() == 1
        })
        .await;
        assert_eq!(ask(key).await.as_deref(), Some(expect), "{why}");
    }
    assert_eq!(c.points_of(&poor), 1, "nothing was burned");
    c.db.set_enabled(false).unwrap();
    for (key, why, expect) in [
        (rich.clone(), "points off", "off"),
        (
            owner.clone(),
            "the owner keeps weight 4 with points off",
            "used",
        ),
    ] {
        held.push(hold());
        until("the machine to be busy", || {
            c.members["a"].agent.in_flight() == 1
        })
        .await;
        assert_eq!(ask(key).await.as_deref(), Some(expect), "{why}");
    }
    assert_eq!(c.points_of(&rich), 10);
    for h in held {
        h.await.unwrap();
    }
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_asks_for_priority_and_is_placed_at_once_says_unused_and_burns_nothing() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    let rich = member_with_points(&c, "rich", 10);
    c.refresh().await;
    let r = Api::of(&c)
        .chat_with(Some(&rich), &[("x-barnraise-priority", "1")])
        .await;
    assert_eq!(r.0, 200);
    assert_eq!(
        r.1.get("x-barnraise-priority").map(String::as_str),
        Some("unused")
    );
    assert_eq!(c.points_of(&rich), 10, "nothing was burned");
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backlogged_priority_key_gets_four_times_the_grants_in_a_closed_loop() {
    let mut c = Cluster::new().await;
    for n in ["a", "b", "c"] {
        c.add_with(
            n,
            AddOpts {
                max_concurrent: 3,
                ..busy(0.2)
            },
        )
        .await;
    }
    c.pool.set_queue(64, Duration::from_secs(30));
    let many = || NewKey {
        max_concurrent: 100,
        ..NewKey::default()
    };
    let keys = [
        (false, c.db.create_key("n1", many()).unwrap()),
        (false, c.db.create_key("n2", many()).unwrap()),
        (true, member_with_key(&c, "pat", 100_000, many())),
        (true, member_with_key(&c, "quinn", 100_000, many())),
    ];
    c.refresh().await;
    let api = Api::of(&c);
    // the first seconds fill the queue (the first answers are placed at once); count after that
    let warm = Instant::now() + Duration::from_secs(2);
    let stop = warm + Duration::from_secs(6);
    let mut tasks = vec![];
    // twenty clients per key, each sending its next request as soon as the last answer ends
    for (priority, key) in keys {
        for _ in 0..20 {
            let (api, key) = (api.clone(), key.clone());
            tasks.push(tokio::spawn(async move {
                let h: &[(&str, &str)] = if priority {
                    &[("x-barnraise-priority", "1")]
                } else {
                    &[]
                };
                let mut served = 0u32;
                while Instant::now() < stop {
                    let ok = api.chat_with(Some(&key), h).await.0 == 200;
                    // answers after the stop come while the queue drains, equal for all keys
                    let now = Instant::now();
                    if ok && now > warm && now < stop {
                        served += 1;
                    }
                }
                (priority, served)
            }));
        }
    }
    let (mut normal, mut prio) = (0, 0);
    for t in tasks {
        let (p, n) = t.await.unwrap();
        *(if p { &mut prio } else { &mut normal }) += n;
    }
    eprintln!("normal {normal} priority {prio}");
    let ratio = f64::from(prio) / f64::from(normal.max(1));
    assert!(
        (3.4..=4.6).contains(&ratio),
        "weight 4 against weight 1 while both are backlogged: normal {normal}, priority {prio}"
    );
    c.close().await;
}
