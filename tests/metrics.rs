//! `GET /metrics`: authenticated Prometheus text, counters from the ledger, no secrets.
mod common;
use common::*;
use serde_json::json;

async fn scrape(c: &Cluster, token: Option<&str>) -> (u16, String) {
    let h = token.map(auth).unwrap_or_default();
    let (s, b) = raw(c.port, "GET", "/metrics", None, &h).await;
    (s, String::from_utf8_lossy(&b).to_string())
}

/// Every line is a comment or `name{labels} value` with a numeric value.
fn assert_exposition(text: &str) {
    assert!(text.ends_with('\n'));
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            assert!(
                line.is_empty() || line.starts_with("# HELP ") || line.starts_with("# TYPE "),
                "{line}"
            );
            continue;
        }
        let (series, value) = line
            .rsplit_once(' ')
            .unwrap_or_else(|| panic!("no value: {line}"));
        assert!(value.parse::<f64>().is_ok(), "bad value in {line}");
        let name_end = series.find('{').unwrap_or(series.len());
        let name = &series[..name_end];
        assert!(
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
                && !name.chars().next().unwrap().is_ascii_digit(),
            "bad name: {line}"
        );
        if name_end < series.len() {
            assert!(series.ends_with('}'), "unclosed labels: {line}");
            let inner = &series[name_end + 1..series.len() - 1];
            for kv in inner.split("\",") {
                let (k, v) = kv
                    .split_once("=\"")
                    .unwrap_or_else(|| panic!("bad label in {line}"));
                assert!(
                    k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                    "{line}"
                );
                assert!(!v.contains('\n'));
            }
        }
    }
}

