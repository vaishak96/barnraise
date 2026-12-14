//! Machine tuner (spec 16). Integration tests use ports 8750-8759 and run one at a time.
#![allow(clippy::await_holding_lock)]
mod common;

use barnraise::backend::{Backend, LoadedModel};
use barnraise::tune::{GIB, MemFacts, Mode, Os, OwnerState};
use barnraise::tuner::{ActionKind, Env, MemPs, PsCall, Tuner};
use barnraise::util::{http_client, now_ts};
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

#[tokio::test(flavor = "multi_thread")]
async fn info_omits_loaded_detail_in_off() {
    let mut c = auto_cluster(Mode::Off).await;
    let info = c.members["a"].agent.info().await;
    assert_eq!(info["loaded"], json!(["m1"]), "names still shown");
    assert_eq!(info["loaded_detail"], json!([]));
    c.members["a"]
        .agent
        .update_cfg(|cfg| cfg.tuner_mode = Mode::Suggest);
    assert_eq!(
        c.members["a"].agent.info().await["loaded_detail"][0]["name"],
        "m1"
    );
    c.close().await;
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

// ---- tuner-04: the shell ---------------------------------------------------------

/// 16 GiB unified Mac with this much free.
fn env(now: f64, mode: Mode, free: u64) -> Env {
    Env {
        now,
        mode,
        owner: OwnerState {
            paused: false,
            idle_blocked: false,
            off_schedule: false,
            models: vec!["*".into()],
            ceiling: 4,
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

fn resident(name: &str) -> LoadedModel {
    LoadedModel {
        name: name.into(),
        size: 4 * GIB,
        size_vram: 4 * GIB,
        context_length: Some(4096),
        expires_at: None,
    }
}

/// A tuner whose machine has served `a` then `b` once, long ago, with both still loaded.
fn tuner_with_two_idle(ps: MemPs) -> Tuner<MemPs> {
    let t = Tuner::new(ps);
    for (m, at) in [("a", 10.0), ("b", 20.0)] {
        t.begin(m, at);
        t.end(m, at + 1.0);
    }
    t
}

const TIGHT: u64 = GIB; // far under the reserve of 2.4 GiB

#[tokio::test]
async fn tick_unloads_one() {
    let ps = MemPs::with_loaded(vec![resident("a"), resident("b")]);
    let t = tuner_with_two_idle(ps);
    t.tick(&env(100.0, Mode::Auto, TIGHT)).await;
    assert_eq!(
        t.ps().calls(),
        vec![PsCall::Unload("a".into())],
        "the least recently used, one only"
    );
    let unloads: Vec<_> = t
        .log()
        .into_iter()
        .filter(|a| a.kind == ActionKind::Unload)
        .collect();
    assert_eq!(unloads.len(), 1, "{:?}", t.log());
    let why = &unloads[0].text;
    assert!(
        why.contains("Unloaded a") && why.contains("memory was short"),
        "{why}"
    );
    t.tick(&env(105.0, Mode::Auto, TIGHT)).await;
    assert_eq!(t.ps().calls().len(), 1, "30 s to let memory recover");
    t.tick(&env(131.0, Mode::Auto, TIGHT)).await;
    assert_eq!(
        t.ps().calls(),
        vec![PsCall::Unload("a".into()), PsCall::Unload("b".into())]
    );
}

#[tokio::test]
async fn suggest_sends_nothing() {
    for mode in [Mode::Suggest, Mode::Off] {
        let t = tuner_with_two_idle(MemPs::with_loaded(vec![resident("a"), resident("b")]));
        t.tick(&env(100.0, mode, TIGHT)).await;
        assert!(
            t.ps().calls().is_empty(),
            "{mode:?} must not touch the backend"
        );
        assert!(t.log().is_empty(), "{:?}", t.log());
        let advice = t.plan().advise;
        if mode == Mode::Suggest {
            assert!(advice.iter().any(|a| a.id == "unload:a"), "{advice:?}");
        } else {
            assert!(advice.is_empty());
        }
    }
}

#[tokio::test]
async fn ps_error_no_action() {
    let t = tuner_with_two_idle(MemPs::with_loaded(vec![resident("a"), resident("b")]));
    t.ps().fail(true);
    t.tick(&env(100.0, Mode::Auto, TIGHT)).await;
    assert!(t.ps().calls().is_empty());
    assert!(
        t.log().iter().any(|a| a.text.contains("does nothing")),
        "{:?}",
        t.log()
    );
    // paused owner: no action either
    t.ps().fail(false);
    let mut e = env(200.0, Mode::Auto, TIGHT);
    e.owner.paused = true;
    t.tick(&e).await;
    assert!(t.ps().calls().is_empty(), "paused");
}

/// The agent behind a pool, in the given tuner mode; its backend answers `/api/ps` in full.
async fn auto_cluster(mode: Mode) -> Cluster {
    use_ports(8750);
    let mut c = Cluster::new().await;
    c.add_with(
        "a",
        AddOpts {
            backend: BackendOpts {
                loaded: vec!["m1"],
                ps: Some(vec![json!({"name": "m1", "size": 4_000_000_000u64, "size_vram": 4_000_000_000u64, "context_length": 4096})]),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    c.members["a"].agent.update_cfg(|cfg| cfg.tuner_mode = mode);
    c.refresh().await;
    c
}

async fn wait_for(f: impl Fn() -> bool) {
    for _ in 0..100 {
        if f() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

fn generate_calls(c: &Cluster) -> Vec<Value> {
    c.members["a"]
        .backend
        .fb
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(p, _)| p == "/api/generate")
        .map(|(_, b)| b.clone())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn body_never_has_options() {
    let mut c = auto_cluster(Mode::Auto).await;
    assert_eq!(c.chat().await.0, 200);
    // memory is short, so the keep-alive for m1 is 2 minutes
    let a = &c.members["a"].agent;
    a.tuner.tick(&env(now_ts() + 1.0, Mode::Auto, TIGHT)).await;
    assert_eq!(c.chat().await.0, 200);
    wait_for(|| !generate_calls(&c).is_empty()).await;
    let gen_calls = generate_calls(&c);
    assert_eq!(
        gen_calls.len(),
        1,
        "one follow-up that sets the keep-alive: {gen_calls:?}"
    );
    assert_eq!(
        gen_calls[0],
        json!({"model": "m1", "prompt": "", "keep_alive": 120})
    );
    for (path, body) in c.members["a"].backend.fb.calls.lock().unwrap().iter() {
        assert!(
            body.get("options").is_none(),
            "{path} carries options: {body}"
        );
        for k in ["num_ctx", "num_batch", "num_gpu"] {
            assert!(body.get(k).is_none(), "{path} carries {k}");
        }
        if path == "/v1/chat/completions" {
            assert!(
                body.get("keep_alive").is_none(),
                "the OpenAI route ignores keep_alive; it is set natively"
            );
        }
    }
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn off_stops_injection() {
    let mut c = auto_cluster(Mode::Auto).await;
    assert_eq!(c.chat().await.0, 200);
    let a = c.members["a"].agent.clone();
    a.tuner.tick(&env(now_ts() + 1.0, Mode::Auto, TIGHT)).await;
    a.update_cfg(|cfg| cfg.tuner_mode = Mode::Off);
    assert_eq!(c.chat().await.0, 200);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        generate_calls(&c).is_empty(),
        "Off sends no keep-alive, even before the next tick"
    );
    // Suggest does not either
    a.update_cfg(|cfg| cfg.tuner_mode = Mode::Suggest);
    assert_eq!(c.chat().await.0, 200);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(generate_calls(&c).is_empty());
    c.close().await;
}

/// Finding (2026-12-14, Ollama 0.34.0, gemma3:4b): `/v1/chat/completions` ignores `keep_alive`.
/// Run by hand: `BARNRAISE_E2E_OLLAMA=1 cargo test --test tuner -- --ignored`.
#[tokio::test]
#[ignore]
async fn real_ollama_keep_alive_on_v1() {
    if std::env::var("BARNRAISE_E2E_OLLAMA").is_err() {
        return;
    }
    let model = std::env::var("BARNRAISE_E2E_MODEL").unwrap_or("gemma3:4b".into());
    let http = http_client(2.0, 120.0);
    let b = Backend::new(
        "http://127.0.0.1:11434",
        "ollama",
        None,
        http_client(2.0, 120.0),
    )
    .unwrap();
    let ask = |extra: Value| {
        let mut body = json!({"model": model, "messages": [{"role": "user", "content": "Say hi"}], "max_tokens": 2});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let http = http.clone();
        async move {
            http.post("http://127.0.0.1:11434/v1/chat/completions")
                .json(&body)
                .send()
                .await
                .unwrap();
        }
    };
    ask(json!({"keep_alive": "20m"})).await;
    let left = |d: &[LoadedModel]| {
        d.iter()
            .find(|m| m.name == model)
            .and_then(|m| m.expires_at)
            .map(|e| e - now_ts())
    };
    let secs = left(&b.loaded_detail().await).expect("model loaded");
    println!("expires in {secs:.0} s after a /v1 request with keep_alive 20m (default is 300)");
    assert!(
        secs < 400.0,
        "if this fails, /v1 honours keep_alive and the follow-up call is not needed"
    );
    // the native route does
    http.post("http://127.0.0.1:11434/api/generate")
        .json(&json!({"model": model, "prompt": "", "keep_alive": "20m"}))
        .send()
        .await
        .unwrap();
    let secs = left(&b.loaded_detail().await).unwrap();
    assert!(secs > 1000.0, "native keep_alive honoured: {secs}");
    http.post("http://127.0.0.1:11434/api/generate")
        .json(&json!({"model": model, "prompt": "", "keep_alive": 0}))
        .send()
        .await
        .unwrap();
}

// ---- tuner-06: "Do it" and "Not now" ---------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn do_runs_one_unload() {
    let mut c = auto_cluster(Mode::Suggest).await;
    assert_eq!(c.chat().await.0, 200);
    let a = c.members["a"].agent.clone();
    // m1 was used a few minutes ago and memory is short: Suggest offers to unload it
    let mut e = env(now_ts() + 300.0, Mode::Suggest, TIGHT);
    e.owner.ceiling = 2;
    a.tuner.tick(&e).await;
    assert!(
        generate_calls(&c).is_empty(),
        "Suggest sends nothing by itself"
    );
    let view = a.tuner_view();
    let card = view["advice"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["id"] == "unload:m1")
        .expect("a card")
        .clone();
    assert_eq!(card["can_do"], true);
    a.tuner_do("unload:m1", &e).await.unwrap();
    let calls = generate_calls(&c);
    assert_eq!(
        calls,
        vec![json!({"model": "m1", "prompt": "", "keep_alive": 0})]
    );
    let log = a.tuner_view()["log"].clone();
    assert_eq!(log[0]["manual"], true);
    assert!(
        log[0]["text"].as_str().unwrap().contains("Unloaded m1"),
        "{log}"
    );
    // a card the tuner no longer shows is refused
    assert!(
        a.tuner_do("unload:gone", &e)
            .await
            .unwrap_err()
            .contains("out of date")
    );
    // while the owner has paused the machine nothing is done
    let mut blocked = e.clone();
    blocked.owner.paused = true;
    a.tuner.tick(&blocked).await;
    assert!(a.tuner_do("unload:m1", &blocked).await.is_err());
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hide_24h() {
    let mut c = auto_cluster(Mode::Suggest).await;
    assert_eq!(c.chat().await.0, 200);
    let a = c.members["a"].agent.clone();
    let e = env(now_ts() + 300.0, Mode::Suggest, TIGHT);
    a.tuner.tick(&e).await;
    let ids = |a: &barnraise::agent::Agent| -> Vec<String> {
        a.tuner_view()["advice"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["id"].as_str().unwrap().to_string())
            .collect()
    };
    assert!(ids(&a).contains(&"unload:m1".to_string()));
    a.tuner_hide("unload:m1", e.now);
    assert!(!ids(&a).contains(&"unload:m1".to_string()), "hidden");
    // it is kept in the config, so a restart still hides it, and it comes back after a day
    let saved = a.cfg().tuner_hidden;
    assert!(saved["unload:m1"] > e.now + 86_000.0);
    let later = a.tuner_view_at(e.now + 86_500.0);
    assert!(
        later["advice"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["id"] == "unload:m1"),
        "back after a day"
    );
    c.close().await;
}
