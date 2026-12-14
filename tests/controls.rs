//! Auth on every hop, quotas, keep-local, owner controls, leaving (port of tests/test_controls.py).
mod common;
use barnraise::db::NewKey;
use chrono::NaiveDate;
use common::*;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

fn bearer(t: &str) -> Vec<(&'static str, String)> {
    auth(t)
}

fn bo(f: impl FnOnce(&mut BackendOpts)) -> BackendOpts {
    let mut b = BackendOpts::default();
    f(&mut b);
    b
}

#[tokio::test(flavor = "multi_thread")]
async fn pool_requires_a_valid_key_on_every_route() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.refresh().await;
    assert_eq!(raw(c.port, "GET", "/v1/models", None, &[]).await.0, 401);
    assert_eq!(
        raw(c.port, "POST", "/v1/chat/completions", Some(&chat()), &[])
            .await
            .0,
        401
    );
    let bad = bearer("br-wrong");
    assert_eq!(raw(c.port, "GET", "/v1/models", None, &bad).await.0, 401);
    assert_eq!(
        raw(c.port, "POST", "/v1/chat/completions", Some(&chat()), &bad)
            .await
            .0,
        401
    );
    assert_eq!(c.members["a"].backend.requests(), 0);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_requires_its_token() {
    let mut c = Cluster::new().await;
    let m = c.add("a").await;
    let port = m.port;
    assert_eq!(raw(port, "GET", "/barnraise/info", None, &[]).await.0, 401);
    assert_eq!(
        raw(port, "POST", "/v1/chat/completions", Some(&chat()), &[])
            .await
            .0,
        401
    );
    assert_eq!(
        raw(
            port,
            "POST",
            "/v1/chat/completions",
            Some(&chat()),
            &bearer("nope")
        )
        .await
        .0,
        401
    );
    assert_eq!(
        raw(port, "GET", "/barnraise/info", None, &bearer(&m.token()))
            .await
            .0,
        200
    );
    assert_eq!(m.backend.requests(), 0);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn control_endpoints_need_the_local_control_token() {
    let mut c = Cluster::new().await;
    let m = c.add("a").await;
    let port = m.port;
    let b = json!({});
    // the pool's token must not work
    assert_eq!(
        raw(
            port,
            "POST",
            "/barnraise/control/leave",
            Some(&b),
            &bearer(&m.token())
        )
        .await
        .0,
        401
    );
    assert_eq!(
        raw(
            port,
            "POST",
            "/barnraise/control/pause",
            Some(&b),
            &bearer(&m.control_token())
        )
        .await
        .0,
        200
    );
    assert!(m.agent.cfg().paused);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn registration_needs_a_valid_single_use_invite() {
    let mut c = Cluster::new().await;
    let body = json!({"name": "x", "url": "https://127.0.0.1:1", "fp": "a".repeat(64), "token": "t".repeat(30)});
    let post = |b: Value| {
        let port = c.port;
        async move { raw(port, "POST", "/pool/register", Some(&b), &[]).await.0 }
    };
    assert_eq!(post(body.clone()).await, 403);
    assert_eq!(post(json!({"name": "x", "url": "https://127.0.0.1:1", "fp": "a".repeat(64), "token": "t".repeat(30), "invite": "bri_forged"})).await, 403);
    let inv = c.db.create_invite(1, 1.0, false, None).unwrap();
    let mut with = body.clone();
    with["invite"] = json!(inv);
    assert_eq!(post(with.clone()).await, 200);
    with["name"] = json!("y");
    assert_eq!(post(with).await, 403);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_joining_with_a_named_invite_belongs_to_that_member() {
    let mut c = Cluster::new().await;
    let named = c.db.create_invite(1, 1.0, false, Some("cleo")).unwrap();
    let plain = c.db.create_invite(1, 1.0, false, None).unwrap();
    let join = |name: &str, invite: &str| {
        json!({"name": name, "url": "https://127.0.0.1:1", "fp": "a".repeat(64),
               "token": "t".repeat(30), "invite": invite})
    };
    let port = c.port;
    for (name, invite) in [("cleo-mac", &named), ("dev-box", &plain)] {
        let r = raw(
            port,
            "POST",
            "/pool/register",
            Some(&join(name, invite)),
            &[],
        )
        .await;
        assert_eq!(r.0, 200);
    }
    let people = c.db.people();
    let cleo = people.iter().find(|p| p.name == "cleo").unwrap().id;
    assert_eq!(c.db.person_of_member("cleo-mac"), Some(cleo));
    let dev = people.iter().find(|p| p.name == "dev-box").unwrap().id;
    assert_eq!(
        c.db.person_of_member("dev-box"),
        Some(dev),
        "else a person named after the machine"
    );
    assert!(people.iter().all(|p| p.name != "cleo-mac"));
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_linked_key_passes_quota_and_routing_like_any_other() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    let secret =
        c.db.create_key(
            "linked",
            NewKey {
                daily_requests: 2,
                ..NewKey::default()
            },
        )
        .unwrap();
    let id = c.db.key_by_secret(&secret).unwrap().id;
    c.db.create_invite(1, 1.0, false, Some("cleo")).unwrap();
    let cleo =
        c.db.people()
            .into_iter()
            .find(|p| p.name == "cleo")
            .unwrap()
            .id;
    c.db.link_key(id, cleo).unwrap();
    let ask = async || c.request(&chat(), Some(&secret), &[]).await.0;
    assert_eq!(ask().await, 200);
    assert_eq!(ask().await, 200);
    assert_eq!(ask().await, 429, "the daily request limit still applies");
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_member_reads_their_own_points_and_a_guest_key_is_told_it_has_none() {
    let mut c = Cluster::new().await;
    c.add("ann").await;
    let ann = c.db.create_key("ann-key", NewKey::default()).unwrap();
    let ann_id = c.db.key_by_secret(&ann).unwrap().id;
    let person = c.db.person_of_member("ann").unwrap();
    c.db.link_key(ann_id, person).unwrap();
    let owner = c.db.reset_key("app", NewKey::default()).unwrap();
    let get = |c: &Cluster, key: &str| {
        let port = c.port;
        let h = [("authorization", format!("Bearer {key}"))];
        async move {
            let (s, body) = raw(port, "GET", "/v1/barnraise/points", None, &h).await;
            (
                s,
                serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null),
                body,
            )
        }
    };
    let (s, _, body) = get(&c, &c.key).await;
    assert_eq!(s, 403);
    assert!(contains(&body, b"guest key"));
    assert_eq!(
        get(&c, &owner).await.0,
        403,
        "the owner's key holds no points"
    );
    assert_eq!(get(&c, "br-nope").await.0, 401);

    use barnraise::points::{Cmd, Outcome};
    let granted = c.pool.points().apply(
        Cmd::Grant {
            key: ann_id,
            points: 12,
            note: "t".into(),
        },
        barnraise::util::now_ts(),
    );
    assert_eq!(granted, Ok(Outcome::Granted));
    let (s, v, _) = get(&c, &ann).await;
    assert_eq!(s, 200);
    assert_eq!(
        (
            v["balance"].clone(),
            v["earned_today"].clone(),
            v["enabled"].clone()
        ),
        (json!(12), json!(0), json!(true))
    );
    assert!(v["oldest_expiry"].as_u64().unwrap() > 0);

    assert!(c.db.revoke_key("ann-key"));
    assert_eq!(get(&c, &ann).await.0, 401, "a revoked key reads nothing");
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn points_buy_back_a_key_that_hit_its_daily_limit_and_every_refusal_has_its_code() {
    use barnraise::points::{Cmd, PointsStore};
    let mut c = Cluster::new().await;
    c.add("ann").await;
    // 20 tokens a day: two answers of 11 tokens pass it
    let key =
        c.db.create_key(
            "ann-key",
            NewKey {
                daily_tokens: 20,
                ..NewKey::default()
            },
        )
        .unwrap();
    let id = c.db.key_by_secret(&key).unwrap().id;
    c.db.link_key(id, c.db.person_of_member("ann").unwrap())
        .unwrap();
    // the owner's key is limited on paper too, to show that the limit is skipped
    let owner =
        c.db.reset_key(
            "app",
            NewKey {
                daily_tokens: 5,
                daily_requests: 1,
                ..NewKey::default()
            },
        )
        .unwrap();
    let grant = |n: i64| {
        c.pool
            .points()
            .apply(
                Cmd::Grant {
                    key: id,
                    points: n,
                    note: "t".into(),
                },
                barnraise::util::now_ts(),
            )
            .unwrap();
    };
    let buy = |key: &str, tokens: i64| {
        let port = c.port;
        let h = [("authorization", format!("Bearer {key}"))];
        let body = json!({ "tokens": tokens });
        async move {
            let (s, b) = raw(port, "POST", "/v1/barnraise/points/limit", Some(&body), &h).await;
            (
                s,
                serde_json::from_slice::<Value>(&b).unwrap_or(Value::Null),
            )
        }
    };
    let ask = || async { c.request(&chat(), Some(&key), &[]).await.0 };
    assert_eq!(ask().await, 200);
    assert_eq!(ask().await, 200);
    assert_eq!(ask().await, 429, "22 tokens used, the limit is 20");

    // no points yet: 402, and nothing changes
    assert_eq!(buy(&key, 20).await.0, 402);
    assert_eq!(c.points_of(&key), 0);
    assert_eq!(ask().await, 429);

    grant(5);
    let (s, v) = buy(&key, 20).await;
    assert_eq!(
        (s, v["bought"].clone(), v["points"].clone()),
        (200, json!(20), json!(1))
    );
    assert_eq!(c.points_of(&key), 4, "one point for up to 500 tokens");
    assert_eq!(
        ask().await,
        200,
        "the raised limit lets the next request through"
    );

    // more than twice the daily limit in all: 422
    assert_eq!(buy(&key, 21).await.0, 422);
    assert_eq!(c.points_of(&key), 4);
    // a guest key, the owner's key, and points off: 403
    assert_eq!(buy(&c.key, 20).await.0, 403);
    assert_eq!(buy(&owner, 20).await.0, 403);
    c.db.set_enabled(false).unwrap();
    assert_eq!(buy(&key, 1).await.0, 403);
    c.db.set_enabled(true).unwrap();
    assert_eq!(buy(&key, 0).await.0, 400, "a number of tokens is needed");
    assert_eq!(buy("br-nope", 1).await.0, 401);

    // the owner's key is never limited
    for _ in 0..3 {
        assert_eq!(c.request(&chat(), Some(&owner), &[]).await.0, 200);
    }
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn expired_invite_rejected() {
    let mut c = Cluster::new().await;
    let inv = c.db.create_invite(1, -1.0, false, None).unwrap();
    let body = json!({"name": "x", "url": "https://127.0.0.1:1", "fp": "a".repeat(64), "token": "t".repeat(30), "invite": inv});
    assert_eq!(
        raw(c.port, "POST", "/pool/register", Some(&body), &[])
            .await
            .0,
        403
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn name_cannot_be_hijacked_without_its_token() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    let inv = c.db.create_invite(1, 1.0, false, None).unwrap();
    let body = json!({"name": "a", "url": "https://127.0.0.1:2", "fp": "b".repeat(64), "token": "z".repeat(30), "invite": inv});
    assert_eq!(
        raw(c.port, "POST", "/pool/register", Some(&body), &[])
            .await
            .0,
        403
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn leave_needs_the_members_token() {
    let mut c = Cluster::new().await;
    let tok = c.add("a").await.token();
    let b = json!({"name": "a"});
    assert_eq!(
        raw(c.port, "POST", "/pool/leave", Some(&b), &[]).await.0,
        401
    );
    assert_eq!(
        raw(c.port, "POST", "/pool/leave", Some(&b), &bearer("wrong"))
            .await
            .0,
        401
    );
    assert!(c.db.member("a").is_some());
    assert_eq!(
        raw(c.port, "POST", "/pool/leave", Some(&b), &bearer(&tok))
            .await
            .0,
        200
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn request_quota_enforced() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.refresh().await;
    let k =
        c.db.create_key(
            "limited",
            barnraise::db::NewKey {
                daily_requests: 2,
                ..Default::default()
            },
        )
        .unwrap();
    let mut got = vec![];
    for _ in 0..3 {
        got.push(c.request(&chat(), Some(&k), &[]).await.0);
    }
    assert_eq!(got, [200, 200, 429]);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn token_quota_enforced() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.refresh().await;
    // each request spends 7 + 4 = 11
    let k =
        c.db.create_key(
            "small",
            barnraise::db::NewKey {
                daily_tokens: 15,
                ..Default::default()
            },
        )
        .unwrap();
    let mut got = vec![];
    for _ in 0..3 {
        got.push(c.request(&chat(), Some(&k), &[]).await.0);
    }
    assert_eq!(got, [200, 200, 429]);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn revoked_key_stops_working() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.refresh().await;
    let k = c.db.create_key("temp", Default::default()).unwrap();
    assert_eq!(c.request(&chat(), Some(&k), &[]).await.0, 200);
    c.db.revoke_key("temp");
    assert_eq!(c.request(&chat(), Some(&k), &[]).await.0, 401);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn per_key_concurrency_cap() {
    let mut c = Cluster::new().await;
    c.add_with(
        "a",
        AddOpts {
            max_concurrent: 4,
            backend: bo(|b| b.delay = 0.6),
            ..Default::default()
        },
    )
    .await;
    c.refresh().await;
    let k =
        c.db.create_key(
            "greedy",
            barnraise::db::NewKey {
                max_concurrent: 1,
                ..Default::default()
            },
        )
        .unwrap();
    let body = chat();
    let (a, b) = tokio::join!(
        c.request(&body, Some(&k), &[]),
        c.request(&body, Some(&k), &[])
    );
    let mut out = [a.0, b.0];
    out.sort();
    assert_eq!(out, [200, 429]);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn keys_are_stored_hashed() {
    let mut c = Cluster::new().await;
    let secret = c.db.create_key("secretive", Default::default()).unwrap();
    assert!(!contains(&db_bytes(c.dir.path()), secret.as_bytes()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&c.db.path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn keep_local_key_routes_only_to_own_machines() {
    let mut c = Cluster::new().await;
    c.add_with(
        "friend",
        AddOpts {
            backend: bo(|b| b.loaded = vec!["m1"]),
            ..Default::default()
        },
    )
    .await; // would win on ranking
    c.add_with(
        "mine",
        AddOpts {
            own: true,
            ..Default::default()
        },
    )
    .await;
    c.refresh().await;
    let k =
        c.db.create_key(
            "private",
            barnraise::db::NewKey {
                keep_local: true,
                ..Default::default()
            },
        )
        .unwrap();
    for _ in 0..4 {
        let (s, h, _) = c.request(&chat(), Some(&k), &[]).await;
        assert!(s == 200 && h["x-barnraise-member"] == "mine");
    }
    assert_eq!(c.members["friend"].backend.requests(), 0);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn keep_local_header_and_no_fallback() {
    let mut c = Cluster::new().await;
    c.add("friend").await;
    c.refresh().await;
    let (s, _, body) = c
        .request(&chat(), None, &[("X-Barnraise-Keep-Local", "1")])
        .await;
    assert!(s == 404 && contains(&body, b"your own machines"));
    assert_eq!(c.members["friend"].backend.requests(), 0);
    assert_eq!(c.chat().await.0, 200); // without the flag the friend serves it
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn keep_local_hides_other_members_models() {
    let mut c = Cluster::new().await;
    c.add_with(
        "friend",
        AddOpts {
            backend: bo(|b| b.has = vec!["fm"]),
            ..Default::default()
        },
    )
    .await;
    c.add_with(
        "mine",
        AddOpts {
            own: true,
            backend: bo(|b| b.has = vec!["mm"]),
            ..Default::default()
        },
    )
    .await;
    c.refresh().await;
    let (_, d) = c
        .get("/v1/models", &[("X-Barnraise-Keep-Local", "1")])
        .await;
    assert_eq!(d["data"].as_array().unwrap().len(), 1);
    assert_eq!(d["data"][0]["id"], "mm");
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_only_is_respected() {
    let mut c = Cluster::new().await;
    let idle = Arc::new(std::sync::Mutex::new(Some(10.0)));
    let m = c
        .add_with(
            "a",
            AddOpts {
                idle_only: 300,
                idle: idle.clone(),
                ..Default::default()
            },
        )
        .await;
    let (port, tok) = (m.port, m.token());
    c.refresh().await;
    assert_eq!(c.chat().await.0, 503); // owner is at the keyboard
    // the agent itself refuses, not just the pool
    let (s, data) = raw(
        port,
        "POST",
        "/v1/chat/completions",
        Some(&chat()),
        &bearer(&tok),
    )
    .await;
    assert!(s == 503 && contains(&data, b"owner is using"));
    assert_eq!(c.members["a"].backend.requests(), 0);
    *idle.lock().unwrap() = Some(900.0);
    c.refresh().await;
    assert_eq!(c.chat().await.0, 200);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_only_fails_closed_when_idle_unknown() {
    let mut c = Cluster::new().await;
    c.add_with(
        "a",
        AddOpts {
            idle_only: 300,
            idle: Arc::new(std::sync::Mutex::new(None)),
            ..Default::default()
        },
    )
    .await;
    c.refresh().await;
    assert_eq!(c.chat().await.0, 503);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn schedule_is_respected() {
    let at = |d, h, m| {
        NaiveDate::from_ymd_opt(2026, 1, d)
            .unwrap()
            .and_hms_opt(h, m, 0)
            .unwrap()
    };
    let mut c = Cluster::new().await;
    let clock = Arc::new(std::sync::Mutex::new(at(1, 14, 0)));
    c.add_with(
        "a",
        AddOpts {
            schedule: Some("22:00-07:00"),
            now: clock.clone(),
            ..Default::default()
        },
    )
    .await;
    c.refresh().await;
    assert_eq!(c.chat().await.0, 503);
    *clock.lock().unwrap() = at(1, 23, 30);
    c.refresh().await;
    assert_eq!(c.chat().await.0, 200);
    *clock.lock().unwrap() = at(2, 6, 59);
    c.refresh().await;
    assert_eq!(c.chat().await.0, 200);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_max_concurrent_enforced() {
    let mut c = Cluster::new().await;
    let m = c
        .add_with(
            "a",
            AddOpts {
                max_concurrent: 1,
                backend: bo(|b| b.delay = 0.8),
                ..Default::default()
            },
        )
        .await;
    let (port, tok) = (m.port, m.token());
    let body = chat();
    let one = || async {
        raw(
            port,
            "POST",
            "/v1/chat/completions",
            Some(&body),
            &bearer(&tok),
        )
        .await
        .0
    };
    let first = one();
    let second = async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        one().await
    };
    let (first, second) = tokio::join!(first, second);
    let mut out = [first, second];
    out.sort();
    assert_eq!(out, [200, 503]);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn busy_member_overflows_to_another() {
    let mut c = Cluster::new().await;
    for n in ["a", "b"] {
        c.add_with(
            n,
            AddOpts {
                max_concurrent: 1,
                backend: bo(|b| b.delay = 0.8),
                ..Default::default()
            },
        )
        .await;
    }
    c.refresh().await;
    let first = c.chat();
    let second = async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        c.chat().await
    };
    let (a, b) = tokio::join!(first, second);
    assert!(a.0 == 200 && b.0 == 200);
    let mut names = [
        a.1["x-barnraise-member"].clone(),
        b.1["x-barnraise-member"].clone(),
    ];
    names.sort();
    assert_eq!(names, ["a", "b"]);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_and_resume() {
    let mut c = Cluster::new().await;
    let m = c.add("a").await;
    let (port, ctl) = (m.port, m.control_token());
    c.refresh().await;
    raw(
        port,
        "POST",
        "/barnraise/control/pause",
        Some(&json!({})),
        &bearer(&ctl),
    )
    .await;
    c.refresh().await;
    assert_eq!(c.chat().await.0, 503);
    raw(
        port,
        "POST",
        "/barnraise/control/resume",
        Some(&json!({})),
        &bearer(&ctl),
    )
    .await;
    c.refresh().await;
    assert_eq!(c.chat().await.0, 200);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn leaving_removes_member_at_once() {
    let mut c = Cluster::new().await;
    c.add_with(
        "a",
        AddOpts {
            backend: bo(|b| b.loaded = vec!["m1"]),
            ..Default::default()
        },
    )
    .await;
    c.add("b").await;
    c.refresh().await;
    assert_eq!(c.chat().await.1["x-barnraise-member"], "a");
    let a = c.members["a"].agent.clone();
    a.leave().await; // no poll in between: removal must be immediate
    assert!(c.db.member("a").is_none());
    for _ in 0..3 {
        assert_eq!(c.chat().await.1["x-barnraise-member"], "b");
    }
    // and the agent refuses by itself even when called directly
    let (s, data) = raw(
        c.members["a"].port,
        "POST",
        "/v1/chat/completions",
        Some(&chat()),
        &bearer(&a.cfg().token),
    )
    .await;
    assert!(s == 503 && contains(&data, b"left the pool"));
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn leave_works_when_pool_is_unreachable() {
    let mut c = Cluster::new().await;
    let m = c.add("a").await;
    m.agent.cfg.lock().unwrap().pool_urls = vec!["http://127.0.0.1:9".into()];
    m.agent.leave().await;
    assert_eq!(m.agent.evaluate(), (false, "left the pool".to_string()));
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pool_side_removal_is_immediate() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.refresh().await;
    c.db.remove_member("a");
    assert_eq!(c.chat().await.0, 404);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn oversized_request_rejected() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    let h = [
        ("Authorization", format!("Bearer {}", c.key)),
        ("Content-Type", "application/json".into()),
        ("Content-Length", (50 * 1024 * 1024).to_string()),
    ];
    let (s, _, _) = tcp(c.port, "POST", "/v1/chat/completions", &h, b"").await;
    assert_eq!(s, 413);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn info_has_the_new_facts_and_one_switch_hides_only_its_own_fact() {
    let mut c = Cluster::new().await;
    let o = AddOpts {
        backend: BackendOpts {
            has: vec!["m1", "kl"],
            ..BackendOpts::default()
        },
        share: barnraise::agent::Share {
            chip: false,
            ..Default::default()
        },
        ..AddOpts::default()
    };
    let m = c.add_with("a", o).await;
    let info = m.agent.info().await;
    // old fields are still there
    assert_eq!(info["models"], json!(["m1", "kl"]));
    assert_eq!(info["backend"], "ollama");
    // the switched-off fact is gone, its neighbours stay
    assert!(info["profile"]["chip"].is_null(), "{info}");
    assert!(info["profile"]["cpu_cores"].as_u64().unwrap() >= 1);
    assert!(info["profile"].get("free_disk_gb").is_some(), "{info}");
    // shapes: embedding 4096 / 32 heads = 128; "kl" states key_length 64
    assert_eq!(
        info["model_shapes"],
        json!({"m1": {"layers": 32, "kv_heads": 8, "head_dim": 128},
               "kl": {"layers": 32, "kv_heads": 8, "head_dim": 64}})
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn model_shapes_are_read_from_the_backend_once_per_digest() {
    let mut c = Cluster::new().await;
    let m = c.add("a").await;
    m.agent.info().await;
    m.agent.info().await;
    assert_eq!(m.backend.shows(), 1);
    c.close().await;
}

/// Pull helper: one call to the agent's pull endpoint with its token.
async fn pull(m: &Member, method: &str, body: Option<Value>) -> (u16, Value) {
    let (st, bytes) = raw(
        m.port,
        method,
        "/barnraise/pull",
        body.as_ref(),
        &bearer(&m.token()),
    )
    .await;
    (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn slow_pull() -> BackendOpts {
    bo(|b| {
        b.pull_steps = 50;
        b.pull_step_ms = 40;
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn pull_is_refused_without_the_token_and_when_the_member_has_not_allowed_it() {
    let mut c = Cluster::new().await;
    let m = c
        .add_with(
            "off",
            AddOpts {
                allow_pull: false,
                ..AddOpts::default()
            },
        )
        .await;
    let body = json!({"model": "q:4b", "bytes": 1000});
    assert_eq!(
        raw(m.port, "POST", "/barnraise/pull", Some(&body), &[])
            .await
            .0,
        401
    );
    assert_eq!(
        raw(m.port, "GET", "/barnraise/pull", None, &[]).await.0,
        401
    );
    assert_eq!(
        raw(m.port, "DELETE", "/barnraise/pull", None, &[]).await.0,
        401
    );
    assert_eq!(pull(m, "POST", Some(body)).await.0, 403);
    assert_eq!(
        m.backend.pulls(),
        0,
        "a refused pull never reaches the backend"
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pull_refuses_bad_names_other_backends_busy_machines_and_full_disks() {
    let mut c = Cluster::new().await;
    let m = c
        .add_with(
            "a",
            AddOpts {
                backend: slow_pull(),
                ..AddOpts::default()
            },
        )
        .await;
    for bad in ["", "has space", "a;b", "../../x\u{0}", &"x".repeat(129)] {
        assert_eq!(
            pull(m, "POST", Some(json!({"model": bad, "bytes": 1})))
                .await
                .0,
            422,
            "{bad:?}"
        );
    }
    assert_eq!(
        pull(m, "POST", Some(json!({"bytes": 1}))).await.0,
        422,
        "no model"
    );
    // 1 PB cannot fit on any disk this test runs on
    assert_eq!(
        pull(
            m,
            "POST",
            Some(json!({"model": "q:4b", "bytes": 1_000_000_000_000_000u64}))
        )
        .await
        .0,
        507
    );
    assert_eq!(m.backend.pulls(), 0);
    // a second pull while one runs
    assert_eq!(
        pull(m, "POST", Some(json!({"model": "q:4b", "bytes": 10_000})))
            .await
            .0,
        202
    );
    assert_eq!(
        pull(m, "POST", Some(json!({"model": "other", "bytes": 10_000})))
            .await
            .0,
        409
    );
    assert_eq!(m.backend.pulls(), 1);
    pull(m, "DELETE", None).await;
    let n = c
        .add_with(
            "llama",
            AddOpts {
                backend: bo(|b| b.ollama = false),
                ..AddOpts::default()
            },
        )
        .await;
    assert_eq!(
        pull(n, "POST", Some(json!({"model": "q:4b", "bytes": 1})))
            .await
            .0,
        422
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_reports_rising_progress_ends_done_and_lists_the_model() {
    let mut c = Cluster::new().await;
    let m = c
        .add_with(
            "a",
            AddOpts {
                backend: bo(|b| {
                    b.pull_steps = 4;
                    b.pull_step_ms = 30;
                }),
                ..AddOpts::default()
            },
        )
        .await;
    assert_eq!(
        pull(m, "POST", Some(json!({"model": "q:4b", "bytes": 10_000})))
            .await
            .0,
        202
    );
    let mut seen = vec![];
    let end = loop {
        let (st, v) = pull(m, "GET", None).await;
        assert_eq!(st, 200);
        seen.push(v["completed"].as_u64().unwrap());
        if v["state"] != "pulling" {
            break v;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(
        (end["state"].as_str(), end["model"].as_str()),
        (Some("done"), Some("q:4b"))
    );
    assert_eq!(
        (end["completed"].as_u64(), end["total"].as_u64()),
        (Some(10_000), Some(10_000))
    );
    assert!(seen.windows(2).all(|w| w[0] <= w[1]), "{seen:?}");
    assert!(
        m.agent.info().await["models"]
            .as_array()
            .unwrap()
            .contains(&json!("q:4b"))
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backend_error_ends_the_pull_failed_with_its_message() {
    let mut c = Cluster::new().await;
    let m = c
        .add_with(
            "a",
            AddOpts {
                backend: bo(|b| b.pull_error = true),
                ..AddOpts::default()
            },
        )
        .await;
    assert_eq!(
        pull(m, "POST", Some(json!({"model": "q:4b", "bytes": 1})))
            .await
            .0,
        202
    );
    let end = loop {
        let (_, v) = pull(m, "GET", None).await;
        if v["state"] != "pulling" {
            break v;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(end["state"], "failed");
    assert!(end["error"].as_str().unwrap().contains("boom"), "{end}");
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_stops_a_pull_and_a_new_one_can_start() {
    let mut c = Cluster::new().await;
    let m = c
        .add_with(
            "a",
            AddOpts {
                backend: slow_pull(),
                ..AddOpts::default()
            },
        )
        .await;
    assert_eq!(
        pull(m, "POST", Some(json!({"model": "q:4b", "bytes": 10_000})))
            .await
            .0,
        202
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(pull(m, "DELETE", None).await.0, 204);
    assert_eq!(pull(m, "GET", None).await.1["state"], "idle");
    // the backend saw the connection close: the model never appears
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !m.agent.info().await["models"]
            .as_array()
            .unwrap()
            .contains(&json!("q:4b"))
    );
    assert_eq!(
        pull(m, "POST", Some(json!({"model": "q:4b", "bytes": 10_000})))
            .await
            .0,
        202
    );
    pull(m, "DELETE", None).await;
    c.close().await;
}

// ---- tuner-05: the effective parallel limit ---------------------------------------

mod tuner_limit {
    use super::*;
    use barnraise::tune::{GIB, MemFacts, Mode, Os, OwnerState};
    use barnraise::tuner::{Env, MemPs, Tuner};

    /// 16 GiB with this much free, ceiling `ceiling`.
    fn env(mode: Mode, free: u64, ceiling: usize) -> Env {
        Env {
            now: barnraise::util::now_ts(),
            mode,
            owner: OwnerState {
                paused: false,
                idle_blocked: false,
                off_schedule: false,
                models: vec!["*".into()],
                ceiling,
            },
            mem: MemFacts {
                total: Some(16 * GIB),
                free: Some(free),
                unified: true,
                discrete_gpu: false,
            },
            shapes: Default::default(),
            installed: vec![],
            hints: vec![],
            os: Os::Mac,
        }
    }

    async fn slow_agent(c: &mut Cluster, name: &str, mode: Mode) -> (u16, String) {
        let m = c
            .add_with(
                name,
                AddOpts {
                    max_concurrent: 3,
                    backend: bo(|b| b.delay = 0.8),
                    ..Default::default()
                },
            )
            .await;
        m.agent.update_cfg(|cfg| cfg.tuner_mode = mode);
        (m.port, m.token())
    }

    async fn two_at_once(port: u16, tok: &str) -> [u16; 2] {
        let body = chat();
        let one = || async {
            raw(
                port,
                "POST",
                "/v1/chat/completions",
                Some(&body),
                &bearer(tok),
            )
            .await
            .0
        };
        let first = one();
        let second = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            one().await
        };
        let (a, b) = tokio::join!(first, second);
        let mut out = [a, b];
        out.sort();
        out
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn limit_below_ceiling_busy() {
        let mut c = Cluster::new().await;
        let (port, tok) = slow_agent(&mut c, "a", Mode::Auto).await;
        // memory is short: the tuner drops the limit to 1 at once; the ceiling stays 3
        c.members["a"]
            .agent
            .tuner
            .tick(&env(Mode::Auto, GIB, 3))
            .await;
        assert_eq!(
            two_at_once(port, &tok).await,
            [200, 503],
            "limit 1 of ceiling 3"
        );
        assert_eq!(c.members["a"].agent.info().await["max_concurrent"], 3);
        assert_eq!(c.members["a"].agent.info().await["limit"], 1);
        c.close().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn suggest_and_off_run_at_the_ceiling() {
        for mode in [Mode::Suggest, Mode::Off] {
            let mut c = Cluster::new().await;
            let (port, tok) = slow_agent(&mut c, "a", mode).await;
            c.members["a"].agent.tuner.tick(&env(mode, GIB, 3)).await;
            assert_eq!(two_at_once(port, &tok).await, [200, 200], "{mode:?}");
            assert_eq!(c.members["a"].agent.info().await["limit"], 3, "{mode:?}");
            c.close().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pool_retries_when_the_agents_limit_is_lower_than_it_thinks() {
        let mut c = Cluster::new().await;
        let (pa, ta) = slow_agent(&mut c, "a", Mode::Auto).await;
        let _ = (pa, ta);
        slow_agent(&mut c, "b", Mode::Off).await;
        c.refresh().await; // the pool believes a runs 3 at once
        c.members["a"]
            .agent
            .tuner
            .tick(&env(Mode::Auto, GIB, 3))
            .await;
        let (x, y) = tokio::join!(c.chat(), async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            c.chat().await
        });
        assert_eq!(
            (x.0, y.0),
            (200, 200),
            "a 503 busy from the agent sends the request on"
        );
        c.close().await;
    }

    /// Fixed-seed walk over ceilings, memory and modes: the limit is never above the ceiling nor below 1.
    #[tokio::test]
    async fn limit_never_above_ceiling() {
        for seed in 1..=5u64 {
            let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let mut next = move |n: u64| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x % n
            };
            let t = Tuner::new(MemPs::default());
            let mut now = 1000.0;
            for _ in 0..300 {
                now += next(120) as f64;
                let ceiling = 1 + next(8) as usize;
                let mode = [Mode::Off, Mode::Suggest, Mode::Auto][next(3) as usize];
                let free = next(14 * GIB / (1 << 20)) * (1 << 20);
                if next(3) == 0 {
                    t.begin("m", now);
                    t.end("m", now + 1.0);
                }
                let mut e = env(mode, free, ceiling);
                e.now = now;
                t.tick(&e).await;
                let limit = t.limit(ceiling);
                assert!(
                    (1..=ceiling).contains(&limit),
                    "seed {seed}: limit {limit} ceiling {ceiling}"
                );
            }
        }
    }
}
