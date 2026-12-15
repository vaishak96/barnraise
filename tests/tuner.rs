//! Machine tuner (spec 16). Integration tests use ports 8750-8759 and run one at a time.
#![allow(clippy::await_holding_lock)]
mod common;

use barnraise::backend::{Backend, LoadedModel};
use barnraise::tune::{GIB, MemFacts, Mode, Os, OwnerState, Sample};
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
    assert_eq!(
        (d[0].size, d[0].size_vram),
        (6_000_000_000, Some(4_000_000_000))
    );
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
        size_vram: Some(4 * GIB),
        in_flight: 0,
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

/// When the owner's switches stop the tuner (paused, idle-only, off schedule) the limit in force
/// is the ceiling, not the last value the tuner wanted.
#[tokio::test]
async fn gated_limit_is_the_ceiling() {
    let t = tuner_with_two_idle(MemPs::with_loaded(vec![resident("a"), resident("b")]));
    t.tick(&env(100.0, Mode::Auto, TIGHT)).await;
    assert_eq!(t.limit(4), 1, "tight: down to 1");
    for block in 0..3 {
        let mut e = env(200.0 + f64::from(block) * 100.0, Mode::Auto, TIGHT);
        match block {
            0 => e.owner.paused = true,
            1 => e.owner.idle_blocked = true,
            _ => e.owner.off_schedule = true,
        }
        t.tick(&e).await;
        assert_eq!(t.limit(4), 4, "blocked case {block}: the ceiling stands");
        assert_eq!(t.stats(4).limit, 4);
        // and the tuner goes back to 1 when it may act again
        t.tick(&env(250.0 + f64::from(block) * 100.0, Mode::Auto, TIGHT))
            .await;
        assert_eq!(t.limit(4), 1);
    }
}

fn sample(model: &str, at: f64) -> Sample {
    Sample {
        model: model.into(),
        at,
        ctx_tokens: 100,
        ttfb: 0.5,
        tps: 20.0,
        in_flight: 1,
        wait_s: 0.0,
    }
}

/// "Do it" on a keep-alive card sets the value on a loaded model, and never loads one that is not loaded.
#[tokio::test]
async fn keep_alive_do_never_loads() {
    let t = Tuner::new(MemPs::with_loaded(vec![resident("a")]));
    for m in ["a", "b"] {
        t.begin(m, 50.0);
        t.end(m, 51.0);
        t.record(sample(m, 50.0));
    }
    let e = env(100.0, Mode::Suggest, TIGHT);
    t.tick(&e).await;
    let ids: Vec<_> = t.plan().advise.into_iter().map(|a| a.id).collect();
    assert!(ids.contains(&"keep-alive:a:120".to_string()), "{ids:?}");
    assert!(ids.contains(&"keep-alive:b:120".to_string()), "{ids:?}");
    let err = t.do_advice("keep-alive:b:120", &e).await.unwrap_err();
    assert!(err.contains("not loaded"), "{err}");
    assert!(t.ps().calls().is_empty(), "{:?}", t.ps().calls());
    t.do_advice("keep-alive:a:120", &e).await.unwrap();
    assert_eq!(t.ps().calls(), vec![PsCall::Preload("a".into(), 120)]);
}

/// A card can be minutes old by the time it is pressed: a model that has a request in flight or
/// was used a moment ago must not be unloaded.
#[tokio::test]
async fn unload_do_rechecks_in_flight() {
    let t = tuner_with_two_idle(MemPs::with_loaded(vec![resident("a"), resident("b")]));
    let e = env(100.0, Mode::Suggest, TIGHT);
    t.tick(&e).await;
    assert!(t.plan().advise.iter().any(|a| a.id == "unload:a"));
    t.begin("a", 99.0);
    let err = t.do_advice("unload:a", &e).await.unwrap_err();
    assert!(err.contains("in use"), "{err}");
    assert!(
        t.ps().calls().is_empty(),
        "never unload with a request in flight"
    );
    t.end("a", 100.0);
    assert!(t.do_advice("unload:a", &e).await.is_err(), "used just now");
    assert!(t.ps().calls().is_empty());
    // once it has been idle for a minute the card works
    assert!(
        t.do_advice("unload:a", &env(161.0, Mode::Suggest, TIGHT))
            .await
            .is_ok()
    );
    assert_eq!(t.ps().calls(), vec![PsCall::Unload("a".into())]);
}

