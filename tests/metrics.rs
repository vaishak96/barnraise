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
