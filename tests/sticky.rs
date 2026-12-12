//! Conversation-aware routing: the same conversation goes back to the same member.
#![allow(dead_code, clippy::await_holding_lock)]

mod common;

use common::*;
use serde_json::{Value, json};
use std::time::Duration;

fn convo(user: &str, extra_turns: usize) -> Value {
    let mut msgs = vec![
        json!({"role": "system", "content": "be brief"}),
        json!({"role": "user", "content": user}),
    ];
    for i in 0..extra_turns {
        msgs.push(json!({"role": "assistant", "content": format!("answer {i}")}));
        msgs.push(json!({"role": "user", "content": format!("follow-up {i}")}));
    }
    json!({"model": "m1", "messages": msgs})
}

async fn member_of(c: &Cluster, body: &Value, session: Option<&str>) -> String {
    let h: Vec<(&str, &str)> = session
        .map(|s| ("x-barnraise-session", s))
        .into_iter()
        .collect();
    let (s, h, _) = c.request(body, None, &h).await;
    assert_eq!(s, 200);
    h["x-barnraise-member"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_keeps_going_to_the_same_member() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.add("b").await;
    c.refresh().await;
    let first = member_of(&c, &convo("tell me about owls", 0), None).await;
    for turns in 1..6 {
        assert_eq!(
            member_of(&c, &convo("tell me about owls", turns), None).await,
            first,
            "turn {turns} left the member that has the cache"
        );
    }
    // a different conversation is not pinned to it: the plain rule sends it to the other member
    let other = member_of(&c, &convo("something else entirely", 0), None).await;
    assert_ne!(other, first);
    assert_eq!(
        member_of(&c, &convo("tell me about owls", 6), None).await,
        first
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_session_header_overrides_the_content() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.add("b").await;
    c.refresh().await;
    let first = member_of(&c, &convo("one", 0), Some("sess-1")).await;
    // different text, same session: same member (the plain rule would alternate)
    assert_eq!(member_of(&c, &convo("two", 0), Some("sess-1")).await, first);
    assert_eq!(
        member_of(&c, &convo("three", 0), Some("sess-1")).await,
        first
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_overloaded_sticky_member_is_left_for_another() {
    let mut c = Cluster::new().await;
    let slow = AddOpts {
        max_concurrent: 2,
        backend: BackendOpts {
            delay: 0.8,
            ..Default::default()
        },
        ..Default::default()
    };
    c.add_with("a", slow).await;
    let slow = AddOpts {
        max_concurrent: 2,
        backend: BackendOpts {
            delay: 0.8,
            ..Default::default()
        },
        ..Default::default()
    };
    c.add_with("b", slow).await;
    c.refresh().await;
    let body = convo("hello", 0);
    let p = member_of(&c, &body, Some("s")).await;
    let (port, key) = (c.port, c.key.clone());
    let http = c.http.clone();
    let b2 = body.clone();
    // a second turn is running on the sticky member: it is at half its capacity
    let running = tokio::spawn(async move {
        let r = http
            .post(format!("http://127.0.0.1:{port}/v1/chat/completions"))
            .bearer_auth(key)
            .header("x-barnraise-session", "s")
            .json(&b2)
            .send()
            .await
            .unwrap();
        r.headers()["x-barnraise-member"]
            .to_str()
            .unwrap()
            .to_string()
    });
    tokio::time::sleep(Duration::from_millis(250)).await;
    let third = member_of(&c, &body, Some("s")).await;
    assert_ne!(
        third, p,
        "the sticky member was busy, so the next turn must go elsewhere"
    );
    assert_eq!(
        running.await.unwrap(),
        p,
        "the running turn stayed on the sticky member"
    );
    // the conversation now lives on the new member
    assert_eq!(member_of(&c, &body, Some("s")).await, third);
    c.close().await;
}