/// The keep-alive follow-up of the request path: one in flight per model, not repeated within a
/// minute, logged when it fails, and gated by the owner at call time.
#[tokio::test]
async fn set_keep_alive_rules() {
    let ps = MemPs::with_loaded(vec![resident("a")]);
    let t = Tuner::new(ps);
    t.begin("a", 50.0);
    t.end("a", 51.0);
    t.record(sample("a", 50.0));
    let e = env(100.0, Mode::Auto, TIGHT);
    t.tick(&e).await;
    assert_eq!(t.keep_alive_for("a"), Some(120));
    // two at once: one call
    let (x, y) = (
        t.set_keep_alive("a", Mode::Auto, &e.owner, 100.0),
        t.set_keep_alive("a", Mode::Auto, &e.owner, 100.0),
    );
    tokio::join!(x, y);
    assert_eq!(t.ps().calls(), vec![PsCall::Preload("a".into(), 120)]);
    // the same value again within a minute: none; after a minute: one
    t.set_keep_alive("a", Mode::Auto, &e.owner, 130.0).await;
    assert_eq!(t.ps().calls().len(), 1);
    t.set_keep_alive("a", Mode::Auto, &e.owner, 161.0).await;
    assert_eq!(t.ps().calls().len(), 2);
    // paused, off schedule, not listed, not Auto: none
    let mut p = e.owner.clone();
    p.paused = true;
    t.set_keep_alive("a", Mode::Auto, &p, 500.0).await;
    let mut p = e.owner.clone();
    p.models = vec!["other".into()];
    t.set_keep_alive("a", Mode::Auto, &p, 500.0).await;
    t.set_keep_alive("a", Mode::Suggest, &e.owner, 500.0).await;
    assert_eq!(t.ps().calls().len(), 2);
    // a failure is logged without anything but the error, and tried again next time
    t.ps().fail(true);
    t.set_keep_alive("a", Mode::Auto, &e.owner, 600.0).await;
    t.ps().fail(false);
    let note = t
        .log()
        .into_iter()
        .find(|a| a.kind == ActionKind::Note)
        .expect("a note");
    assert!(
        note.text.contains("Could not set how long a stays loaded"),
        "{}",
        note.text
    );
    t.set_keep_alive("a", Mode::Auto, &e.owner, 601.0).await;
    assert_eq!(
        t.ps().calls().len(),
        3,
        "a failed call does not count as sent"
    );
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

/// Requests that follow each other must not each send the same keep-alive call.
#[tokio::test(flavor = "multi_thread")]
async fn keep_alive_call_sent_once_per_minute() {
    let mut c = auto_cluster(Mode::Auto).await;
    assert_eq!(c.chat().await.0, 200);
    let a = &c.members["a"].agent;
    a.tuner.tick(&env(now_ts() + 1.0, Mode::Auto, TIGHT)).await;
    for _ in 0..3 {
        assert_eq!(c.chat().await.0, 200);
    }
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert_eq!(
        generate_calls(&c).len(),
        1,
        "one call for the same value within a minute: {:?}",
        generate_calls(&c)
    );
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

/// Switching to Off must drop the old cards and loaded list at once, and "Do it" must refuse.
#[tokio::test(flavor = "multi_thread")]
async fn off_clears_plan_and_refuses_do() {
    let mut c = auto_cluster(Mode::Suggest).await;
    assert_eq!(c.chat().await.0, 200);
    let a = c.members["a"].agent.clone();
    let e = env(now_ts() + 300.0, Mode::Suggest, TIGHT);
    a.tuner.tick(&e).await;
    assert!(!a.tuner_view()["advice"].as_array().unwrap().is_empty());
    assert!(!a.tuner_view()["loaded"].as_array().unwrap().is_empty());
    a.tuner_set_mode(Mode::Off);
    let v = a.tuner_view();
    assert!(v["advice"].as_array().unwrap().is_empty(), "{v}");
    assert!(v["loaded"].as_array().unwrap().is_empty(), "{v}");
    let off = env(e.now, Mode::Off, TIGHT);
    assert!(a.tuner_do("unload:m1", &off).await.is_err());
    assert!(generate_calls(&c).is_empty(), "nothing was run in Off");
    c.close().await;
}

/// The same when the mode is changed under the tuner's feet (config edit): the view and "Do it" follow the mode.
#[tokio::test(flavor = "multi_thread")]
async fn do_refused_when_mode_is_off() {
    let mut c = auto_cluster(Mode::Suggest).await;
    assert_eq!(c.chat().await.0, 200);
    let a = c.members["a"].agent.clone();
    let e = env(now_ts() + 300.0, Mode::Suggest, TIGHT);
    a.tuner.tick(&e).await;
    a.update_cfg(|cfg| cfg.tuner_mode = Mode::Off);
    assert!(a.tuner_view()["advice"].as_array().unwrap().is_empty());
    assert!(a.tuner_do("unload:m1", &e).await.is_err());
    assert!(
        a.tuner
            .do_advice("unload:m1", &env(e.now, Mode::Off, TIGHT))
            .await
            .is_err()
    );
    assert!(generate_calls(&c).is_empty());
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

// ---- tuner-08: the pool's hints -----------------------------------------------------------

const FAR: f64 = 4_000_000_000.0;

async fn send_hint(c: &Cluster, who: &str, kind: &str, model: &str) -> u16 {
    let m = &c.members[who];
    let body = json!({"hints": [{"model": model, "kind": kind, "until": now_ts() + 60.0}]});
    raw(
        m.port,
        "POST",
        "/barnraise/tune",
        Some(&body),
        &auth(&m.token()),
    )
    .await
    .0
}

/// A cluster with one agent `a` in `mode` that has served m1 once, with room to spare.
async fn served_cluster(mode: Mode, has: Vec<&'static str>) -> Cluster {
    use_ports(8750);
    let mut c = Cluster::new().await;
    c.add_with(
        "a",
        AddOpts {
            backend: BackendOpts {
                has,
                loaded: vec!["m1"],
                ps: Some(vec![json!({"name": "m1", "size": 1_000_000_000u64, "size_vram": 1_000_000_000u64, "context_length": 4096})]),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    c.refresh().await;
    assert_eq!(c.chat().await.0, 200);
    // the mode is set after the pool's first look, so no hint of its own is waiting
    c.members["a"].agent.update_cfg(|cfg| cfg.tuner_mode = mode);
    c
}

#[tokio::test(flavor = "multi_thread")]
async fn hint_refused_in_off() {
    let mut c = served_cluster(Mode::Off, vec!["m1"]).await;
    assert_eq!(send_hint(&c, "a", "keep_hot", "m1").await, 403);
    assert!(c.members["a"].agent.live_hints(now_ts()).is_empty());
    c.members["a"].agent.tuner_set_mode(Mode::Suggest);
    assert_eq!(send_hint(&c, "a", "keep_hot", "m1").await, 204);
    assert_eq!(send_hint(&c, "a", "shout", "m1").await, 422, "unknown kind");
    assert_eq!(
        send_hint(&c, "a", "release", "bad name!").await,
        422,
        "bad model name"
    );
    let m = &c.members["a"];
    assert_eq!(
        raw(
            m.port,
            "POST",
            "/barnraise/tune",
            Some(&json!({"hints": 3})),
            &auth(&m.token())
        )
        .await
        .0,
        422
    );
    assert_eq!(
        raw(
            m.port,
            "POST",
            "/barnraise/tune",
            Some(&json!({"hints": []})),
            &auth("nope")
        )
        .await
        .0,
        401
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hint_applied_in_auto() {
    let mut c = served_cluster(Mode::Auto, vec!["m1"]).await;
    assert_eq!(send_hint(&c, "a", "keep_hot", "m1").await, 204);
    let a = c.members["a"].agent.clone();
    // memory is fine: a keep-hot hint holds m1 for at least 30 minutes
    a.tuner.tick(&a.tuner_env().await).await;
    let env_now = env(now_ts() + 1.0, Mode::Auto, 8 * GIB);
    let mut e = env_now;
    e.hints = a.live_hints(now_ts());
    a.tuner.tick(&e).await;
    assert_eq!(a.tuner.keep_alive_for("m1"), Some(1800));
    assert_eq!(c.chat().await.0, 200);
    wait_for(|| !generate_calls(&c).is_empty()).await;
    assert_eq!(
        generate_calls(&c),
        vec![json!({"model": "m1", "prompt": "", "keep_alive": 1800})]
    );
    // a hint lives for a minute: later, nothing is held
    assert!(a.live_hints(now_ts() + 61.0).is_empty());
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hint_advice_in_suggest() {
    let mut c = served_cluster(Mode::Suggest, vec!["m1"]).await;
    assert_eq!(send_hint(&c, "a", "keep_hot", "m1").await, 204);
    let a = c.members["a"].agent.clone();
    let mut e = env(now_ts() + 1.0, Mode::Suggest, 8 * GIB);
    e.hints = a.live_hints(now_ts());
    a.tuner.tick(&e).await;
    let advice = a.tuner_view()["advice"].clone();
    assert!(
        advice.as_array().unwrap().iter().any(|x| x["text"]
            .as_str()
            .unwrap()
            .contains("Keep m1 loaded for 30 min")
            && x["can_do"] == true),
        "{advice}"
    );
    assert!(
        generate_calls(&c).is_empty(),
        "Suggest changes nothing by itself"
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hint_preloads_an_installed_model_in_auto() {
    use barnraise::tune::Installed;
    let mut c = served_cluster(Mode::Auto, vec!["m1", "m2"]).await;
    assert_eq!(send_hint(&c, "a", "keep_hot", "m2").await, 204);
    let a = c.members["a"].agent.clone();
    let mut e = env(now_ts() + 1.0, Mode::Auto, 8 * GIB);
    e.installed = vec![
        Installed {
            name: "m2".into(),
            size: 2 * GIB,
        },
        Installed {
            name: "m9".into(),
            size: GIB,
        },
    ];
    e.hints = a.live_hints(now_ts());
    a.tuner.tick(&e).await;
    assert_eq!(
        generate_calls(&c),
        vec![json!({"model": "m2", "prompt": "", "keep_alive": 1800})]
    );
    // a model that is not installed is never loaded, whatever the pool says
    assert_eq!(send_hint(&c, "a", "keep_hot", "m9").await, 204);
    e.now += 120.0;
    e.hints = a.live_hints(now_ts());
    e.installed.retain(|m| m.name != "m9");
    a.tuner.tick(&e).await;
    assert_eq!(generate_calls(&c).len(), 1);
    let _ = FAR;
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_pool_sends_release_to_auto_machines_only() {
    use_ports(8750);
    let mut c = Cluster::new().await;
    for (name, mode) in [
        ("auto", Mode::Auto),
        ("off", Mode::Off),
        ("sug", Mode::Suggest),
    ] {
        c.add_with(
            name,
            AddOpts {
                backend: BackendOpts {
                    loaded: vec!["m1"],
                    ps: Some(vec![json!({"name": "m1", "size": 1_000_000_000u64, "size_vram": 1_000_000_000u64})]),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await;
        c.members[name]
            .agent
            .update_cfg(|cfg| cfg.tuner_mode = mode);
    }
    c.refresh().await; // the first look learns each mode
    c.refresh().await; // the second sends hints
    let hints = |n: &str| c.members[n].agent.live_hints(now_ts());
    assert_eq!(
        hints("auto")
            .iter()
            .map(|h| (h.model.as_str(), h.kind))
            .collect::<Vec<_>>(),
        vec![("m1", barnraise::tune::HintKind::Release)],
        "m1 was never asked for: give the memory back"
    );
    assert!(hints("off").is_empty(), "never to an Off machine");
    assert!(
        hints("sug").is_empty(),
        "Release is for machines that act on their own"
    );
    c.close().await;
}

// ---- tuner-10: metrics ------------------------------------------------------------

fn count(t: &Tuner<MemPs>, kind: &str, label: &str) -> u64 {
    t.stats(4)
        .actions
        .iter()
        .find(|c| c.kind == kind && c.label == label)
        .map_or(0, |c| c.n)
}

#[tokio::test]
async fn tuner_actions_counted() {
    let t = tuner_with_two_idle(MemPs::with_loaded(vec![resident("a"), resident("b")]));
    t.tick(&env(100.0, Mode::Auto, TIGHT)).await;
    assert_eq!(count(&t, "unload", "auto"), 1);
    t.tick(&env(105.0, Mode::Auto, TIGHT)).await; // too soon: nothing new
    assert_eq!(count(&t, "unload", "auto"), 1, "one action, one count");
    assert_eq!(count(&t, "unload", "suggest"), 0);
    assert!(t.stats(4).tight);
    // a note is not an action
    let all: u64 = t.stats(4).actions.iter().map(|c| c.n).sum();
    assert_eq!(
        all,
        t.log()
            .iter()
            .filter(|a| a.kind != ActionKind::Note)
            .count() as u64
    );
}

#[tokio::test]
async fn reload_counted() {
    let t = tuner_with_two_idle(MemPs::with_loaded(vec![resident("a"), resident("b")]));
    t.tick(&env(100.0, Mode::Auto, TIGHT)).await; // unloads a
    t.begin("b", 150.0); // b was never unloaded
    t.end("b", 151.0);
    assert_eq!(t.stats(4).reloads, 0, "only the tuner's own unloads count");
    t.begin("a", 400.0);
    assert_eq!(t.stats(4).reloads, 1, "a was unloaded 300 s ago");
    t.end("a", 401.0);
    t.begin("a", 500.0);
    assert_eq!(t.stats(4).reloads, 1, "counted once per unload");
    // an unload long ago is not a wrong unload
    t.tick(&env(131.0, Mode::Auto, TIGHT)).await; // unloads b
    t.begin("b", 131.0 + 700.0);
    assert_eq!(t.stats(4).reloads, 1, "after 10 min it was a fair call");
}

// ---- tuner-12: four machines, one per mode, on the wire ---------------------------------

fn calls_of(c: &Cluster, name: &str, path: &str) -> Vec<Value> {
    c.members[name]
        .backend
        .fb
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(p, _)| p == path)
        .map(|(_, b)| b.clone())
        .collect()
}

/// Spec 16's mode table, through the pool: Off and Suggest never touch Ollama's keep-alive, Auto
/// sets it after a request and unloads one idle model under pressure; the ceiling holds in every
/// mode and no body the agent sends carries `options`.
#[tokio::test(flavor = "multi_thread")]
async fn modes_on_the_wire() {
    use_ports(8750);
    let mut c = Cluster::new().await;
    let rows = [
        ("off", Mode::Off, "mo"),
        ("sug", Mode::Suggest, "ms"),
        ("auto", Mode::Auto, "ma"),
        ("auto2", Mode::Auto, "mb"),
    ];
    for (name, mode, model) in rows {
        c.add_with(
            name,
            AddOpts {
                models: vec![model],
                max_concurrent: 3,
                backend: BackendOpts {
                    has: vec![model],
                    loaded: vec![model],
                    ps: Some(vec![
                        json!({"name": model, "size": 4_000_000_000u64, "size_vram": 4_000_000_000u64, "context_length": 4096}),
                        json!({"name": format!("{model}-old"), "size": 4_000_000_000u64, "size_vram": 4_000_000_000u64}),
                    ]),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await;
        c.members[name]
            .agent
            .update_cfg(|cfg| cfg.tuner_mode = mode);
    }
    c.refresh().await;
    for (_, _, model) in rows {
        let body = json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
        assert_eq!(c.request(&body, None, &[]).await.0, 200, "{model}");
    }
    // a tick under pressure on every machine
    for (name, mode, _) in rows {
        let a = c.members[name].agent.clone();
        a.tuner.tick(&env(now_ts() + 1.0, mode, TIGHT)).await;
    }
    for (_, _, model) in rows {
        let body = json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
        assert_eq!(c.request(&body, None, &[]).await.0, 200, "{model}");
    }
    wait_for(|| !calls_of(&c, "auto", "/api/generate").is_empty()).await;
    for (name, mode, model) in rows {
        let gen_calls = calls_of(&c, name, "/api/generate");
        match mode {
            Mode::Off | Mode::Suggest => {
                assert!(gen_calls.is_empty(), "{name} ({mode:?}): {gen_calls:?}");
            }
            Mode::Auto => {
                assert!(
                    gen_calls
                        .iter()
                        .any(|b| b["model"] == model && b["keep_alive"].is_number()),
                    "{name}: the keep-alive after the request: {gen_calls:?}"
                );
                let unloads: Vec<_> = gen_calls.iter().filter(|b| b["keep_alive"] == 0).collect();
                assert!(
                    unloads.len() <= 1,
                    "{name}: one unload at most: {unloads:?}"
                );
            }
        }
        let info = c.members[name].agent.info().await;
        assert!(
            info["limit"].as_u64().unwrap() <= 3,
            "{name}: the ceiling holds: {info}"
        );
        for (path, b) in c.members[name].backend.fb.calls.lock().unwrap().iter() {
            assert!(b.get("options").is_none(), "{name} {path}: {b}");
        }
    }
    c.close().await;
}

// ---- tuner-12: the real run on this Mac -----------------------------------------------------

/// What one phase of the real run measured.
struct Phase {
    waits: Vec<f64>,
    secs: f64,
    mem_gb: f64,
    reloads: u32,
}

fn pct(v: &[f64], p: usize) -> f64 {
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    s[(s.len() * p / 100).min(s.len() - 1)]
}

/// One phase: 30 small requests (10 groups of 3 at once, a short pause between groups). With the
/// tuner (`auto`) every request goes through begin/end/record, a tick runs between groups and the
/// keep-alive follow-up is sent as the agent does. Nothing is sent to Ollama but chat requests,
/// the tuner's own native calls and `/api/ps` reads.
async fn real_phase(model: &str, auto: bool, log: &mut Vec<String>) -> Phase {
    use barnraise::tuner::OllamaPs;
    let http = http_client(2.0, 120.0);
    let b = std::sync::Arc::new(
        Backend::new("http://127.0.0.1:11434", "ollama", None, http.clone()).unwrap(),
    );
    let tuner = std::sync::Arc::new(Tuner::new(OllamaPs(b.clone())));
    let started = std::time::Instant::now();
    let (mut waits, mut reloads, mut mem) = (vec![], 0u32, 0f64);
    let mut was_loaded = false;
    let mut we_unloaded = false;
    for group in 0..10 {
        let mut jobs = vec![];
        for _ in 0..3 {
            let (http, tuner, model) = (http.clone(), tuner.clone(), model.to_string());
            jobs.push(tokio::spawn(async move {
                let t0 = std::time::Instant::now();
                let now = now_ts();
                if auto {
                    tuner.begin(&model, now);
                }
                let r = http
                    .post("http://127.0.0.1:11434/v1/chat/completions")
                    .json(&json!({"model": model, "max_tokens": 8, "stream": false,
                        "messages": [{"role": "user", "content": "Reply with the word ok."}]}))
                    .send()
                    .await
                    .unwrap();
                assert!(r.status().is_success(), "{}", r.status());
                let _ = r.bytes().await;
                let dt = t0.elapsed().as_secs_f64();
                if auto {
                    tuner.end(&model, now_ts());
                    tuner.record(barnraise::tune::Sample {
                        model: model.clone(),
                        at: now_ts(),
                        ctx_tokens: 64,
                        ttfb: dt,
                        tps: 8.0 / dt.max(0.001),
                        in_flight: 3,
                        wait_s: 0.0,
                    });
                    if let Some(k) = tuner.keep_alive_for(&model) {
                        let _ = http
                            .post("http://127.0.0.1:11434/api/generate")
                            .json(&json!({"model": model, "prompt": "", "keep_alive": k}))
                            .send()
                            .await;
                    }
                }
                dt
            }));
        }
        for j in jobs {
            waits.push(j.await.unwrap());
        }
        let ps = b.loaded_detail().await;
        mem = mem.max(ps.iter().map(|m| m.size).sum::<u64>() as f64 / GIB as f64);
        let loaded = ps.iter().any(|m| m.name == model);
        if group > 0 && was_loaded && !loaded && !we_unloaded {
            reloads += 1; // it left without the tuner unloading it
        }
        was_loaded = loaded;
        if auto {
            let p = barnraise::profile::current();
            let e = Env {
                now: now_ts(),
                mode: Mode::Auto,
                owner: OwnerState {
                    paused: false,
                    idle_blocked: false,
                    off_schedule: false,
                    models: vec![model.to_string()],
                    ceiling: 3,
                },
                mem: MemFacts {
                    total: p.ram_gb.map(|g| (g * GIB as f64) as u64),
                    free: p.free_gb.map(|g| (g * GIB as f64) as u64),
                    unified: true,
                    discrete_gpu: false,
                },
                shapes: Default::default(),
                installed: vec![],
                hints: vec![],
                os: Os::Mac,
            };
            tuner.tick(&e).await;
            for a in tuner.log() {
                let line = format!("{:?} {}", a.kind, a.text);
                if !log.contains(&line) {
                    we_unloaded |= a.kind == ActionKind::Unload;
                    log.push(line);
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    if auto {
        println!("limit the tuner ended on: {}", tuner.limit(3));
    }
    Phase {
        waits,
        secs: started.elapsed().as_secs_f64(),
        mem_gb: mem,
        reloads,
    }
}

/// Before and after on real Ollama. By hand only:
/// `BARNRAISE_E2E_OLLAMA=1 BARNRAISE_E2E_MODEL=gemma3:4b cargo test --test tuner real_run -- --ignored --nocapture`
/// It loads one model, sends 60 small chat requests, then unloads that model. It changes no
/// Ollama setting and pulls nothing; use a model that is not a corrobo one.
#[tokio::test]
#[ignore]
async fn real_run_off_then_auto() {
    if std::env::var("BARNRAISE_E2E_OLLAMA").is_err() {
        return;
    }
    let model = std::env::var("BARNRAISE_E2E_MODEL").unwrap_or("gemma3:4b".into());
    assert!(!model.starts_with("corrobo"), "not a corrobo model");
    let http = http_client(2.0, 120.0);
    let b = Backend::new("http://127.0.0.1:11434", "ollama", None, http.clone()).unwrap();
    let unload = || async {
        http.post("http://127.0.0.1:11434/api/generate")
            .json(&json!({"model": model, "prompt": "", "keep_alive": 0}))
            .send()
            .await
            .unwrap();
    };
    let before = b.loaded_detail().await;
    assert!(before.is_empty(), "start with nothing loaded: {before:?}");
    let mut log = vec![];
    let off = real_phase(&model, false, &mut log).await;
    unload().await;
    let auto = real_phase(&model, true, &mut log).await;
    // the tuner's keep-alive must not outlive the run: put Ollama back as found
    let during = b.loaded_detail().await;
    let kept = during
        .iter()
        .find(|m| m.name == model)
        .and_then(|m| m.expires_at);
    unload().await;
    let after = b.loaded_detail().await;
    println!("\nphase   wait p50  wait p95  requests/min  peak model memory  reloads");
    for (name, p) in [("Off", &off), ("Auto", &auto)] {
        println!(
            "{name:<6} {:>8.2}s {:>8.2}s {:>13.1} {:>14.1} GiB {:>8}",
            pct(&p.waits, 50),
            pct(&p.waits, 95),
            60.0 * p.waits.len() as f64 / p.secs,
            p.mem_gb,
            p.reloads
        );
    }
    println!("tuner actions:");
    for l in &log {
        println!("  {l}");
    }
    println!(
        "keep-alive left at the end of Auto: {:?} s",
        kept.map(|e| e - now_ts())
    );
    assert_eq!(
        off.reloads + auto.reloads,
        0,
        "nothing reloaded that the tuner did not unload"
    );
    assert!(
        after.is_empty(),
        "Ollama is left with nothing loaded: {after:?}"
    );
}

#[tokio::test]
async fn a_lowered_limit_is_not_explained_as_allowed() {
    // Plenty of memory, but requests that ran two at a time waited ten times longer for their
    // first token: Ollama runs one at a time, so the limit drops, and not because memory "allows" it.
    let t = Tuner::new(MemPs::with_loaded(vec![resident("a")]));
    for i in 0..6 {
        let at = 10.0 + f64::from(i);
        t.record(sample("a", at));
        t.record(Sample {
            in_flight: 2,
            ttfb: 5.0,
            ..sample("a", at)
        });
    }
    for i in 1..=3 {
        t.tick(&env(100.0 + f64::from(i) * 100.0, Mode::Auto, 12 * GIB))
            .await;
    }
    let lim = t
        .log()
        .into_iter()
        .find(|a| a.text.starts_with("Parallel limit"))
        .expect("the limit moved");
    assert!(t.limit(4) < 4, "{lim:?}");
    assert!(!lim.text.contains("allow it"), "{}", lim.text);
}

/// A model the tuner has just kept alive is not unloaded a minute later; swapping (over 97% of
/// memory) is the one exception, and it wins at once.
#[tokio::test]
async fn a_model_just_kept_alive_is_not_unloaded() {
    let setup = || async {
        let t = Tuner::new(MemPs::with_loaded(vec![resident("a"), resident("b")]));
        for (m, at) in [("a", 10.0), ("b", 20.0)] {
            t.begin(m, at);
            t.end(m, at + 1.0);
            t.record(sample(m, at));
        }
        // tick 1 unloads "a" (least recently used); "b" gets a keep-alive after a request
        let e = env(100.0, Mode::Auto, TIGHT);
        t.tick(&e).await;
        t.ps().set_loaded(vec![resident("b")]);
        t.set_keep_alive("b", Mode::Auto, &e.owner, 105.0).await;
        assert_eq!(t.ps().calls().len(), 2, "unload a, keep-alive b");
        t
    };
    let t = setup().await;
    t.tick(&env(140.0, Mode::Auto, TIGHT)).await;
    assert_eq!(
        t.ps().calls().len(),
        2,
        "b was kept alive 35 s ago: left alone"
    );
    t.tick(&env(500.0, Mode::Auto, TIGHT)).await;
    assert!(
        t.ps().calls().contains(&PsCall::Unload("b".into())),
        "later it may go: {:?}",
        t.ps().calls()
    );
    let t = setup().await;
    t.tick(&env(140.0, Mode::Auto, GIB / 4)).await;
    assert!(
        t.ps().calls().contains(&PsCall::Unload("b".into())),
        "swapping wins at once: {:?}",
        t.ps().calls()
    );
}
