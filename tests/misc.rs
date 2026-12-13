//! Dashboard hardening, CLI, ledger privacy (port of tests/test_misc.py).
#![allow(clippy::await_holding_lock)]
mod common;
use common::*;
use serde_json::{Value, json};
use std::process::Command;

struct Dash {
    port: u16,
    served: Served,
}

async fn dash(c: &Cluster) -> Dash {
    let (l, port) = bind_free().await;
    let served = Served::start(l, barnraise::dashboard::router(c.pool.clone(), port, false));
    Dash { port, served }
}

async fn req(
    port: u16,
    method: &str,
    path: &str,
    body: &[u8],
    headers: &[(&str, String)],
) -> (u16, std::collections::HashMap<String, String>, Vec<u8>) {
    let mut h: Vec<(&str, String)> = vec![("Host", format!("127.0.0.1:{port}"))];
    for (k, v) in headers {
        h.retain(|(hk, _)| !hk.eq_ignore_ascii_case(k));
        h.push((k, v.clone()));
    }
    if !body.is_empty() {
        h.push(("Content-Length", body.len().to_string()));
    }
    tcp(port, method, path, &h, body).await
}

#[tokio::test(flavor = "multi_thread")]
async fn dashboard_page_and_state() {
    let mut c = Cluster::new().await;
    let mut d = dash(&c).await;
    c.add("a").await;
    c.refresh().await;
    c.chat().await;
    let (s, h, body) = req(d.port, "GET", "/", b"", &[]).await;
    assert!(s == 200 && contains(&body, b"Members can read every prompt"));
    assert!(
        h["content-security-policy"].contains("default-src 'none'")
            && h["content-security-policy"].contains("connect-src 'self'")
    );
    assert!(
        !contains(&body, b"innerHTML"),
        "untrusted names are only ever set via textContent"
    );
    assert!(
        contains(&body, b"VT323") || contains(&body, b"d09GMgABAAAAABwYAA4A"),
        "font is embedded"
    );
    let (_, _, body) = req(d.port, "GET", "/api/state", b"", &[]).await;
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert!(v["members"][0]["name"] == "a" && v["members"][0]["served"]["requests"] == 1);
    assert!(v["keys"][0]["tokens_today"] == 11 && v["keys"][0].get("hash").is_none());
    d.served.stop().await;
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dashboard_rejects_foreign_host_and_origin() {
    let mut c = Cluster::new().await;
    let mut d = dash(&c).await;
    let p = d.port;
    assert_eq!(
        req(
            p,
            "GET",
            "/api/state",
            b"",
            &[("Host", "evil.example".into())]
        )
        .await
        .0,
        403
    );
    assert_eq!(
        req(
            p,
            "GET",
            "/api/state",
            b"",
            &[("Host", format!("127.0.0.1:{p}.evil.com"))]
        )
        .await
        .0,
        403
    );
    assert_eq!(
        req(
            p,
            "GET",
            "/api/state",
            b"",
            &[("Origin", "http://evil.example".into())]
        )
        .await
        .0,
        403
    );
    assert_eq!(
        req(
            p,
            "GET",
            "/api/state",
            b"",
            &[("Origin", format!("http://127.0.0.1:{p}"))]
        )
        .await
        .0,
        200
    );
    d.served.stop().await;
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dashboard_post_is_json_only_with_origin_and_cap() {
    let mut c = Cluster::new().await;
    let mut d = dash(&c).await;
    let p = d.port;
    c.add("a").await;
    let origin = format!("http://127.0.0.1:{p}");
    let ok = [
        ("Content-Type", "application/json".to_string()),
        ("Origin", origin.clone()),
    ];
    let body = json!({"name": "a"}).to_string().into_bytes();
    let path = "/api/members/remove";
    assert_eq!(
        req(
            p,
            "POST",
            path,
            &body,
            &[("Content-Type", "text/plain".into()), ("Origin", origin)]
        )
        .await
        .0,
        415
    );
    assert_eq!(
        req(
            p,
            "POST",
            path,
            &body,
            &[("Content-Type", "application/json".into())]
        )
        .await
        .0,
        403
    );
    assert_eq!(
        req(
            p,
            "POST",
            path,
            &body,
            &[
                ("Content-Type", "application/json".into()),
                ("Origin", "http://evil.example".into())
            ]
        )
        .await
        .0,
        403
    );
    assert_eq!(req(p, "POST", path, &vec![b'x'; 10000], &ok).await.0, 413);
    assert!(c.db.member("a").is_some());
    assert_eq!(req(p, "POST", path, &body, &ok).await.0, 200);
    assert!(c.db.member("a").is_none());
    d.served.stop().await;
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn dashboard_binds_loopback_only() {
    let _lock = serial();
    // the real `serve` command binds the dashboard to 127.0.0.1 whatever --bind says
    let dir = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_barnraise");
    let run = |args: &[&str]| {
        Command::new(bin)
            .args(["--home", dir.path().to_str().unwrap()])
            .args(args)
            .output()
            .unwrap()
    };
    run(&["init", "--name", "p"]);
    let (l, port) = bind_free().await;
    let (l2, dport) = bind_free().await;
    drop((l, l2));
    let mut child = Command::new(bin)
        .args([
            "--home",
            dir.path().to_str().unwrap(),
            "serve",
            "--no-mdns",
            "--bind",
            "loopback",
            "--port",
            &port.to_string(),
            "--dashboard-port",
            &dport.to_string(),
        ])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..100 {
        if std::net::TcpStream::connect(("127.0.0.1", dport)).is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let out = String::from_utf8_lossy(
        &Command::new("lsof")
            .args(["-nP", &format!("-iTCP:{dport}"), "-sTCP:LISTEN"])
            .output()
            .unwrap()
            .stdout,
    )
    .to_string();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(out.contains("127.0.0.1:") && !out.contains("*:"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_end_to_end_state() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("h");
    let bin = env!("CARGO_BIN_EXE_barnraise");
    let run = |args: &[&str]| {
        let o = Command::new(bin)
            .env("BARNRAISE_HOME", &home)
            .args(args)
            .output()
            .unwrap();
        (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).to_string(),
        )
    };
    assert!(run(&["init", "--name", "testpool"]).0);
    let (_, out) = run(&["keys", "create", "alice", "--daily-tokens", "100"]);
    let secret = out.trim().lines().last().unwrap().to_string();
    assert!(secret.starts_with("br-"));
    let (_, listing) = run(&["keys"]);
    assert!(listing.contains("alice") && !listing.contains(&secret));
    let (_, code) = run(&["invite", "--own", "--url", "https://10.0.0.5:8740"]);
    let code = code.trim().to_string();
    assert!(code.starts_with("br1_"));
    assert!(
        !run(&["join", &code, "--name", "laptop"]).0,
        "must choose what to share"
    );
    assert!(
        run(&[
            "join", &code, "--name", "laptop", "--models", "m1", "--host", "loopback", "--port",
            "8749"
        ])
        .0
    );
    let cfg: Value =
        serde_json::from_slice(&std::fs::read(home.join("agent.json")).unwrap()).unwrap();
    assert!(cfg["models"] == json!(["m1"]) && cfg["pool_urls"] == json!(["https://10.0.0.5:8740"]));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(home.join("agent.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    assert!(run(&["keys", "revoke", "alice"]).1.contains("revoked"));
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_links_a_key_to_the_member_an_invite_names() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("h");
    let bin = env!("CARGO_BIN_EXE_barnraise");
    let run = |args: &[&str]| {
        let o = Command::new(bin)
            .env("BARNRAISE_HOME", &home)
            .args(args)
            .output()
            .unwrap();
        (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).to_string(),
        )
    };
    assert!(run(&["init", "--name", "testpool"]).0);
    assert!(
        !run(&["keys", "link", "1", "bob"]).0,
        "no such key or member yet"
    );
    run(&["keys", "create", "bobs-key"]);
    let (ok, code) = run(&[
        "invite",
        "--person",
        "bob",
        "--url",
        "https://10.0.0.5:8740",
    ]);
    assert!(ok && code.trim().starts_with("br1_"));
    assert!(run(&["keys", "link", "1", "bob"]).1.contains("linked"));
    assert!(run(&["keys"]).1.contains("member bob"));
    assert!(!run(&["keys", "link", "1", "bob"]).0, "already linked");
    assert!(run(&["keys", "unlink", "1"]).1.contains("unlinked"));
    assert!(!run(&["keys"]).1.contains("member bob"));
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_leave_without_running_agent() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("h");
    let bin = env!("CARGO_BIN_EXE_barnraise");
    let run = |args: &[&str]| {
        let o = Command::new(bin)
            .env("BARNRAISE_HOME", &home)
            .args(args)
            .output()
            .unwrap();
        (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).to_string(),
        )
    };
    run(&["init", "--name", "p"]);
    let (_, code) = run(&["invite", "--url", "http://127.0.0.1:9"]);
    let code = code.trim().lines().last().unwrap().to_string();
    run(&[
        "join",
        &code,
        "--listen",
        "--all-models",
        "--host",
        "loopback",
        "--port",
        "8749",
        "--name",
        "m",
    ]);
    assert!(run(&["leave"]).0);
    let cfg: Value =
        serde_json::from_slice(&std::fs::read(home.join("agent.json")).unwrap()).unwrap();
    assert_eq!(cfg["left"], true);
    // an agent that left refuses to start
    assert!(!run(&["agent", "--no-mdns"]).0);
}

#[tokio::test(flavor = "multi_thread")]
async fn ledger_never_stores_prompt_text() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.refresh().await;
    let mut body = chat();
    body["messages"] = json!([{"role": "user", "content": "SECRET-PROMPT-XYZ"}]);
    c.request(&body, None, &[]).await;
    let blob = db_bytes(c.dir.path());
    assert!(!contains(&blob, b"SECRET-PROMPT-XYZ") && !contains(&blob, b"says hello"));
    c.close().await;
}

#[cfg(not(feature = "mdns"))]
#[test]
fn discovery_degrades_without_mdns() {
    assert!(barnraise::discover::browse("pool", 0.1).is_empty());
    assert!(barnraise::discover::announce("agent", "x", "192.168.1.5", 1, &[]).is_none());
}

#[test]
fn an_old_agents_info_still_parses_and_a_new_one_carries_the_new_facts() {
    use barnraise::fit::KvShape;
    use barnraise::pool::Info;
    let old: Info = serde_json::from_value(
        json!({"models": ["m1"], "accepting": true, "profile": {"cpu_cores": 4}}),
    )
    .unwrap();
    assert_eq!(old.backend, "");
    assert!(!old.allow_pull);
    assert_eq!(old.pull.state, "idle");
    assert!(old.model_shapes.is_empty());
    assert_eq!(old.profile.unwrap().chip, None);
    let new: Info = serde_json::from_value(json!({
        "backend": "ollama", "allow_pull": true,
        "pull": {"model": "q:4b", "state": "pulling", "completed": 1, "total": 2, "error": null},
        "model_shapes": {"m1": {"layers": 32, "kv_heads": 8, "head_dim": 128}},
        "profile": {"chip": "Apple M2", "free_disk_gb": 100.0}}))
    .unwrap();
    assert_eq!(new.backend, "ollama");
    assert!(new.allow_pull);
    assert_eq!((new.pull.model.as_str(), new.pull.completed), ("q:4b", 1));
    assert_eq!(
        new.model_shapes["m1"],
        KvShape {
            layers: 32,
            kv_heads: 8,
            head_dim: 128
        }
    );
    let p = new.profile.unwrap();
    assert_eq!(
        (p.chip.as_deref(), p.free_disk_gb),
        (Some("Apple M2"), Some(100.0))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_lists_grants_and_switches_points() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("h");
    let bin = env!("CARGO_BIN_EXE_barnraise");
    let run = |args: &[&str]| {
        let o = Command::new(bin)
            .env("BARNRAISE_HOME", &home)
            .args(args)
            .output()
            .unwrap();
        (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).to_string(),
        )
    };
    assert!(run(&["init", "--name", "testpool"]).0);
    run(&["keys", "create", "bobs-key"]);
    run(&["keys", "create", "visitor"]);
    run(&[
        "invite",
        "--person",
        "bob",
        "--url",
        "https://10.0.0.5:8740",
    ]);
    assert!(run(&["keys", "link", "1", "bob"]).0);

    let (ok, listing) = run(&["points"]);
    assert!(ok && listing.contains("points are on"), "{listing}");
    assert!(
        listing.contains("bobs-key") && !listing.contains("visitor"),
        "only members' keys hold points: {listing}"
    );
    assert!(
        run(&["points", "grant", "bobs-key", "40"])
            .1
            .contains("granted")
    );
    assert!(
        run(&["points", "list"])
            .1
            .lines()
            .any(|l| l.contains("bobs-key") && l.contains("40"))
    );
    assert!(run(&["points", "grant", "bobs-key", "-100"]).0);
    assert!(
        run(&["points", "list"])
            .1
            .lines()
            .any(|l| l.contains("bobs-key") && l.contains(" 0 "))
    );
    assert!(
        !run(&["points", "grant", "visitor", "5"]).0,
        "a guest key has no points"
    );
    assert!(run(&["points", "off"]).1.contains("off"));
    assert!(run(&["points"]).1.contains("points are off"));
    assert!(run(&["points", "on"]).1.contains("on"));
    assert!(run(&["points"]).1.contains("points are on"));
}
