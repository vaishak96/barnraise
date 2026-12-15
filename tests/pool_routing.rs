//! Routing, failover, streaming, ledger (port of the Python tests/test_pool.py).
mod common;
use common::*;
use serde_json::{Value, json};

fn who(h: &std::collections::HashMap<String, String>) -> &str {
    &h["x-barnraise-member"]
}

fn opts() -> AddOpts {
    AddOpts::default()
}

fn with_backend(f: impl FnOnce(&mut BackendOpts)) -> AddOpts {
    let mut o = opts();
    f(&mut o.backend);
    o
}

fn text(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn routes_to_member_that_has_the_model() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.add_with("b", with_backend(|b| b.has = vec!["m2"])).await;
    c.refresh().await;
    let (s, h, body) = c.chat().await;
    assert!(s == 200 && who(&h) == "a");
    assert!(
        text(&body)["choices"][0]["message"]["content"]
            .as_str()
            .unwrap()
            .starts_with("a says")
    );
    let mut m2 = chat();
    m2["model"] = json!("m2");
    let (s, h, _) = c.request(&m2, None, &[]).await;
    assert!(s == 200 && who(&h) == "b");
    let mut nope = chat();
    nope["model"] = json!("nope");
    let (s, _, body) = c.request(&nope, None, &[]).await;
    assert!(s == 404 && contains(&body, b"no member shares model"));
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn member_missing_model_is_skipped() {
    let mut c = Cluster::new().await;
    c.add("has").await;
    c.add_with("lacks", with_backend(|b| b.has = vec!["other"]))
        .await;
    c.refresh().await;
    for _ in 0..4 {
        assert_eq!(who(&c.chat().await.1), "has");
    }
    assert_eq!(c.members["lacks"].backend.requests(), 0);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn equal_members_share_load() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.add("b").await;
    c.refresh().await;
    let mut seen = vec![];
    for i in 0..6 {
        // different conversations: the same one would stick to one member
        let body = json!({"model": "m1", "messages": [{"role": "user", "content": format!("question {i}")}]});
        seen.push(who(&c.request(&body, None, &[]).await.1).to_string());
    }
    let na = seen.iter().filter(|s| *s == "a").count();
    let nb = seen.iter().filter(|s| *s == "b").count();
    assert!(na > 0 && nb > 0 && na.abs_diff(nb) <= 1, "{seen:?}");
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn prefers_member_with_model_already_loaded() {
    let mut c = Cluster::new().await;
    c.add("cold").await;
    c.add_with("warm", with_backend(|b| b.loaded = vec!["m1"]))
        .await;
    c.refresh().await;
    for _ in 0..3 {
        assert_eq!(who(&c.chat().await.1), "warm");
    }
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn prefers_less_busy_member() {
    let mut c = Cluster::new().await;
    c.add_with("slow", with_backend(|b| b.delay = 1.0)).await;
    c.add("fast").await;
    c.refresh().await;
    c.pool.set_in_flight("slow", 1); // one request already running on slow
    for _ in 0..2 {
        assert_eq!(who(&c.chat().await.1), "fast");
    }
    assert_eq!(c.members["slow"].backend.requests(), 0);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failover_when_member_dies_after_registering() {
    let mut c = Cluster::new().await;
    c.add_with("victim", with_backend(|b| b.loaded = vec!["m1"]))
        .await; // ranks first
    c.add("survivor").await;
    c.refresh().await;
    assert_eq!(who(&c.chat().await.1), "victim");
    c.members.get_mut("victim").unwrap().kill().await; // pool still thinks it is healthy: no poll yet
    let (s, h, _) = c.chat().await;
    assert!(
        s == 200 && who(&h) == "survivor" && h["x-barnraise-attempts"] == "2",
        "{s} {h:?}"
    );
    c.refresh().await; // the next poll marks it down; it is not tried again
    assert_eq!(c.chat().await.1["x-barnraise-attempts"], "1");
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failover_on_member_500() {
    let mut c = Cluster::new().await;
    c.add_with(
        "bad",
        with_backend(|b| (b.loaded, b.mode) = (vec!["m1"], "500")),
    )
    .await;
    c.add("good").await;
    c.refresh().await;
    let (s, h, _) = c.chat().await;
    assert!(s == 200 && who(&h) == "good");
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn all_members_dead_gives_503() {
    let mut c = Cluster::new().await;
    c.add("only").await.kill().await;
    assert_eq!(c.chat().await.0, 503);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn non_streaming_response_is_member_output() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.refresh().await;
    let (s, _, body) = c.chat().await;
    assert!(s == 200 && text(&body)["usage"]["completion_tokens"] == 4);
    c.close().await;
}

async fn sse(
    c: &Cluster,
    extra: Value,
) -> (
    u16,
    std::collections::HashMap<String, String>,
    Vec<u8>,
    Vec<String>,
) {
    let mut body = chat();
    body["stream"] = json!(true);
    if let Some(o) = extra.as_object() {
        o.iter().for_each(|(k, v)| body[k] = v.clone());
    }
    let (s, h, raw) = c.request(&body, None, &[]).await;
    let events = String::from_utf8_lossy(&raw)
        .lines()
        .filter_map(|l| l.strip_prefix("data: ").map(String::from))
        .collect();
    (s, h, raw, events)
}

#[tokio::test(flavor = "multi_thread")]
async fn streaming_passthrough_intact() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.refresh().await;
    let (s, h, raw, events) = sse(&c, json!({})).await;
    assert!(s == 200 && h["content-type"].starts_with("text/event-stream"));
    assert_eq!(events.last().unwrap(), "[DONE]");
    let text: String = events[..events.len() - 1]
        .iter()
        .map(|e| {
            text(e.as_bytes())["choices"][0]["delta"]["content"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(text, "a says hello world ");
    assert!(
        !contains(&raw, b"\"usage\""),
        "the usage chunk we asked for is hidden unless the client wanted it"
    );
    assert!(raw.ends_with(b"data: [DONE]\n\n"));
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn streaming_usage_chunk_kept_when_client_asks() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.refresh().await;
    let (_, _, raw, events) = sse(&c, json!({"stream_options": {"include_usage": true}})).await;
    assert!(contains(&raw, b"\"usage\"") && events.last().unwrap() == "[DONE]");
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stream_tokens_land_in_ledger() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.refresh().await;
    sse(&c, json!({})).await;
    // the ledger row is written just after the last byte reaches the client
    for _ in 0..100 {
        if c.db.keys_with_usage()[0].requests_today == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let row = &c.db.keys_with_usage()[0];
    assert!(
        row.tokens_today == 7 + 4 && row.requests_today == 1,
        "{row:?}"
    );
    assert_eq!(c.db.served_by_member()["a"].requests, 1);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stream_fails_over_before_first_byte() {
    let mut c = Cluster::new().await;
    c.add_with(
        "bad",
        with_backend(|b| (b.loaded, b.mode) = (vec!["m1"], "500")),
    )
    .await;
    c.add("good").await;
    c.refresh().await;
    let (s, h, _, events) = sse(&c, json!({})).await;
    assert!(s == 200 && who(&h) == "good" && events.last().unwrap() == "[DONE]");
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn member_dying_mid_stream_is_reported_not_hidden() {
    let mut c = Cluster::new().await;
    c.add_with("flaky", with_backend(|b| b.mode = "die_mid_stream"))
        .await;
    c.refresh().await;
    let (s, _, _, events) = sse(&c, json!({})).await;
    assert!(
        s == 200 && !events.contains(&"[DONE]".to_string()),
        "{events:?}"
    );
    assert_eq!(
        text(events.last().unwrap().as_bytes())["error"]["type"],
        "member_failed"
    );
    assert!(c.pool.quarantine_until("flaky") > 0.0);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn models_endpoint_is_union_of_members() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.add_with("b", with_backend(|b| b.has = vec!["m2"])).await;
    c.refresh().await;
    let (s, d) = c.get("/v1/models", &[]).await;
    let mut ids: Vec<&str> = d["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    ids.sort();
    assert!(s == 200 && ids == ["m1", "m2"]);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn llamacpp_style_backend_is_detected() {
    let mut c = Cluster::new().await;
    c.add_with(
        "lc",
        with_backend(|b| (b.ollama, b.has) = (false, vec!["gguf-model"])),
    )
    .await;
    c.refresh().await;
    let (_, d) = c.get("/v1/models", &[]).await;
    assert_eq!(d["data"][0]["id"], "gguf-model");
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn model_allowlist_limits_what_is_shared() {
    let mut c = Cluster::new().await;
    let m = c
        .add_with(
            "a",
            AddOpts {
                models: vec!["m1"],
                ..opts()
            },
        )
        .await;
    m.backend
        .fb
        .models
        .lock()
        .unwrap()
        .push("secret-model".into());
    c.refresh().await;
    let (_, d) = c.get("/v1/models", &[]).await;
    assert_eq!(d["data"].as_array().unwrap().len(), 1);
    assert_eq!(d["data"][0]["id"], "m1");
    let mut b = chat();
    b["model"] = json!("secret-model");
    assert_eq!(c.request(&b, None, &[]).await.0, 404);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stream_can_be_read_incrementally() {
    use futures_util::StreamExt;
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.refresh().await;
    let mut body = chat();
    body["stream"] = json!(true);
    let r = c
        .http
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", c.port))
        .bearer_auth(&c.key)
        .json(&body)
        .send()
        .await
        .unwrap();
    let mut s = r.bytes_stream();
    let first = s.next().await.unwrap().unwrap();
    assert!(first.starts_with(b"data: "));
    while s.next().await.is_some() {}
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_member_earns_points_when_their_machine_answers_a_guest_key_or_the_owner() {
    let (mut c, k) = Cluster::with_points().await;
    assert_eq!(c.ask("m1", &k.guest).await, 200); // ann's machine, a guest key
    assert!(c.points_of(&k.ann) > 0, "ann earned from a guest key");
    assert_eq!(c.points_of(&k.bob), 0);
    assert_eq!(c.ask("m2", &k.owner).await, 200); // bob's machine, the owner's key
    assert!(
        c.points_of(&k.bob) > 0,
        "members earn from the owner's requests (Q29)"
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_earned_serving_yourself_or_on_the_owners_machine() {
    let (mut c, k) = Cluster::with_points().await;
    assert_eq!(c.ask("m1", &k.ann).await, 200, "ann asks ann's own machine");
    assert_eq!(
        c.ask("m3", &k.owner).await,
        200,
        "the owner asks the owner's machine"
    );
    assert_eq!(
        c.ask("m3", &k.guest).await,
        200,
        "a guest asks the owner's machine"
    );
    for key in [&k.ann, &k.bob, &k.guest, &k.owner] {
        assert_eq!(c.points_of(key), 0);
    }
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_answer_earns_nothing() {
    let mut c = Cluster::new().await;
    barnraise::points::PointsStore::set_enabled(&*c.db, true).unwrap();
    c.add_with(
        "ann",
        with_backend(|b| {
            b.mode = "500";
            b.has = vec!["m1"];
        }),
    )
    .await;
    c.refresh().await;
    let key = c.key.clone();
    let ann =
        c.db.create_key("ann-key", barnraise::db::NewKey::default())
            .unwrap();
    let person =
        c.db.people()
            .into_iter()
            .find(|p| p.name == "ann")
            .unwrap()
            .id;
    c.db.link_key(c.db.key_by_secret(&ann).unwrap().id, person)
        .unwrap();
    assert_ne!(c.ask("m1", &key).await, 200);
    assert_eq!(c.points_of(&ann), 0);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn with_points_off_nothing_is_credited() {
    let (mut c, k) = Cluster::with_points().await;
    barnraise::points::PointsStore::set_enabled(&*c.db, false).unwrap();
    assert_eq!(c.ask("m1", &k.guest).await, 200);
    assert_eq!(c.points_of(&k.ann), 0);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_placed_at_once_never_burns_points() {
    let (mut c, k) = Cluster::with_points().await;
    use barnraise::points::Cmd;
    let id = c.db.key_by_secret(&k.ann).unwrap().id;
    c.pool
        .points()
        .apply(
            Cmd::Grant {
                key: id,
                points: 10,
                note: "t".into(),
            },
            barnraise::util::now_ts(),
        )
        .unwrap();
    // Spec 15 as built: asked for priority but placed at once answers "unused"; not asked, no header.
    for (headers, answer) in [
        (&[][..], None),
        (&[("x-barnraise-priority", "1")][..], Some("unused")),
    ] {
        let mut body = chat();
        body["model"] = json!("m2"); // bob's machine, free
        let (s, h, _) = c.request(&body, Some(&k.ann), headers).await;
        assert_eq!(s, 200);
        let got = h.get("x-barnraise-priority").map(String::as_str);
        assert_eq!(got, answer, "{h:?}");
        assert_eq!(c.points_of(&k.ann), 10);
    }
    c.close().await;
}

/// Just after a restart the machines have not reconnected: say "try again", not "nobody has it".
#[tokio::test(flavor = "multi_thread")]
async fn a_pool_that_just_started_asks_for_a_retry_while_machines_reconnect() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.refresh().await;
    c.pool.with_state("a", |s| s.healthy = false); // known to the pool, not connected yet
    let (s, h, body) = c.chat().await;
    assert_eq!(s, 503, "{}", String::from_utf8_lossy(&body));
    assert_eq!(h.get("retry-after").map(String::as_str), Some("5"));
    assert!(contains(&body, b"reconnect"));
    // after the window the real answer comes back
    c.pool.set_reconnect_window(0.0);
    let (s, _, body) = c.chat().await;
    assert!(s == 404 && contains(&body, b"no member shares model"));
    // a machine that is healthy does not trigger it
    c.pool.set_reconnect_window(30.0);
    c.pool.with_state("a", |s| s.healthy = true);
    let mut nope = chat();
    nope["model"] = json!("nope");
    assert_eq!(c.request(&nope, None, &[]).await.0, 404);
    c.close().await;
}
