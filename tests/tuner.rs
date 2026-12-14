//! Machine tuner (spec 16). Integration tests use ports 8750-8759 and run one at a time.
#![allow(clippy::await_holding_lock)]
mod common;

use barnraise::backend::{Backend, LoadedModel};
use barnraise::util::http_client;
use common::*;
use serde_json::{Value, json};

fn backend(url: &str, kind: &str) -> Backend {
    Backend::new(url, kind, None, http_client(1.0, 3.0)).unwrap()
}

async fn fake_with_ps(ps: Option<Vec<Value>>, ollama: bool) -> FakeBackend {
    FakeBackend::new(
        "t",
        BackendOpts {
            ps,
            ollama,
            ..Default::default()
        },
    )
    .await
}

#[tokio::test]
async fn ps_detail_full() {
    let _s = serial();
    let mut fb = fake_with_ps(
        Some(vec![
            json!({"name": "m1", "size": 6_000_000_000u64, "size_vram": 4_000_000_000u64,
            "context_length": 4096, "expires_at": "2026-12-14T10:05:00Z"}),
        ]),
        true,
    )
    .await;
    let d = backend(&fb.url(), "ollama").loaded_detail().await;
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].name, "m1");
    assert_eq!((d[0].size, d[0].size_vram), (6_000_000_000, 4_000_000_000));
    assert!(d[0].spills());
    assert_eq!(d[0].context_length, Some(4096));
    assert_eq!(d[0].expires_at, Some(1_797_242_700.0));
    fb.close().await;
}

#[tokio::test]
async fn ps_detail_missing_fields() {
    let _s = serial();
    let mut fb = fake_with_ps(
        Some(vec![
            json!({"name": "old", "size": 10, "size_vram": 10}),
            json!({"name": "odd", "expires_at": "not a date"}),
            json!({"name": "never", "size": 10, "size_vram": 10, "expires_at": "2318-01-01T00:00:00Z"}),
        ]),
        true,
    )
    .await;
    let b = backend(&fb.url(), "ollama");
    let d = b.loaded_detail().await;
    assert_eq!(d.len(), 3);
    assert_eq!((d[0].context_length, d[0].expires_at), (None, None));
    assert!(!d[0].spills());
    assert_eq!((d[1].size, d[1].expires_at), (0, None));
    assert!(
        d[2].expires_at.unwrap() > 9_000_000_000.0,
        "far-future kept as is"
    );
    // loaded() keeps its signature and still lists names
    assert_eq!(b.loaded(&[]).await, ["old", "odd", "never"]);
    fb.close().await;
}

#[tokio::test]
async fn info_old_agent_parses() {
    let old = json!({"name": "a", "models": ["m1"], "loaded": ["m1"]});
    assert!(LoadedModel::from_info(&old).is_empty());
    let new = json!({"loaded_detail": [{"name": "m1", "size": 5, "size_vram": 5,
        "context_length": null, "expires_at": null}]});
    let l = LoadedModel::from_info(&new);
    assert_eq!((l[0].name.as_str(), l[0].size), ("m1", 5));
    // an unknown extra field from a newer agent does not break parsing
    let newer = json!({"loaded_detail": [{"name": "m1", "size": 5, "size_vram": 5, "future": 1}]});
    assert_eq!(LoadedModel::from_info(&newer).len(), 1);
}

#[tokio::test]
async fn llama_server_empty() {
    let _s = serial();
    let mut fb = fake_with_ps(None, false).await;
    assert!(
        backend(&fb.url(), "llamacpp")
            .loaded_detail()
            .await
            .is_empty()
    );
    fb.close().await;
}

#[tokio::test]
async fn info_carries_loaded_detail_when_not_off() {
    let mut c = Cluster::new().await;
    let m = c
        .add_with(
            "a",
            AddOpts {
                backend: BackendOpts {
                    ps: Some(vec![json!({"name": "m1", "size": 9, "size_vram": 9})]),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await;
    let info = m.agent.info().await;
    assert_eq!(info["loaded_detail"][0]["name"], "m1");
    c.close().await;
}
