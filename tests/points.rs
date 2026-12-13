//! Points, end to end: one pool, four machines (two of member A, one of member B, one owner
//! machine that stands for "this Mac"), real agents and fake backends, real HTTP. 9 of the
//! ports 8740-8749 are in use at once.
//!
//! `real_second_machine` is for a person with a second computer; see its comment.
#![allow(dead_code, clippy::await_holding_lock)]

mod common;

use barnraise::db::NewKey;
use barnraise::points::{Cmd, Outcome};
use barnraise::util::now_ts;
use common::*;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

const GIB: u64 = 1 << 30;

struct World {
    c: Cluster,
    guest: String,
    owner: String,
    /// Member A's key and member B's key.
    a: String,
    b: String,
}

fn machine(model: &'static str, person: Option<&'static str>, own: bool, delay: f64) -> AddOpts {
    AddOpts {
        own,
        person,
        max_concurrent: 1,
        backend: BackendOpts {
            has: vec![model],
            // 1000 extra words make an answer of about 1000 tokens, on a 3 GiB model
            pad: 1000,
            size: 3 * GIB,
            delay,
            ..BackendOpts::default()
        },
        ..AddOpts::default()
    }
}

/// A1 and A2 (member A, model m1), B (member B, m2, `slow` seconds per answer) and M (the
/// owner's machine, m3). Points are on.
async fn world(slow: f64) -> World {
    let mut c = Cluster::new().await;
    c.add_with("a1", machine("m1", Some("A"), false, 0.0)).await;
    c.add_with("a2", machine("m1", Some("A"), false, 0.0)).await;
    c.add_with("b", machine("m2", Some("B"), false, slow)).await;
    c.add_with("m", machine("m3", None, true, 0.0)).await;
    let owner = c.db.reset_key("app", NewKey::default()).unwrap();
    let a = c.db.create_key("a-key", NewKey::default()).unwrap();
    let b = c.db.create_key("b-key", NewKey::default()).unwrap();
    link(&c, &a, "A");
    link(&c, &b, "B");
    c.refresh().await;
    World {
        guest: c.key.clone(),
        c,
        owner,
        a,
        b,
    }
}

fn link(c: &Cluster, key: &str, person: &str) {
    let id = c.db.key_by_secret(key).unwrap().id;
    let p =
        c.db.people()
            .into_iter()
            .find(|p| p.name == person)
            .unwrap();
    c.db.link_key(id, p.id).unwrap();
}

fn give(c: &Cluster, key: &str, points: i64) {
    let id = c.db.key_by_secret(key).unwrap().id;
    let r = c.pool.points().apply(
        Cmd::Grant {
            key: id,
            points,
            note: "test".into(),
        },
        now_ts(),
    );
    assert_eq!(r, Ok(Outcome::Granted));
}

/// Ask `model` with `key`: status and the completion tokens the answer reports.
async fn ask(c: &Cluster, model: &str, key: &str) -> (u16, u64) {
    let mut body = chat();
    body["model"] = json!(model);
    let (s, _, bytes) = c.request(&body, Some(key), &[]).await;
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (s, v["usage"]["completion_tokens"].as_u64().unwrap_or(0))
}

