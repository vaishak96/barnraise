//! The placement-suggestion loop on a real pool with real agents and fake Ollama-like backends:
//! 1 pool + 4 agents + 4 backends = 9 of the 10 test ports. The owner's side is the same
//! `Pool` calls the app makes (`pod_view`, `pod_load`, `pod_hide`); the app layer has its own tests.
#![allow(dead_code, clippy::await_holding_lock)]
mod common;

use barnraise::pod::{Cfg, Suggestion, Wait, WaitKind};
use barnraise::pod_service::LoadError;
use common::*;
use std::time::{Duration, Instant};

/// Poll until `f` is true; never sleep for a fixed time.
async fn until<F: AsyncFnMut() -> bool>(secs: u64, what: &str, mut f: F) {
    let t0 = Instant::now();
    while !f().await {
        assert!(
            t0.elapsed() < Duration::from_secs(secs),
            "timed out: {what}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn backend(has: &[&'static str]) -> BackendOpts {
    BackendOpts {
        has: has.to_vec(),
        ..BackendOpts::default()
    }
}

/// "slow" holds m1 and m2 and answers one request at a time; b, c and d hold neither.
/// `lazy` machines have not allowed the pool to download models.
async fn cluster(slow_delay: f64, lazy: &[&str]) -> Cluster {
    let mut c = Cluster::new().await;
    c.pool.set_queue(8, Duration::from_secs(10));
    let slow = AddOpts {
        max_concurrent: 1,
        backend: BackendOpts {
            delay: slow_delay,
            ..backend(&["m1", "m2"])
        },
        ..AddOpts::default()
    };
    c.add_with("slow", slow).await;
    for n in ["b", "c", "d"] {
        let o = AddOpts {
            // downloads take about two seconds, long enough to run into
            backend: BackendOpts {
                pull_steps: 50,
                pull_step_ms: 40,
                ..backend(&["other"])
            },
            allow_pull: !lazy.contains(&n),
            ..AddOpts::default()
        };
        c.add_with(n, o).await;
    }
    c.pool.pod().set_cfg(Cfg {
        wait_trigger_s: 0.3,
        ..Cfg::default()
    });
    c.refresh().await;
    c
}

fn wait(c: &Cluster, model: &str) {
    c.pool.pod().record_wait(Wait {
        model: model.into(),
        waited_s: 30.0,
        at: barnraise::util::now_ts(),
        kind: WaitKind::Queued,
    });
}

fn pairs(s: &[Suggestion]) -> Vec<(&str, &str)> {
    s.iter()
        .map(|x| (x.machine.as_str(), x.model.as_str()))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn suggestion_appears_for_waiting_model() {
    let mut c = cluster(0.6, &[]).await;
    assert!(
        c.pool.pod_view().suggestions.is_empty(),
        "nothing waits yet"
    );
    // three requests for m1 on the one machine that has it: two of them wait over 300 ms
    let tasks: Vec<_> = (0..3)
        .map(|_| {
            let (http, port, key) = (c.http.clone(), c.port, c.key.clone());
            tokio::spawn(async move {
                http.post(format!("http://127.0.0.1:{port}/v1/chat/completions"))
                    .bearer_auth(key)
                    .json(&chat())
                    .send()
                    .await
                    .unwrap()
                    .status()
            })
        })
        .collect();
    for t in tasks {
        assert_eq!(t.await.unwrap(), 200);
    }
    let v = c.pool.pod_view();
    assert_eq!(v.suggestions.len(), 1, "{:?}", v.suggestions);
    let s = &v.suggestions[0];
    assert_eq!(s.model, "m1");
    assert!(
        ["b", "c", "d"].contains(&s.machine.as_str()),
        "a machine that lacks the model"
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_is_still_waiting_already_gets_a_suggestion() {
    let mut c = cluster(1.5, &[]).await;
    let tasks: Vec<_> = (0..2)
        .map(|_| {
            let (http, port, key) = (c.http.clone(), c.port, c.key.clone());
            tokio::spawn(async move {
                http.post(format!("http://127.0.0.1:{port}/v1/chat/completions"))
                    .bearer_auth(key)
                    .json(&chat())
                    .send()
                    .await
                    .unwrap()
                    .status()
            })
        })
        .collect();
    until(
        5,
        "a suggestion while the second request waits",
        async || c.pool.pod_view().suggestions.len() == 1,
    )
    .await;
    assert!(
        tasks.iter().any(|t| !t.is_finished()),
        "the request is still queued when the suggestion appears"
    );
    for t in tasks {
        assert_eq!(t.await.unwrap(), 200);
    }
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn load_it_pulls_and_machine_lists_model() {
    let mut c = cluster(0.2, &[]).await;
    wait(&c, "m1");
    let s = c.pool.pod_view().suggestions.remove(0);
    c.pool.pod_load(&s.id).await.unwrap();
    // the pool now shows it loading, and the next view does not suggest the same machine again
    assert!(
        c.pool
            .pod_view()
            .suggestions
            .iter()
            .all(|x| x.machine != s.machine)
    );
    until(20, "the machine lists the model", async || {
        c.refresh().await;
        c.pool
            .pod_view()
            .card
            .models
            .iter()
            .any(|m| m.name == "m1" && m.machines == 2)
    })
    .await;
    // requests now reach it too
    // every request its own conversation, so stickiness never decides; unmeasured machines get a turn
    for i in 0..12 {
        let body = serde_json::json!({"model": "m1",
            "messages": [{"role": "user", "content": format!("question {i}")}]});
        assert_eq!(c.request(&body, None, &[]).await.0, 200);
    }
    assert!(
        c.members[&s.machine].backend.requests() > 0,
        "a request landed on {}",
        s.machine
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn load_it_adds_the_model_to_a_machine_that_shares_an_explicit_list() {
    let mut c = Cluster::new().await;
    c.pool.set_queue(8, Duration::from_secs(10));
    let slow = AddOpts {
        max_concurrent: 1,
        backend: BackendOpts {
            delay: 0.2,
            ..backend(&["m1", "m2"])
        },
        ..AddOpts::default()
    };
    c.add_with("slow", slow).await;
    // b joined with a list of its own, and allows downloads
    let b = AddOpts {
        models: vec!["other"],
        backend: BackendOpts {
            pull_steps: 5,
            pull_step_ms: 20,
            ..backend(&["other"])
        },
        allow_pull: true,
        ..AddOpts::default()
    };
    c.add_with("b", b).await;
    c.pool.pod().set_cfg(Cfg {
        wait_trigger_s: 0.3,
        ..Cfg::default()
    });
    c.refresh().await;
    wait(&c, "m1");
    let s = c.pool.pod_view().suggestions.remove(0);
    assert_eq!((s.machine.as_str(), s.model.as_str()), ("b", "m1"));
    c.pool.pod_load(&s.id).await.unwrap();
    until(20, "the machine lists the model", async || {
        c.refresh().await;
        c.pool
            .pod_view()
            .card
            .models
            .iter()
            .any(|m| m.name == "m1" && m.machines == 2)
    })
    .await;
    assert!(
        c.members["b"]
            .agent
            .cfg
            .lock()
            .unwrap()
            .models
            .contains(&"m1".to_string()),
        "the machine's own list now has the model"
    );
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn not_now_hides_and_hourly_throttle() {
    // only b may download, so every suggestion is for b
    let mut c = cluster(0.0, &["c", "d"]).await;
    c.pool.pod().set_cfg(Cfg {
        wait_trigger_s: 0.3,
        hide_s: 2.0, // the week, scaled down for a real clock
        ..Cfg::default()
    });
    wait(&c, "m1");
    let s = c.pool.pod_view().suggestions.remove(0);
    assert_eq!((s.machine.as_str(), s.model.as_str()), ("b", "m1"));
    c.pool.pod_hide(&s.id).unwrap();
    assert!(c.pool.pod_view().suggestions.is_empty(), "hidden");
    // another model in demand: b was shown a suggestion within the hour, so it gets no new one
    wait(&c, "m2");
    assert!(c.pool.pod_view().suggestions.is_empty(), "hourly throttle");
    // the hiding ends on its own; m2 stays held back for the hour, m1 may return
    until(15, "the hidden suggestion returns", async || {
        wait(&c, "m1");
        pairs(&c.pool.pod_view().suggestions) == [("b", "m1")]
    })
    .await;
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_refusals_surface() {
    // 403: the member switched downloads off after the pool last looked
    let mut c = cluster(0.0, &[]).await;
    wait(&c, "m1");
    let s = c.pool.pod_view().suggestions.remove(0);
    c.members[&s.machine].agent.cfg.lock().unwrap().allow_pull = false;
    let e = c.pool.pod_load(&s.id).await.unwrap_err();
    assert!(
        matches!(&e, LoadError::Refused(why) if why.contains("not allowed")),
        "{e:?}"
    );
    c.close().await;
    drop(c); // the next cluster needs the serial guard

    // 409: a download started on the machine since the pool last looked
    let mut c = cluster(0.0, &[]).await;
    wait(&c, "m1");
    let s = c.pool.pod_view().suggestions.remove(0);
    let started = c.members[&s.machine]
        .agent
        .start_pull("other-model", 1)
        .await;
    assert!(started.is_ok());
    let e = c.pool.pod_load(&s.id).await.unwrap_err();
    assert!(
        matches!(&e, LoadError::Refused(why) if why.contains("already running")),
        "{e:?}"
    );
    c.close().await;
    drop(c); // the next cluster needs the serial guard

    // 507: the model is 10 TB and the machine hides memory and disk, so the pool still suggests it
    let mut c = Cluster::new().await;
    let big = AddOpts {
        backend: BackendOpts {
            size: 10_000_000_000_000,
            ..backend(&["m1"])
        },
        ..AddOpts::default()
    };
    c.add_with("h", big).await;
    let shy = AddOpts {
        backend: backend(&["other"]),
        share: barnraise::agent::Share {
            free_memory: false,
            disk: false,
            ..Default::default()
        },
        ..AddOpts::default()
    };
    c.add_with("t", shy).await;
    c.refresh().await;
    wait(&c, "m1");
    let s = c.pool.pod_view().suggestions.remove(0);
    assert!(s.needs_disk.is_some() && s.needs_mem.is_some(), "{s:?}");
    let e = c.pool.pod_load(&s.id).await.unwrap_err();
    assert!(
        matches!(&e, LoadError::Refused(why) if why.contains("disk")),
        "{e:?}"
    );
    c.close().await;
}

/// Real Ollama on this Mac: pulls one small model onto it. Does nothing unless
/// `BARNRAISE_E2E_OLLAMA=1`.
///
/// How to run (needs Ollama running at 127.0.0.1:11434 and a few hundred MB of disk and network):
///
/// ```text
/// BARNRAISE_E2E_OLLAMA=1 cargo test --test pod real_ollama_pull -- --ignored --nocapture
/// BARNRAISE_E2E_MODEL=qwen3.5:0.5b   # optional: another small model; the default is qwen3.5:0.5b
/// ```
/// The model must not be installed yet (`ollama rm` it first), or the test stops early.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "pulls a real model with this Mac's Ollama: set BARNRAISE_E2E_OLLAMA=1"]
async fn real_ollama_pull() {
    if std::env::var("BARNRAISE_E2E_OLLAMA").as_deref() != Ok("1") {
        return;
    }
    let model: &'static str = Box::leak(
        std::env::var("BARNRAISE_E2E_MODEL")
            .unwrap_or_else(|_| "qwen3.5:0.5b".into())
            .into_boxed_str(),
    );
    let mut c = Cluster::new().await;
    let holder = AddOpts {
        backend: BackendOpts {
            size: 400_000_000,
            ..backend(&[model])
        },
        ..AddOpts::default()
    };
    c.add_with("fake-holder", holder).await;
    let mac = AddOpts {
        backend_url: Some("http://127.0.0.1:11434".into()),
        ..AddOpts::default()
    };
    c.add_with("this-mac", mac).await;
    c.refresh().await;
    if c.pool.pod_card_json()["models"][0]["machines"] == 2 {
        eprintln!("{model} is already installed on this Mac: remove it first");
        c.close().await;
        return;
    }
    wait(&c, model);
    let s = c.pool.pod_view().suggestions.remove(0);
    assert_eq!(s.machine, "this-mac");
    c.pool.pod_load(&s.id).await.unwrap();
    until(600, "ollama has the model", async || {
        c.refresh().await;
        c.pool.pod_card_json()["models"][0]["machines"] == 2
    })
    .await;
    c.close().await;
}