fn metric(text: &str, series: &str) -> f64 {
    text.lines()
        .find_map(|l| l.strip_prefix(series).and_then(|r| r.strip_prefix(' ')))
        .unwrap_or_else(|| panic!("missing {series}"))
        .parse()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn metrics_need_a_token_and_a_key_is_not_one() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    *c.pool.admin_token.lock().unwrap() = "bra_admin_test".into();
    *c.pool.metrics_token.lock().unwrap() = "bra_metrics_test".into();
    assert_eq!(scrape(&c, None).await.0, 401);
    assert_eq!(scrape(&c, Some("nope")).await.0, 401);
    let key = c.key.clone();
    assert_eq!(
        scrape(&c, Some(&key)).await.0,
        401,
        "an API key cannot read metrics"
    );
    assert_eq!(scrape(&c, Some("bra_admin_test")).await.0, 200);
    let (s, t) = scrape(&c, Some("bra_metrics_test")).await;
    assert_eq!(s, 200);
    assert_exposition(&t);
    // the read-only token cannot be used as a key for chat
    let (s, _, _) = c.request(&chat(), Some("bra_metrics_test"), &[]).await;
    assert_eq!(s, 401);
    // no token configured: nothing matches, not even an empty bearer
    *c.pool.admin_token.lock().unwrap() = String::new();
    *c.pool.metrics_token.lock().unwrap() = String::new();
    assert_eq!(scrape(&c, Some("")).await.0, 401);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn counters_move_and_nothing_private_leaks() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.refresh().await;
    *c.pool.metrics_token.lock().unwrap() = "bra_metrics_test".into();
    let t0 = scrape(&c, Some("bra_metrics_test")).await.1;
    assert_exposition(&t0);
    assert_eq!(
        metric(&t0, "barnraise_member_requests_total{member=\"a\"}"),
        0.0
    );
    assert_eq!(metric(&t0, "barnraise_member_up{member=\"a\"}"), 1.0);

    let body = json!({"model": "m1", "messages": [{"role": "user", "content": "purple-elephant-secret-prompt"}]});
    for _ in 0..3 {
        assert_eq!(c.request(&body, None, &[]).await.0, 200);
    }
    let t = scrape(&c, Some("bra_metrics_test")).await.1;
    assert_exposition(&t);
    assert_eq!(
        metric(&t, "barnraise_member_requests_total{member=\"a\"}"),
        3.0
    );
    assert!(
        metric(
            &t,
            "barnraise_member_tokens_total{member=\"a\",direction=\"in\"}"
        ) > 0.0
    );
    assert!(
        metric(
            &t,
            "barnraise_member_tokens_total{member=\"a\",direction=\"out\"}"
        ) > 0.0
    );
    assert_eq!(
        metric(&t, "barnraise_key_requests_total{key=\"tester\"}"),
        3.0
    );
    assert_eq!(
        metric(
            &t,
            "barnraise_member_request_duration_seconds_count{member=\"a\"}"
        ),
        3.0
    );
    assert_eq!(
        metric(
            &t,
            "barnraise_member_request_duration_seconds_bucket{member=\"a\",le=\"+Inf\"}"
        ),
        3.0
    );
    assert!(metric(&t, "barnraise_member_last_seen_seconds{member=\"a\"}") >= 0.0);
    assert_eq!(metric(&t, "barnraise_queue_depth"), 0.0);

    assert!(
        !t.contains("purple-elephant"),
        "prompt text must never appear"
    );
    assert!(!t.contains(&c.key), "key secrets must never appear");
    assert!(
        !t.contains("127.0.0.1") && !t.contains("localhost"),
        "no addresses in labels"
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_member_shows_errors() {
    let mut c = Cluster::new().await;
    c.add_with("flaky", {
        let mut o = AddOpts::default();
        o.backend.mode = "500";
        o
    })
    .await;
    c.refresh().await;
    *c.pool.metrics_token.lock().unwrap() = "bra_metrics_test".into();
    let _ = c.chat().await;
    let t = scrape(&c, Some("bra_metrics_test")).await.1;
    assert_exposition(&t);
    assert!(metric(&t, "barnraise_member_errors_total{member=\"flaky\"}") >= 1.0);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pod_suggestions_are_counted_once_per_shown_loaded_and_hidden() {
    use barnraise::pod::{Wait, WaitKind};
    let mut c = Cluster::new().await;
    c.add("a").await;
    for name in ["b", "c"] {
        let o = AddOpts {
            backend: BackendOpts {
                has: vec!["other"],
                ..BackendOpts::default()
            },
            ..AddOpts::default()
        };
        c.add_with(name, o).await;
    }
    *c.pool.metrics_token.lock().unwrap() = "bra_metrics_test".into();
    c.refresh().await;
    let slow = || Wait {
        model: "m1".into(),
        waited_s: 30.0,
        at: barnraise::util::now_ts(),
        kind: WaitKind::Queued,
    };
    c.pool.pod().record_wait(slow());
    let first = c.pool.pod_view().suggestions;
    assert_eq!(first.len(), 1, "{first:?}");
    c.pool.pod_load(&first[0].id).await.unwrap();
    // b is downloading; the demand still stands, so the next machine is suggested
    c.refresh().await;
    let second = c.pool.pod_view().suggestions;
    assert_eq!(second.len(), 1, "{second:?}");
    assert_ne!(second[0].machine, first[0].machine);
    c.pool.pod_hide(&second[0].id).unwrap();
    let t = scrape(&c, Some("bra_metrics_test")).await.1;
    assert_exposition(&t);
    let n = |o: &str| {
        metric(
            &t,
            &format!("barnraise_pod_suggestions_total{{outcome=\"{o}\"}}"),
        )
    };
    assert_eq!((n("shown"), n("loaded"), n("hidden")), (2.0, 1.0, 1.0));
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_member_overview_has_the_pod_card_but_no_suggestion_and_shows_none() {
    use barnraise::pod::{Wait, WaitKind};
    let mut c = Cluster::new().await;
    c.add("a").await;
    let o = AddOpts {
        backend: BackendOpts {
            has: vec!["other"],
            ..BackendOpts::default()
        },
        ..AddOpts::default()
    };
    c.add_with("b", o).await;
    c.refresh().await;
    c.pool.set_address("https://pool.example:8740");
    c.pool.pod().record_wait(Wait {
        model: "m1".into(),
        waited_s: 30.0,
        at: barnraise::util::now_ts(),
        kind: WaitKind::Queued,
    });
    let pod = c.pool.overview_for("a")["pod"].clone();
    assert_eq!(pod["address"], "https://pool.example:8740");
    assert_eq!(pod["machines"], 2, "{pod}");
    assert!(pod.get("suggestions").is_none(), "{pod}");
    assert_eq!(
        c.pool.pod().counts().0,
        0,
        "a member's view shows nothing to the owner"
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn points_counters_say_what_was_earned_and_why_not() {
    let (mut c, k) = Cluster::with_points().await;
    let token = "bra_metrics_test";
    *c.pool.metrics_token.lock().unwrap() = token.into();
    assert_eq!(c.ask("m1", &k.guest).await, 200); // ann earns
    assert_eq!(c.ask("m1", &k.ann).await, 200); // self served
    assert_eq!(c.ask("m3", &k.guest).await, 200); // the owner's machine
    let (s, text) = scrape(&c, Some(token)).await;
    assert_eq!(s, 200);
    assert_exposition(&text);
    assert!(metric(&text, "barnraise_points_earned_total") >= 1.0);
    assert_eq!(
        metric(
            &text,
            "barnraise_points_skipped_total{reason=\"self_served\"}"
        ),
        1.0
    );
    assert_eq!(
        metric(
            &text,
            "barnraise_points_skipped_total{reason=\"owner_machine\"}"
        ),
        1.0
    );
    assert_eq!(
        metric(
            &text,
            "barnraise_points_skipped_total{reason=\"cap_reached\"}"
        ),
        0.0
    );
    assert_eq!(metric(&text, "barnraise_points_store_errors_total"), 0.0);
    assert!(text.contains("# TYPE barnraise_points_earned_total counter"));
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_key_keeps_its_counters() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    let token = "bra_metrics_test";
    *c.pool.metrics_token.lock().unwrap() = token.into();
    let gone =
        c.db.create_key("gone", barnraise::db::NewKey::default())
            .unwrap();
    c.refresh().await;
    assert_eq!(c.request(&chat(), Some(&gone), &[]).await.0, 200);
    assert!(c.db.revoke_key("gone"));
    let (_, text) = scrape(&c, Some(token)).await;
    assert_eq!(
        metric(&text, "barnraise_key_requests_total{key=\"gone\"}"),
        1.0,
        "a counter must not vanish when its key is revoked"
    );
    c.close().await;
}

// ---- tuner-10 --------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn gauge_removed_on_leave() {
    use_ports(8750);
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.add("b").await;
    c.refresh().await;
    c.members["a"]
        .agent
        .tuner_hide("limit:2", barnraise::util::now_ts());
    c.refresh().await;
    *c.pool.metrics_token.lock().unwrap() = "bra_metrics_test".into();
    let t = scrape(&c, Some("bra_metrics_test")).await.1;
    assert_exposition(&t);
    for m in ["a", "b"] {
        assert_eq!(
            metric(&t, &format!("barnraise_tuner_limit{{member=\"{m}\"}}")),
            2.0,
            "{t}"
        );
        assert_eq!(
            metric(&t, &format!("barnraise_tuner_tight{{member=\"{m}\"}}")),
            0.0
        );
    }
    assert_eq!(
        metric(
            &t,
            "barnraise_tuner_advice_total{kind=\"limit\",outcome=\"hidden\"}"
        ),
        1.0,
        "{t}"
    );
    assert!(!t.contains("m1"), "no model name in tuner labels");
    c.pool.db.remove_member("b");
    let t = scrape(&c, Some("bra_metrics_test")).await.1;
    assert!(!t.contains("barnraise_tuner_limit{member=\"b\"}"), "{t}");
    assert!(t.contains("barnraise_tuner_limit{member=\"a\"}"));
    c.close().await;
}