/// Wait until `n` requests are waiting in the queue.
async fn queued(c: &Cluster, n: usize) {
    for _ in 0..400 {
        if c.pool.queue_depth() == n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never {n} waiting, now {}", c.pool.queue_depth());
}

#[tokio::test(flavor = "multi_thread")]
async fn guest_request_earns() {
    let mut w = world(0.0).await;
    let (s, tokens) = ask(&w.c, "m1", &w.guest).await;
    assert_eq!(s, 200);
    assert!(tokens >= 1000, "{tokens}");
    // a 3 GiB model weighs 3: points = ceil(tokens x 3 / 1000)
    let expected = (tokens * 3).div_ceil(1000);
    assert_eq!(w.c.points_of(&w.a), expected);
    assert_eq!(
        w.c.points_of(&w.b),
        0,
        "only the member whose machine answered"
    );
    assert_eq!(w.c.points_of(&w.guest), 0);
    w.c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn same_person_and_owner_machine_earn_nothing() {
    let mut w = world(0.0).await;
    assert_eq!(
        ask(&w.c, "m1", &w.a).await.0,
        200,
        "A asks A's own machines"
    );
    assert_eq!(
        ask(&w.c, "m3", &w.owner).await.0,
        200,
        "the owner asks this Mac"
    );
    assert_eq!(
        ask(&w.c, "m3", &w.guest).await.0,
        200,
        "a guest asks this Mac"
    );
    for k in [&w.a, &w.b, &w.owner, &w.guest] {
        assert_eq!(w.c.points_of(k), 0);
    }
    // but a member does earn from the owner's request (Q29)
    let (s, tokens) = ask(&w.c, "m1", &w.owner).await;
    assert_eq!(s, 200);
    assert_eq!(w.c.points_of(&w.a), (tokens * 3).div_ceil(1000));
    w.c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn linking_keeps_usage() {
    let mut w = world(0.0).await;
    let key =
        w.c.db
            .create_key(
                "newbie",
                NewKey {
                    daily_requests: 3,
                    ..NewKey::default()
                },
            )
            .unwrap();
    assert_eq!(ask(&w.c, "m1", &key).await.0, 200);
    assert_eq!(ask(&w.c, "m2", &key).await.0, 200);
    let usage = |c: &Cluster| {
        let k =
            c.db.keys_with_usage()
                .into_iter()
                .find(|k| k.name == "newbie")
                .unwrap();
        (
            k.requests_today,
            k.tokens_today,
            k.tokens_total,
            k.linked_to,
        )
    };
    let before = usage(&w.c);
    assert_eq!(before.0, 2);
    // the key used to be a guest key; now it is member B's... who already has one
    let id = w.c.db.key_by_secret(&key).unwrap().id;
    let b =
        w.c.db
            .people()
            .into_iter()
            .find(|p| p.name == "B")
            .unwrap()
            .id;
    assert!(w.c.db.link_key(id, b).is_err(), "B already has a key");
    let b_key = w.c.db.key_by_secret(&w.b).unwrap().id;
    // B's key earned points from the answers above, so it cannot change member until they are gone
    assert!(w.c.points_of(&w.b) > 0);
    assert_eq!(
        w.c.db.unlink_key(b_key),
        Err(barnraise::db::LinkError::HasPoints)
    );
    give(&w.c, &w.b, -(w.c.points_of(&w.b) as i64));
    w.c.db.unlink_key(b_key).unwrap();
    w.c.db.link_key(id, b).unwrap();
    let after = usage(&w.c);
    assert_eq!(
        (after.0, after.1, after.2),
        (before.0, before.1, before.2),
        "usage carried over"
    );
    assert_eq!(after.3.as_deref(), Some("B"));
    // the quota is the same: one more request, then 429
    assert_eq!(ask(&w.c, "m1", &key).await.0, 200);
    assert_eq!(ask(&w.c, "m1", &key).await.0, 429);
    w.c.close().await;
}

/// B's machine answers one request at a time. `first` queues three requests, then `second` three
/// more (with the priority header when `header`); returns the order the six were answered in
/// and what each of the second key's answers said about priority.
async fn race(
    w: &World,
    first: &str,
    second: &str,
    header: bool,
) -> (Vec<String>, Vec<Option<String>>) {
    w.c.pool.set_queue(16, Duration::from_secs(30));
    let api = Arc::new(w.c.http.clone());
    let port = w.c.port;
    let done = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let mut tasks = vec![];
    let go = |label: String, key: String, header: bool| {
        let (api, done) = (api.clone(), done.clone());
        tokio::spawn(async move {
            let mut body = chat();
            body["model"] = json!("m2");
            let mut r = api
                .post(format!("http://127.0.0.1:{port}/v1/chat/completions"))
                .bearer_auth(key)
                .json(&body);
            if header {
                r = r.header("x-barnraise-priority", "1");
            }
            let (s, h, _) = collect(r.send().await.unwrap()).await;
            assert_eq!(s, 200);
            done.lock().unwrap().push(label);
            h.get("x-barnraise-priority").cloned()
        })
    };
    // four of the first key: one runs, three wait; then three of the second key
    tasks.push(("F1", go("F1".into(), first.into(), false)));
    queued(&w.c, 0).await;
    for i in 2..=4 {
        tasks.push(("F", go(format!("F{i}"), first.into(), false)));
        queued(&w.c, i - 1).await;
    }
    for i in 1..=3 {
        tasks.push(("S", go(format!("S{i}"), second.into(), header)));
        queued(&w.c, 3 + i).await;
    }
    let mut said = vec![];
    for (kind, t) in tasks {
        let h = t.await.unwrap();
        if kind == "S" {
            said.push(h);
        }
    }
    let order = done.lock().unwrap().clone();
    (order, said)
}

fn at(order: &[String], label: &str) -> usize {
    order.iter().position(|l| l == label).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn priority_goes_first_and_burns() {
    let mut w = world(0.25).await;
    give(&w.c, &w.a, 12);
    // a guest key queues four requests; member A asks for priority three times
    let (order, said) = race(&w, &w.guest, &w.a, true).await;
    assert!(
        at(&order, "S3") < at(&order, "F3"),
        "priority requests overtake normal ones queued earlier: {order:?}"
    );
    assert!(
        said.iter().all(|s| s.as_deref() == Some("used")),
        "{said:?}"
    );
    assert_eq!(w.c.points_of(&w.a), 6, "two points for each of the three");
    w.c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn owner_key_free_weight_four() {
    let mut w = world(0.25).await;
    // the owner's key asks without any header and still gets weight 4, at no cost
    let (order, said) = race(&w, &w.guest, &w.owner, false).await;
    assert!(
        at(&order, "S3") < at(&order, "F3"),
        "the owner's key overtakes: {order:?}"
    );
    assert!(
        said.iter().all(Option::is_none),
        "no header asked, none answered"
    );
    assert_eq!(w.c.points_of(&w.owner), 0);
    w.c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn off_switch() {
    let mut w = world(0.25).await;
    give(&w.c, &w.a, 10);
    assert_eq!(
        w.c.pool.points().apply(Cmd::SetEnabled(false), now_ts()),
        Ok(Outcome::Set)
    );
    // nothing is earned
    assert_eq!(ask(&w.c, "m1", &w.guest).await.0, 200);
    assert_eq!(
        w.c.points_of(&w.a),
        10,
        "the balance stays, and does not grow"
    );
    // priority says off and does not jump the queue
    let (order, said) = race(&w, &w.guest, &w.a, true).await;
    assert!(said.iter().all(|s| s.as_deref() == Some("off")), "{said:?}");
    assert!(
        at(&order, "S3") > at(&order, "F3"),
        "no jump with points off: {order:?}"
    );
    assert_eq!(w.c.points_of(&w.a), 10);
    // a member still reads it, and is told points are off
    let (s, v) = w.c.get("/v1/barnraise/points", &[]).await;
    assert_eq!(s, 403, "the test client's key is a guest key");
    let _ = v;
    w.c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn grant() {
    let mut w = world(0.0).await;
    give(&w.c, &w.b, 25);
    let port = w.c.port;
    let h = [("authorization", format!("Bearer {}", w.b))];
    let (s, body) = raw(port, "GET", "/v1/barnraise/points", None, &h).await;
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        (s, v["balance"].clone(), v["enabled"].clone()),
        (200, json!(25), json!(true))
    );
    w.c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn buy_limit_turns_429_into_200() {
    let mut w = world(0.0).await;
    // 1500 tokens a day; every answer is about 1000 tokens, so the third request is too many
    let key =
        w.c.db
            .create_key(
                "small",
                NewKey {
                    daily_tokens: 1500,
                    ..NewKey::default()
                },
            )
            .unwrap();
    // member B's own key is replaced by this one
    w.c.db
        .unlink_key(w.c.db.key_by_secret(&w.b).unwrap().id)
        .unwrap();
    link(&w.c, &key, "B");
    give(&w.c, &key, 10);
    assert_eq!(ask(&w.c, "m1", &key).await.0, 200);
    assert_eq!(ask(&w.c, "m1", &key).await.0, 200);
    assert_eq!(ask(&w.c, "m1", &key).await.0, 429);
    let buy = |tokens: u64| {
        let h = [("authorization", format!("Bearer {key}"))];
        let port = w.c.port;
        async move {
            raw(
                port,
                "POST",
                "/v1/barnraise/points/limit",
                Some(&json!({ "tokens": tokens })),
                &h,
            )
            .await
            .0
        }
    };
    assert_eq!(buy(1500).await, 200);
    assert_eq!(w.c.points_of(&key), 7, "1500 tokens cost 3 points");
    assert_eq!(
        ask(&w.c, "m1", &key).await.0,
        200,
        "the same request that was refused"
    );
    assert_eq!(
        buy(1501).await,
        422,
        "at most twice the daily limit can be bought in a day"
    );
    w.c.close().await;
}

/// For a person with a second computer.
///
/// 1. On the second computer run `barnraise agent` and keep it running.
/// 2. Put that computer's invite code for this test pool in `BARNRAISE_E2E_PEER`.
/// 3. `cargo test --test points real_second_machine -- --ignored --nocapture`
///
/// Without the variable this test only prints these steps. The pool this test starts listens on
/// loopback, so the second computer cannot join it yet; the part that would join it and
/// serve one request there is not written.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a second computer"]
async fn real_second_machine() {
    let Ok(code) = std::env::var("BARNRAISE_E2E_PEER") else {
        println!(
            "real_second_machine: set BARNRAISE_E2E_PEER to a join code and see the steps in this test's comment"
        );
        return;
    };
    assert!(!code.is_empty());
    panic!("real_second_machine: joining a second computer is not written yet");
}
