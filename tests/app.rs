//! `barnraise app`: HTTP tests of every action, the hardening checks, and an end-to-end run with
//! two real app processes (one starts a pool, one joins it) on free ports in 8740-8749 (never fixed ones: a demo may hold some).
#![allow(clippy::await_holding_lock)]
mod common;

use common::*;
use serde_json::{Value, json};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct AppProc {
    child: Child,
    port: u16,
    csrf: String,
    c: reqwest::Client,
    _home: tempfile::TempDir,
}

impl Drop for AppProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl AppProc {
    async fn start(port: u16) -> AppProc {
        Self::start_with(port, &[]).await
    }

    async fn start_with(port: u16, env: &[(&str, &str)]) -> AppProc {
        let home = tempfile::tempdir().unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_barnraise"))
            .args([
                "--home",
                home.path().to_str().unwrap(),
                "app",
                "--no-open",
                "--port",
            ])
            .arg(port.to_string())
            .envs(env.iter().copied())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        barnraise::tls::init();
        let c = reqwest::Client::builder().no_proxy().build().unwrap();
        let t0 = Instant::now();
        let page = loop {
            if let Ok(r) = c.get(format!("http://127.0.0.1:{port}/")).send().await
                && r.status() == 200
            {
                break r.text().await.unwrap();
            }
            assert!(t0.elapsed() < Duration::from_secs(15), "app did not start");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let csrf = page
            .split("name=\"csrf\" content=\"")
            .nth(1)
            .and_then(|r| r.split('"').next())
            .unwrap()
            .to_string();
        AppProc {
            child,
            port,
            csrf,
            c,
            _home: home,
        }
    }

    fn url(&self, p: &str) -> String {
        format!("http://127.0.0.1:{}{p}", self.port)
    }

    async fn state(&self) -> Value {
        self.c
            .get(self.url("/api/state"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    /// A well-formed action request.
    async fn act(&self, name: &str, body: Value) -> (u16, Value) {
        let r = self
            .c
            .post(self.url(&format!("/api/do/{name}")))
            .header("origin", format!("http://127.0.0.1:{}", self.port))
            .header("x-csrf-token", &self.csrf)
            .json(&body)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }

    async fn ok(&self, name: &str, body: Value) -> Value {
        let (s, v) = self.act(name, body).await;
        assert_eq!(s, 200, "{name}: {v}");
        v
    }
}

/// A free port in 8740-8749 (other demos may hold some of them).
fn free_port() -> u16 {
    (8740..=8749u16)
        .find(|p| std::net::TcpListener::bind(("127.0.0.1", *p)).is_ok())
        .expect("no free port in 8740-8749")
}

async fn until<F: AsyncFn() -> bool>(secs: u64, what: &str, f: F) {
    let t0 = Instant::now();
    while !f().await {
        assert!(
            t0.elapsed() < Duration::from_secs(secs),
            "timed out: {what}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn page_assets_and_headers() {
    let _g = serial();
    let a = AppProc::start(free_port()).await;
    for p in ["/", "/app.css", "/app.js", "/api/state"] {
        let r = a.c.get(a.url(p)).send().await.unwrap();
        assert_eq!(r.status(), 200, "{p}");
        let csp = r.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .to_string();
        assert!(csp.contains("script-src 'self'") && csp.contains("default-src 'none'"));
        assert!(!csp.contains("unsafe-inline") && !csp.contains("unsafe-eval"));
        assert_eq!(r.headers()["x-content-type-options"], "nosniff");
        assert_eq!(r.headers()["cache-control"], "no-store");
    }
    let js =
        a.c.get(a.url("/app.js"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
    assert!(
        !js.contains("innerHTML") || js.contains("// No innerHTML"),
        "page must not use innerHTML"
    );
    assert!(
        !js.replace("// No innerHTML anywhere", "")
            .contains("innerHTML")
    );
    let page =
        a.c.get(a.url("/"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
    assert!(
        !page.contains("onclick=") && !page.contains("<script>"),
        "no inline script"
    );
    assert_eq!(a.state().await["pool"], Value::Null);
}

#[tokio::test]
async fn foreign_host_and_origin_are_refused() {
    let _g = serial();
    let a = AppProc::start(free_port()).await;
    for p in ["/", "/api/state", "/app.js", "/api/backends", "/nothing"] {
        let r =
            a.c.get(a.url(p))
                .header("host", "evil.example:80")
                .send()
                .await
                .unwrap();
        assert_eq!(r.status(), 403, "rebinding Host on {p}");
    }
    // a foreign Origin on a read is refused too
    let r =
        a.c.get(a.url("/api/state"))
            .header("origin", "http://evil.example")
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 403);
    // a POST from another site: right token (it cannot read it, but suppose it did) and wrong Origin
    for origin in [
        "http://evil.example",
        "https://127.0.0.1:80",
        "null",
        "http://127.0.0.1:9999",
    ] {
        let r =
            a.c.post(a.url("/api/do/pool-create"))
                .header("origin", origin)
                .header("x-csrf-token", &a.csrf)
                .json(&json!({"name": "x", "mode": "local"}))
                .send()
                .await
                .unwrap();
        assert_eq!(r.status(), 403, "Origin {origin}");
    }
    assert_eq!(a.state().await["pool"], Value::Null, "nothing was created");
}

#[tokio::test]
async fn csrf_content_type_and_body_rules() {
    let _g = serial();
    let a = AppProc::start(free_port()).await;
    let post = |extra: Option<(&'static str, String)>, ctype: &'static str, body: String| {
        let mut rb =
            a.c.post(a.url("/api/do/pool-create"))
                .header("origin", format!("http://127.0.0.1:{}", a.port))
                .header("content-type", ctype)
                .body(body);
        if let Some((k, v)) = extra {
            rb = rb.header(k, v);
        }
        rb
    };
    let good = json!({"name": "p", "mode": "local"}).to_string();
    let tok = ("x-csrf-token", a.csrf.clone());
    // no token, wrong token
    assert_eq!(
        post(None, "application/json", good.clone())
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        post(
            Some(("x-csrf-token", "csrf_nope".into())),
            "application/json",
            good.clone()
        )
        .send()
        .await
        .unwrap()
        .status(),
        403
    );
    // the token must not be accepted in the query string or a cookie
    let r =
        a.c.post(a.url(&format!("/api/do/pool-create?csrf={}", a.csrf)))
            .header("origin", format!("http://127.0.0.1:{}", a.port))
            .header("content-type", "application/json")
            .body(good.clone())
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 403);
    // not JSON
    assert_eq!(
        post(Some(tok.clone()), "text/plain", good.clone())
            .send()
            .await
            .unwrap()
            .status(),
        415
    );
    assert_eq!(
        post(
            Some(tok.clone()),
            "application/x-www-form-urlencoded",
            "a=b".into()
        )
        .send()
        .await
        .unwrap()
        .status(),
        415
    );
    // malformed, or not an object
    assert_eq!(
        post(Some(tok.clone()), "application/json", "{nope".into())
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        post(Some(tok.clone()), "application/json", "[1]".into())
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    // too big
    let big = json!({"name": "x".repeat(40_000), "mode": "local"}).to_string();
    assert_eq!(
        post(Some(tok.clone()), "application/json", big)
            .send()
            .await
            .unwrap()
            .status(),
        413
    );
    // a state change by GET is not a thing
    let r = a.c.get(a.url("/api/do/pool-create")).send().await.unwrap();
    assert_eq!(r.status(), 405);
    // unknown action
    assert_eq!(a.act("nope", json!({})).await.0, 400);
    // none of the rejected requests created a pool
    assert_eq!(a.state().await["pool"], Value::Null);
}

#[tokio::test]
async fn every_action_endpoint() {
    let _g = serial();
    let a = AppProc::start(free_port()).await;
    let pp = free_port();
    // without a pool or an agent, actions say so
    for (act, body) in [
        ("invite", json!({})),
        ("key-create", json!({"name": "k"})),
        ("pool-stop", json!({})),
        ("pause", json!({})),
        ("resume", json!({})),
        ("leave", json!({"confirm": true})),
    ] {
        let (s, v) = a.act(act, body).await;
        assert_eq!(s, 400, "{act}");
        assert!(v["error"].is_string());
    }
    // bad pool settings
    assert_eq!(
        a.act("pool-create", json!({"name": "p", "mode": "wide-open"}))
            .await
            .0,
        400
    );
    assert_eq!(
        a.act(
            "pool-create",
            json!({"name": "p", "mode": "internet", "public_url": "http://x.example:80"})
        )
        .await
        .0,
        400
    );
    assert_eq!(
        a.act("pool-create", json!({"name": "bad name!", "mode": "local"}))
            .await
            .0,
        400
    );
    // start one
    let p = a
        .ok(
            "pool-create",
            json!({"name": "barn", "mode": "local", "port": pp}),
        )
        .await;
    assert_eq!(p["url"], format!("https://127.0.0.1:{pp}"));
    let fp = p["fingerprint"].as_str().unwrap().to_string();
    assert_eq!(fp.len(), 64);
    assert_eq!(
        a.act("pool-create", json!({"name": "again", "mode": "local"}))
            .await
            .0,
        400,
        "only one pool"
    );
    // invite
    let inv = a
        .ok("invite", json!({"own": true, "uses": 2, "minutes": 30}))
        .await;
    let code = inv["code"].as_str().unwrap();
    assert!(code.starts_with("br1_"));
    assert!(
        inv["link"]
            .as_str()
            .unwrap()
            .starts_with("barnraise://join?invite=br1_")
    );
    assert!(
        inv["qr"]["size"].as_u64().unwrap() >= 21
            && inv["qr"]["path"].as_str().unwrap().starts_with('M')
    );
    assert_eq!(a.act("invite", json!({"uses": -3})).await.0, 400);
    // inspect: pool name and fingerprint, no secret
    let seen = a.ok("join-inspect", json!({"invite": inv["link"]})).await;
    assert_eq!(seen["pool_name"], "barn");
    assert_eq!(seen["fingerprint"], fp);
    assert!(
        !seen.to_string().contains(code),
        "the invite secret is not echoed"
    );
    assert_eq!(
        a.act("join-inspect", json!({"invite": "br1_garbage"}))
            .await
            .0,
        400
    );
    assert_eq!(
        a.act("join-inspect", json!({"invite": "hello"})).await.0,
        400
    );
    // keys: shown once
    let k = a.ok("key-create", json!({"name": "dev", "daily_tokens": 1000, "daily_requests": 10, "max_concurrent": 2, "keep_local": true})).await;
    let secret = k["key"].as_str().unwrap().to_string();
    assert!(secret.starts_with("br-"));
    assert_eq!(
        a.act("key-create", json!({"name": "bad name"})).await.0,
        400
    );
    let st = a.state().await;
    assert!(
        !st.to_string().contains(&secret),
        "state never carries a key secret"
    );
    let keys = st["pool"]["keys"].as_array().unwrap();
    let dev = keys.iter().find(|k| k["name"] == "dev").expect("key dev");
    assert_eq!(dev["keep_local"], true);
    assert_eq!(dev["daily_tokens"], 1000);
    assert_eq!(a.ok("key-revoke", json!({"name": "dev"})).await["ok"], true);
    assert_eq!(
        a.ok("key-revoke", json!({"name": "dev"})).await["ok"],
        false
    );
    assert_eq!(
        a.ok("member-remove", json!({"name": "ghost"})).await["ok"],
        false
    );
    // join validation (the real join is in the end-to-end test)
    let fb = FakeBackend::new("x", BackendOpts::default()).await;
    let join = |extra: Value| {
        let mut b = json!({"invite": code, "backend": fb.url(), "models": ["m1"], "name": "m"});
        for (k, v) in extra.as_object().unwrap() {
            b[k] = v.clone();
        }
        b
    };
    for bad in [
        json!({"backend": "http://192.168.1.5:11434"}),
        json!({"backend": "https://127.0.0.1:1"}),
        json!({"models": []}),
        json!({"schedule": "late"}),
        json!({"max_concurrent": -1}),
        json!({"idle_minutes": 99999}),
    ] {
        assert_eq!(a.act("join", join(bad)).await.0, 400);
    }
    assert!(
        a.state().await["agent"].is_null(),
        "no bad join left an agent behind"
    );
    // backend scan: loopback only
    let r =
        a.c.get(a.url(&format!("/api/backends?url={}", fb.url())))
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 200);
    let b: Value = r.json().await.unwrap();
    assert_eq!(b[0]["models"], json!(["m1"]));
    let r =
        a.c.get(a.url("/api/backends?url=http://10.0.0.5:11434"))
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 400);
    // stop
    assert_eq!(a.ok("pool-stop", json!({})).await["ok"], true);
    assert!(a.state().await["pool"].is_null());
    // the pool and its keys come back when started again in the same home
    a.ok(
        "pool-create",
        json!({"name": "barn", "mode": "local", "port": pp}),
    )
    .await;
    assert!(
        a.state().await["pool"]["keys"]
            .to_string()
            .contains("\"dev\"")
    );
}

#[tokio::test]
async fn two_apps_start_join_and_serve() {
    let _g = serial();
    let mut fb = FakeBackend::new("m", BackendOpts::default()).await;
    let a = AppProc::start(free_port()).await;
    let b = AppProc::start(free_port()).await;
    let pp = free_port();
    let p = a
        .ok(
            "pool-create",
            json!({"name": "barn", "mode": "local", "port": pp}),
        )
        .await;
    let fp = p["fingerprint"].as_str().unwrap().to_string();
    let key = a.ok("key-create", json!({"name": "me"})).await["key"]
        .as_str()
        .unwrap()
        .to_string();
    let code = a
        .ok("invite", json!({"own": false, "uses": 1, "minutes": 10}))
        .await["code"]
        .as_str()
        .unwrap()
        .to_string();

    let seen = b.ok("join-inspect", json!({"invite": code})).await;
    assert_eq!(seen["fingerprint"], fp);
    let backends: Value =
        b.c.get(b.url(&format!("/api/backends?url={}", fb.url())))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert_eq!(backends[0]["models"], json!(["m1"]));
    b.ok(
        "join",
        json!({"invite": code, "name": "laptop-b", "backend": fb.url(), "models": ["m1"],
        "max_concurrent": 2, "connection": "tunnel"}),
    )
    .await;

    until(20, "member serving", async || {
        b.state().await["agent"]["status"] == "SERVING"
    })
    .await;
    until(20, "pool sees member", async || {
        a.state().await["pool"]["members"][0]["accepting"] == true
    })
    .await;

    // a request through the pool, pinned to its certificate
    let c = barnraise::tls::pinned_reqwest(&fp, 3.0, 10.0).unwrap();
    let r = c
        .post(format!("https://127.0.0.1:{pp}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&chat())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-barnraise-member"], "laptop-b");
    assert_eq!(fb.requests(), 1);
    until(5, "served counters", async || {
        b.state().await["agent"]["served_requests"] == 1
    })
    .await;
    let st = a.state().await;
    assert_eq!(st["pool"]["members"][0]["served"]["requests"], 1);
    assert_eq!(
        st["pool"]["stats"][0]["requests"], 1,
        "the Stats section has the ledger counters"
    );
    assert_eq!(st["pool"]["stats"][0]["name"], "laptop-b");
    let me = st["pool"]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["name"] == "me")
        .unwrap();
    assert_eq!(me["requests_today"], 1);

    // the same invite does not work twice
    let (s, _) = b
        .act(
            "join",
            json!({"invite": code, "backend": fb.url(), "models": ["m1"]}),
        )
        .await;
    assert_eq!(s, 400, "already sharing");

    // pause stops serving and the pool says so; resume brings it back
    b.ok("pause", json!({})).await;
    assert_eq!(b.state().await["agent"]["status"], "PAUSED");
    until(10, "pool sees pause", async || {
        a.state().await["pool"]["members"][0]["accepting"] == false
    })
    .await;
    // nobody accepts: the job waits in the queue (up to a minute), so a short client gives up
    let short = barnraise::tls::pinned_reqwest(&fp, 3.0, 2.0).unwrap();
    let r = short
        .post(format!("https://127.0.0.1:{pp}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&chat())
        .send()
        .await;
    assert!(
        r.is_err() || r.unwrap().status() == 503,
        "a paused machine serves nothing"
    );
    assert_eq!(
        fb.requests(),
        1,
        "the paused machine's backend saw no second request"
    );
    b.ok("resume", json!({})).await;
    until(10, "serving again", async || {
        b.state().await["agent"]["status"] == "SERVING"
    })
    .await;

    // leaving needs the confirmation flag, then the pool drops the member
    assert_eq!(b.act("leave", json!({})).await.0, 400);
    b.ok("leave", json!({"confirm": true})).await;
    assert!(b.state().await["agent"].is_null());
    until(10, "pool drops member", async || {
        a.state().await["pool"]["members"][0]["accepting"] != true
    })
    .await;

    // the backend going away shows as OFFLINE, not SERVING
    fb.close().await;
}

#[tokio::test]
async fn idle_waiting_and_offline_states() {
    let _g = serial();
    let mut fb = FakeBackend::new("m", BackendOpts::default()).await;
    let a = AppProc::start(free_port()).await;
    let pp = free_port();
    a.ok(
        "pool-create",
        json!({"name": "barn", "mode": "local", "port": pp}),
    )
    .await;
    let code = a.ok("invite", json!({"own": true})).await["code"]
        .as_str()
        .unwrap()
        .to_string();
    // a window that is closed right now: one minute that is not this one
    let now = chrono::Local::now();
    let from = (now + chrono::Duration::hours(2))
        .format("%H:%M")
        .to_string();
    let to = (now + chrono::Duration::hours(3))
        .format("%H:%M")
        .to_string();
    a.ok("join", json!({"invite": code, "name": "me", "backend": fb.url(), "models": ["m1"], "schedule": format!("{from}-{to}")})).await;
    until(20, "idle-waiting", async || {
        a.state().await["agent"]["status"] == "IDLE-WAITING"
    })
    .await;
    assert!(
        a.state().await["agent"]["reason"]
            .as_str()
            .unwrap()
            .contains("schedule")
    );
    a.ok("leave", json!({"confirm": true})).await;
    let code = a.ok("invite", json!({"own": true})).await["code"]
        .as_str()
        .unwrap()
        .to_string();
    a.ok(
        "join",
        json!({"invite": code, "name": "me", "backend": fb.url(), "models": ["m1"]}),
    )
    .await;
    until(20, "serving", async || {
        a.state().await["agent"]["status"] == "SERVING"
    })
    .await;
    fb.close().await;
    until(20, "offline", async || {
        a.state().await["agent"]["status"] == "OFFLINE"
    })
    .await;
    assert!(
        a.state().await["agent"]["reason"]
            .as_str()
            .unwrap()
            .contains("backend")
    );
}

#[tokio::test]
async fn pool_tab_works_in_every_role() {
    let _g = serial();
    let fb = FakeBackend::new("m", BackendOpts::default()).await;
    let a = AppProc::start(free_port()).await;
    let b = AppProc::start(free_port()).await;
    let pv = |p: &AppProc| {
        let c = p.c.clone();
        let u = p.url("/api/poolview");
        async move {
            c.get(u)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    // neither: a clear role, no data
    let v = pv(&b).await;
    assert_eq!(v["role"], "none");
    assert!(v.get("pool").is_none() && v.get("overview").is_none());
    // the endpoint is guarded like the rest
    let r =
        a.c.get(a.url("/api/poolview"))
            .header("host", "evil.example:80")
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 403);

    // owner: the full view with keys and usage per key
    let pp = free_port();
    let p = a
        .ok(
            "pool-create",
            json!({"name": "barn", "mode": "local", "port": pp}),
        )
        .await;
    let fp = p["fingerprint"].as_str().unwrap().to_string();
    let secret = a
        .ok("key-create", json!({"name": "private-key-name"}))
        .await["key"]
        .as_str()
        .unwrap()
        .to_string();
    let v = pv(&a).await;
    assert_eq!(v["role"], "owner");
    assert!(v["pool"]["keys"].to_string().contains("private-key-name"));
    assert!(v["pool"]["members"].is_array() && v["pool"]["queue"].is_object());

    // member: read-only, fetched from the pool over mutual TLS
    let code = a.ok("invite", json!({"own": false})).await["code"]
        .as_str()
        .unwrap()
        .to_string();
    b.ok(
        "join",
        json!({"invite": code, "name": "laptop-b", "backend": fb.url(), "models": ["m1"]}),
    )
    .await;
    until(20, "member sees the pool", async || {
        pv(&b).await["overview"]["machines"][0]["accepting"] == true
    })
    .await;
    let c = barnraise::tls::pinned_reqwest(&fp, 3.0, 10.0).unwrap();
    let r = c
        .post(format!("https://127.0.0.1:{pp}/v1/chat/completions"))
        .bearer_auth(&secret)
        .json(&chat())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    until(10, "member sees today's totals", async || {
        pv(&b).await["overview"]["today"]["requests"] == 1
    })
    .await;
    let v = pv(&b).await;
    assert_eq!(v["role"], "member");
    assert_eq!(v["you"], "laptop-b");
    let o = &v["overview"];
    assert_eq!(o["pool"], "barn");
    assert_eq!(o["machines"][0]["name"], "laptop-b");
    assert_eq!(o["models"], json!(["m1"]));
    assert_eq!(o["mine"]["requests"], 1);
    assert_eq!(o["activity"][0]["machine"], "laptop-b");
    // nothing owner-only leaks: no key names, no per-key usage, no key list, no secrets
    let text = v.to_string();
    assert!(
        !text.contains("private-key-name") && !text.contains(&secret),
        "{text}"
    );
    assert!(v["overview"].get("keys").is_none() && !text.contains("tokens_total"));
    // the pool refuses the overview without the member's certificate and token
    let r = c
        .get(format!("https://127.0.0.1:{pp}/pool/overview"))
        .bearer_auth("x")
        .header("x-barnraise-member", "laptop-b")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    drop(fb);
}

impl AppProc {
    /// POST /api/ask; the SSE text and the status.
    async fn ask(&self, body: Value) -> (u16, String) {
        let r = self
            .c
            .post(self.url("/api/ask"))
            .header("origin", format!("http://127.0.0.1:{}", self.port))
            .header("x-csrf-token", &self.csrf)
            .json(&body)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }
}

fn summary_of(sse: &str) -> Value {
    let block = sse
        .split("event: barnraise\ndata: ")
        .nth(1)
        .expect("a summary event");
    serde_json::from_str(block.lines().next().unwrap()).unwrap()
}

#[tokio::test]
async fn ask_streams_an_answer_with_who_and_how_many_tokens() {
    let _g = serial();
    let fb = FakeBackend::new("m", BackendOpts::default()).await;
    let a = AppProc::start(free_port()).await;
    let b = AppProc::start(free_port()).await;
    let q = |text: &str| json!({"model": "m1", "messages": [{"role": "user", "content": text}]});
    // nothing to ask yet
    assert_eq!(a.ask(q("hi")).await.0, 400);
    assert_eq!(a.state().await["ask"]["role"], "none");

    let pp = free_port();
    a.ok(
        "pool-create",
        json!({"name": "barn", "mode": "local", "port": pp}),
    )
    .await;
    assert_eq!(a.state().await["ask"]["role"], "owner");
    assert_eq!(a.state().await["ask"]["needs_key"], false);
    // the app made its own key, and it is in the key list as "app"
    let keys = a.state().await["pool"]["keys"].clone();
    assert_eq!(keys[0]["name"], "app");
    // a member machine to answer
    let code = a.ok("invite", json!({"own": false})).await["code"]
        .as_str()
        .unwrap()
        .to_string();
    b.ok(
        "join",
        json!({"invite": code, "name": "laptop-b", "backend": fb.url(), "models": ["m1"]}),
    )
    .await;
    until(20, "machine ready", async || {
        a.c.get(a.url("/api/models"))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["models"]
            == json!(["m1"])
    })
    .await;

    // owner asks: streamed text, then who answered and the tokens
    let (s, sse) = a.ask(q("hello")).await;
    assert_eq!(s, 200, "{sse}");
    assert!(sse.contains("hello "), "{sse}");
    let m = summary_of(&sse);
    assert_eq!(m["member"], "laptop-b");
    assert_eq!(
        (m["prompt_tokens"].as_i64(), m["completion_tokens"].as_i64()),
        (Some(7), Some(4))
    );
    assert!(m["ms"].as_i64().unwrap() >= 0);
    assert!(
        m["why"].as_str().unwrap().contains("only free machine"),
        "the answer says why this machine: {m}"
    );
    until(10, "running total", async || {
        a.state().await["ask"]["tokens_today"] == 11
    })
    .await;
    assert!(!sse.contains("br-"), "no key in the stream");

    // revoke the app key by accident: the next question still works (a fresh key is made)
    a.ok("key-revoke", json!({"name": "app"})).await;
    let (s, sse) = a.ask(q("again")).await;
    assert_eq!(s, 200, "{sse}");
    assert!(sse.contains("hello "));

    // bad bodies and bad gates
    assert_eq!(a.ask(json!({"model": "m1", "messages": []})).await.0, 400);
    assert_eq!(
        a.ask(json!({"model": "m1", "messages": [{"role": "root", "content": "x"}]}))
            .await
            .0,
        400
    );
    assert_eq!(
        a.ask(json!({"messages": [{"role": "user", "content": "x"}]}))
            .await
            .0,
        400
    );
    let url = a.url("/api/ask");
    let origin = format!("http://127.0.0.1:{}", a.port);
    let post = |o: &str, tok: &str, ct: &str| {
        a.c.post(&url)
            .header("origin", o.to_string())
            .header("x-csrf-token", tok.to_string())
            .header("content-type", ct.to_string())
            .body(q("x").to_string())
    };
    assert_eq!(
        post(&origin, "csrf_nope", "application/json")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        post("http://evil.example", &a.csrf, "application/json")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        post(&origin, &a.csrf, "text/plain")
            .send()
            .await
            .unwrap()
            .status(),
        415
    );
    let big = json!({"model": "m1", "messages": [{"role": "user", "content": "x".repeat(70_000)}]});
    assert_eq!(a.ask(big).await.0, 413);
    assert_eq!(
        a.c.get(a.url("/api/models"))
            .header("host", "evil.example:80")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        a.c.get(a.url("/api/ask")).send().await.unwrap().status(),
        405
    );

    // a member needs the owner's key, pasted once
    assert_eq!(b.ask(q("hi")).await.0, 400);
    assert_eq!(b.state().await["ask"]["needs_key"], true);
    assert_eq!(b.act("ask-key", json!({"key": "nope"})).await.0, 400);
    let key = a.ok("key-create", json!({"name": "friend"})).await["key"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        a.act("ask-key", json!({"key": key})).await.0,
        400,
        "the owner does not need one"
    );
    b.ok("ask-key", json!({"key": key})).await;
    assert_eq!(b.state().await["ask"]["needs_key"], false);
    let models: Value =
        b.c.get(b.url("/api/models"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert_eq!(models["models"], json!(["m1"]));
    let (s, sse) = b.ask(q("from the member")).await;
    assert_eq!(s, 200, "{sse}");
    assert_eq!(summary_of(&sse)["member"], "laptop-b");
    until(5, "member's own total", async || {
        b.state().await["ask"]["tokens_today"] == 11
    })
    .await;
    assert!(
        !b.state().await.to_string().contains(&key),
        "the key is never in the state"
    );
    // the pool counted it against the friend's key
    let keys = a.state().await["pool"]["keys"].clone();
    let friend = keys
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["name"] == "friend")
        .unwrap()
        .clone();
    assert_eq!(friend["requests_today"], 1);
    // a wrong key is reported, not hidden
    b.ok("ask-key", json!({"key": "br-not-a-real-key-at-all"}))
        .await;
    let (s, body) = b.ask(q("x")).await;
    assert_eq!(s, 401, "{body}");
    drop(fb);
}

#[tokio::test]
async fn activity_feed_counts_and_is_capped_without_any_text() {
    let _g = serial();
    let fb = FakeBackend::new("m", BackendOpts::default()).await;
    let a = AppProc::start(free_port()).await;
    let b = AppProc::start(free_port()).await;
    let pp = free_port();
    a.ok(
        "pool-create",
        json!({"name": "barn", "mode": "local", "port": pp}),
    )
    .await;
    let code = a.ok("invite", json!({"own": false})).await["code"]
        .as_str()
        .unwrap()
        .to_string();
    b.ok(
        "join",
        json!({"invite": code, "name": "laptop-b", "backend": fb.url(), "models": ["m1"]}),
    )
    .await;
    until(20, "machine ready", async || {
        a.state().await["pool"]["members"][0]["accepting"] == true
    })
    .await;
    let q = |t: &str| json!({"model": "m1", "messages": [{"role": "user", "content": t}]});
    assert!(
        a.state().await["pool"]["activity"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    for i in 0..3 {
        assert_eq!(
            a.ask(q(&format!("the secret prompt number {i}"))).await.0,
            200
        );
    }
    until(10, "feed", async || {
        a.state().await["pool"]["activity"]
            .as_array()
            .unwrap()
            .len()
            == 3
    })
    .await;
    let st = a.state().await;
    let feed = st["pool"]["activity"].as_array().unwrap();
    assert_eq!(
        (
            feed[0]["key"].as_str(),
            feed[0]["machine"].as_str(),
            feed[0]["tokens"].as_i64()
        ),
        (Some("app"), Some("laptop-b"), Some(11))
    );
    assert!(
        feed[0]["id"].as_u64() > feed[1]["id"].as_u64(),
        "newest first"
    );
    assert!(feed[0]["ms"].as_i64().unwrap() >= 0 && feed[0]["ts"].as_f64().unwrap() > 1.0e9);
    assert!(
        !st.to_string().contains("secret prompt"),
        "no prompt text anywhere in the state"
    );
    // the machine's own feed and big number
    until(10, "machine counters", async || {
        b.state().await["agent"]["served_tokens"] == 33
    })
    .await;
    let ag = b.state().await["agent"].clone();
    assert_eq!(ag["served_requests"], 3);
    assert_eq!(ag["activity"].as_array().unwrap().len(), 3);
    assert_eq!(ag["activity"][0]["tokens"], 11);
    assert!(
        !ag.to_string().contains("secret prompt") && !ag.to_string().contains("\"app\""),
        "no key name or text on a machine"
    );
    // a member's pool view has machine and counts, never a key name
    let pv: Value =
        b.c.get(b.url("/api/poolview"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert_eq!(pv["overview"]["activity"][0]["machine"], "laptop-b");
    assert!(pv["overview"]["activity"][0].get("key").is_none());
    assert_eq!(pv["overview"]["today"]["tokens"], 33);
    // only the last 50 are kept
    for _ in 0..52 {
        assert_eq!(a.ask(q("x")).await.0, 200);
    }
    until(10, "capped", async || {
        a.state().await["pool"]["activity"]
            .as_array()
            .unwrap()
            .len()
            == 50
    })
    .await;
    assert_eq!(
        b.state().await["agent"]["activity"]
            .as_array()
            .unwrap()
            .len(),
        50
    );
    drop(fb);
}

/// Owner makes a short code; the member fetches the invite with it and joins.
async fn code_pair(ttl: Option<&str>) -> (AppProc, AppProc, FakeBackend, String, String) {
    let fb = FakeBackend::new("m", BackendOpts::default()).await;
    let env: Vec<(&str, &str)> = ttl
        .map(|t| ("BARNRAISE_JOIN_TTL_SECS", t))
        .into_iter()
        .collect();
    let a = AppProc::start_with(free_port(), &env).await;
    let b = AppProc::start(free_port()).await;
    let pp = free_port();
    a.ok(
        "pool-create",
        json!({"name": "barn", "mode": "local", "port": pp}),
    )
    .await;
    let r = a
        .ok("join-code-create", json!({"own": true, "want": ["m1"]}))
        .await;
    let code = r["code"].as_str().unwrap().to_string();
    (a, b, fb, code, format!("https://127.0.0.1:{pp}"))
}

#[tokio::test]
async fn short_code_joins_once_and_the_invite_secret_stays_server_side() {
    let _g = serial();
    let (a, b, fb, code, url) = code_pair(None).await;
    assert_eq!(code.len(), 14);
    let seen = b
        .ok(
            "join-lookup",
            json!({"code": code.to_lowercase(), "url": url}),
        )
        .await;
    assert_eq!(seen["pool_name"], "barn");
    assert_eq!(seen["want"], json!(["m1"]));
    assert_eq!(seen["words"].as_str().unwrap().split(' ').count(), 4);
    assert!(
        !seen.to_string().contains("br1_"),
        "no invite secret in the page"
    );
    // the same code a second time: used up
    assert_eq!(
        b.act("join-lookup", json!({"code": code, "url": url}))
            .await
            .0,
        400
    );
    // join with no invite text uses the stored one
    b.ok(
        "join",
        json!({"invite": "", "name": "laptop-b", "backend": fb.url(), "models": ["m1"]}),
    )
    .await;
    until(20, "member serving", async || {
        b.state().await["agent"]["status"] == "SERVING"
    })
    .await;
    until(20, "pool sees member", async || {
        a.state().await["pool"]["members"][0]["accepting"] == true
    })
    .await;
}

#[tokio::test]
async fn short_code_expires() {
    let _g = serial();
    let (_a, b, _fb, code, url) = code_pair(Some("1")).await;
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert_eq!(
        b.act("join-lookup", json!({"code": code, "url": url}))
            .await
            .0,
        400
    );
}

#[tokio::test]
async fn wrong_codes_lock_the_pool_out_and_burn_the_real_code() {
    let _g = serial();
    let (_a, b, _fb, code, url) = code_pair(None).await;
    assert_eq!(
        b.act("join-lookup", json!({"code": "AAAA-AAAA-AAAA", "url": url}))
            .await
            .0,
        400
    );
    assert_eq!(
        b.act("join-lookup", json!({"code": "short", "url": url}))
            .await
            .0,
        400
    );
    assert_eq!(
        b.act("join-lookup", json!({"code": code, "url": "http://x"}))
            .await
            .0,
        400
    );
    // keep guessing: the pool's guard or the global limit shuts the door
    for i in 0..40 {
        let g = format!("AAAA-AAAA-{i:04}")
            .replace('0', "B")
            .replace('1', "C");
        let _ = b.act("join-lookup", json!({"code": g, "url": url})).await;
    }
    let (s, _) = b
        .act("join-lookup", json!({"code": code, "url": url}))
        .await;
    assert_eq!(
        s, 400,
        "the real code no longer opens the door after a brute-force run"
    );
}

#[tokio::test]
async fn new_endpoints_keep_csrf_and_origin_rules() {
    let _g = serial();
    let a = AppProc::start(free_port()).await;
    for act in ["join-code-create", "join-lookup", "sharing"] {
        let r =
            a.c.post(a.url(&format!("/api/do/{act}")))
                .header("origin", format!("http://127.0.0.1:{}", a.port))
                .json(&json!({}))
                .send()
                .await
                .unwrap();
        assert_eq!(r.status(), 403, "{act}: no csrf token");
        let r =
            a.c.post(a.url(&format!("/api/do/{act}")))
                .header("origin", "http://evil.example")
                .header("x-csrf-token", &a.csrf)
                .json(&json!({}))
                .send()
                .await
                .unwrap();
        assert_eq!(r.status(), 403, "{act}: foreign origin");
    }
    assert_eq!(
        a.act("join-code-create", json!({})).await.0,
        400,
        "needs a pool"
    );
}

#[tokio::test]
async fn a_join_that_says_nothing_about_downloads_allows_them() {
    let _g = serial();
    let fb = FakeBackend::new("m", BackendOpts::default()).await;
    let a = AppProc::start(free_port()).await;
    a.ok(
        "pool-create",
        json!({"name": "barn", "mode": "local", "port": free_port()}),
    )
    .await;
    let b = AppProc::start(free_port()).await;
    let code = a.ok("invite", json!({"own": false})).await["code"]
        .as_str()
        .unwrap()
        .to_string();
    b.ok(
        "join",
        json!({"invite": code, "name": "plain", "backend": fb.url(), "models": ["m1"]}),
    )
    .await;
    assert_eq!(b.state().await["agent"]["allow_pull"], true);
}

#[tokio::test]
async fn my_machine_shows_exactly_what_it_tells_the_pool_and_the_owner_can_say_no() {
    let _g = serial();
    let fb = FakeBackend::new("m", BackendOpts::default()).await;
    let a = AppProc::start(free_port()).await;
    let pp = free_port();
    a.ok(
        "pool-create",
        json!({"name": "barn", "mode": "local", "port": pp}),
    )
    .await;
    for (share, name) in [(true, "sharer"), (false, "private")] {
        let b = AppProc::start(free_port()).await;
        let code = a.ok("invite", json!({"own": false})).await["code"]
            .as_str()
            .unwrap()
            .to_string();
        b.ok(
            "join",
            json!({"invite": code, "name": name, "backend": fb.url(), "models": ["m1"],
                   "share_profile": share, "share": {"chip": false, "disk": false},
                   "allow_pull": share}),
        )
        .await;
        let ag = b.state().await["agent"].clone();
        assert_eq!(ag["profile_shared"], share);
        assert_eq!(
            ag["allow_pull"], share,
            "the join switch is what My machine shows"
        );
        // the seven switches are listed, and the two turned off stay off
        assert_eq!(
            ag["share"],
            json!({"cores": true, "chip": false, "memory": true, "free_memory": true,
                   "gpu": true, "power": true, "disk": false})
        );
        if share {
            assert!(ag["profile"]["cpu_cores"].as_i64().unwrap() >= 1, "{ag}");
            assert!(ag["profile"]["chip"].is_null() && ag["profile"]["free_disk_gb"].is_null());
        } else {
            assert!(ag["profile"].is_null());
        }
        until(20, "member serving", async || {
            b.state().await["agent"]["status"] == "SERVING"
        })
        .await;
        until(20, "pool sees it", async || {
            a.state().await["pool"]["stats"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["name"] == name && m["up"] == true)
        })
        .await;
        // the pool only ever knows what was shared
        let stat = a.state().await["pool"]["stats"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == name)
            .unwrap()
            .clone();
        assert_eq!(stat["hardware"].is_null(), !share, "{stat}");
    }
}

#[tokio::test]
async fn the_owner_state_has_a_pod_card_and_no_suggestion_at_rest() {
    let _g = serial();
    let fb = FakeBackend::new("m", BackendOpts::default()).await;
    let a = AppProc::start(free_port()).await;
    a.ok(
        "pool-create",
        json!({"name": "barn", "mode": "local", "port": free_port()}),
    )
    .await;
    let mut members = vec![];
    for name in ["east", "west"] {
        let b = AppProc::start(free_port()).await;
        let code = a.ok("invite", json!({"own": false})).await["code"]
            .as_str()
            .unwrap()
            .to_string();
        b.ok(
            "join",
            json!({"invite": code, "name": name, "backend": fb.url(), "models": ["m1"]}),
        )
        .await;
        members.push(b);
    }
    until(30, "the card lists both machines", async || {
        a.state().await["pool"]["pod"]["models"]
            .as_array()
            .is_some_and(|m| m.iter().any(|m| m["name"] == "m1" && m["machines"] == 2))
    })
    .await;
    let pod = a.state().await["pool"]["pod"].clone();
    assert_eq!(pod["machines"], 2, "{pod}");
    assert!(pod["total_mem_gb"].as_f64().unwrap() > 0.0, "{pod}");
    assert_eq!(pod["suggestions"], json!([]));
    assert_eq!(pod["loading"], json!([]));
    assert!(
        pod["address"].as_str().unwrap().starts_with("http"),
        "{pod}"
    );
}

#[tokio::test]
async fn pod_actions_keep_csrf_and_origin_rules_and_a_stale_card_gets_a_plain_message() {
    let _g = serial();
    let a = AppProc::start(free_port()).await;
    a.ok(
        "pool-create",
        json!({"name": "barn", "mode": "local", "port": free_port()}),
    )
    .await;
    for act in ["pod-load", "pod-hide", "pod-stop"] {
        let r =
            a.c.post(a.url(&format!("/api/do/{act}")))
                .header("origin", format!("http://127.0.0.1:{}", a.port))
                .json(&json!({}))
                .send()
                .await
                .unwrap();
        assert_eq!(r.status(), 403, "{act}: no csrf token");
        let r =
            a.c.post(a.url(&format!("/api/do/{act}")))
                .header("origin", "http://evil.example")
                .header("x-csrf-token", &a.csrf)
                .json(&json!({}))
                .send()
                .await
                .unwrap();
        assert_eq!(r.status(), 403, "{act}: foreign origin");
    }
    for act in ["pod-load", "pod-hide"] {
        let (s, v) = a.act(act, json!({"id": "0000000000000000"})).await;
        assert_eq!(s, 400, "{act}");
        assert!(v["error"].as_str().unwrap().contains("out of date"), "{v}");
    }
    let (s, v) = a.act("pod-stop", json!({"machine": "nobody"})).await;
    assert_eq!(s, 400);
    assert!(
        v["error"].as_str().unwrap().contains("left the pool"),
        "{v}"
    );
}

#[tokio::test]
async fn my_machine_switches_flip_and_are_kept_in_the_config() {
    let _g = serial();
    let fb = FakeBackend::new("m", BackendOpts::default()).await;
    let a = AppProc::start(free_port()).await;
    a.ok(
        "pool-create",
        json!({"name": "barn", "mode": "local", "port": free_port()}),
    )
    .await;
    let b = AppProc::start(free_port()).await;
    let code = a.ok("invite", json!({"own": false})).await["code"]
        .as_str()
        .unwrap()
        .to_string();
    // a machine that joined with downloads off and everything shared
    b.ok(
        "join",
        json!({"invite": code, "name": "flip", "backend": fb.url(), "models": ["m1"],
               "allow_pull": false}),
    )
    .await;
    assert_eq!(b.state().await["agent"]["allow_pull"], false);
    // it can opt in later, and switch single facts off
    b.ok(
        "sharing",
        json!({"allow_pull": true, "share": {"chip": false, "power": false}}),
    )
    .await;
    let ag = b.state().await["agent"].clone();
    assert_eq!(ag["allow_pull"], true);
    assert_eq!(
        ag["share"],
        json!({"cores": true, "chip": false, "memory": true, "free_memory": true,
               "gpu": true, "power": false, "disk": true})
    );
    assert!(ag["profile"]["chip"].is_null() && ag["profile"]["cpu_cores"].as_i64().unwrap() >= 1);
    let saved: Value =
        serde_json::from_slice(&std::fs::read(b._home.path().join("agent.json")).unwrap()).unwrap();
    assert_eq!(
        (saved["allow_pull"].clone(), saved["share"]["chip"].clone()),
        (json!(true), json!(false))
    );
    // the master switch hides everything and brings it back
    b.ok("sharing", json!({"share_profile": false})).await;
    let ag = b.state().await["agent"].clone();
    assert!(ag["profile"].is_null() && ag["profile_shared"] == false);
    b.ok("sharing", json!({"share_profile": true})).await;
    assert_eq!(b.state().await["agent"]["profile_shared"], true);
    // nothing to change without a pool
    let lone = AppProc::start(free_port()).await;
    assert_eq!(
        lone.act("sharing", json!({"allow_pull": true})).await.0,
        400
    );
}

#[tokio::test]
async fn the_owner_links_a_guest_key_to_a_member_and_the_keys_table_says_so() {
    let _g = serial();
    let a = AppProc::start(free_port()).await;
    a.ok(
        "pool-create",
        json!({"name": "barn", "mode": "local", "port": free_port()}),
    )
    .await;
    // an invite naming a member makes that member; a key starts as a guest key
    a.ok("invite", json!({"person": "bob"})).await;
    a.ok("key-create", json!({"name": "bobs"})).await;
    let key_id = async |a: &AppProc| {
        let st = a.state().await;
        let k = st["pool"]["keys"].as_array().unwrap().iter().cloned();
        let k = k.into_iter().find(|k| k["name"] == "bobs").unwrap();
        (k["id"].as_i64().unwrap(), k["linked_to"].clone())
    };
    let (id, linked) = key_id(&a).await;
    assert_eq!(linked, Value::Null, "a new key is a guest key");
    let people = a.state().await["pool"]["people"].clone();
    assert!(
        people
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "bob")
    );

    a.ok("key-link", json!({"key_id": id, "person": "bob"}))
        .await;
    assert_eq!(key_id(&a).await.1, "bob");
    assert_eq!(
        a.act("key-link", json!({"key_id": id, "person": "bob"}))
            .await
            .0,
        400,
        "a second link is refused"
    );
    assert_eq!(
        a.act("key-link", json!({"key_id": id, "person": "nobody"}))
            .await
            .0,
        400
    );
    a.ok("key-unlink", json!({"key_id": id})).await;
    assert_eq!(key_id(&a).await.1, Value::Null);

    // two members who are one person, merged
    a.ok("invite", json!({"person": "bob-phone"})).await;
    a.ok("person-merge", json!({"from": "bob-phone", "to": "bob"}))
        .await;
    let people = a.state().await["pool"]["people"].clone();
    assert!(
        !people
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "bob-phone")
    );
}

#[tokio::test]
async fn the_owner_creates_a_key_for_a_person_and_sees_the_secret_once() {
    let _g = serial();
    let a = AppProc::start(free_port()).await;
    a.ok(
        "pool-create",
        json!({"name": "barn", "mode": "local", "port": free_port()}),
    )
    .await;
    a.ok("invite", json!({"person": "cleo"})).await;
    let made = a.ok("key-create-for", json!({"person": "cleo"})).await;
    let secret = made["key"].as_str().unwrap().to_string();
    assert!(secret.starts_with("br-"), "{made}");
    let st = a.state().await;
    let k = st["pool"]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["linked_to"] == "cleo")
        .unwrap()
        .clone();
    assert!(
        k.to_string().contains("\"points\":{"),
        "the new key is a member's key"
    );
    assert!(!st.to_string().contains(&secret), "only the hash is kept");
    let (status, body) = a.act("key-create-for", json!({"person": "cleo"})).await;
    assert_eq!(status, 400, "a person has one key");
    assert!(
        body.to_string().contains("cleo already has a key") && !body.to_string().contains("UNIQUE"),
        "a plain sentence, not the SQL error: {body}"
    );
    assert_eq!(
        a.act("key-create-for", json!({"person": "nobody"})).await.0,
        400
    );
    // a key that already has the name the new one would get
    a.ok("invite", json!({"person": "dora"})).await;
    a.ok("key-create", json!({"name": "dora-key"})).await;
    let (status, body) = a.act("key-create-for", json!({"person": "dora"})).await;
    assert_eq!(status, 400);
    assert!(
        body.to_string().contains("already exists") && !body.to_string().contains("UNIQUE"),
        "{body}"
    );
}

#[tokio::test]
async fn the_owner_grants_points_and_turns_them_off_and_the_keys_table_shows_them() {
    let _g = serial();
    let a = AppProc::start(free_port()).await;
    a.ok(
        "pool-create",
        json!({"name": "barn", "mode": "local", "port": free_port()}),
    )
    .await;
    a.ok("invite", json!({"person": "bob"})).await;
    a.ok("key-create", json!({"name": "bobs"})).await;
    a.ok("key-create", json!({"name": "visitor"})).await;
    let key = async |a: &AppProc, name: &str| {
        let st = a.state().await;
        let keys = st["pool"]["keys"].as_array().unwrap().clone();
        keys.into_iter().find(|k| k["name"] == name).unwrap()
    };
    let (bobs, visitor) = (
        key(&a, "bobs").await["id"].clone(),
        key(&a, "visitor").await["id"].clone(),
    );
    a.ok("key-link", json!({"key_id": bobs, "person": "bob"}))
        .await;

    // a guest key holds no points, and says so; a member's key starts at zero
    assert_eq!(key(&a, "visitor").await["points"], Value::Null);
    assert_eq!(key(&a, "bobs").await["points"]["balance"], 0);
    assert_eq!(a.state().await["pool"]["points"]["enabled"], true);

    a.ok(
        "points-grant",
        json!({"key_id": bobs, "points": 50, "note": "thanks"}),
    )
    .await;
    assert_eq!(key(&a, "bobs").await["points"]["balance"], 50);
    let expires = key(&a, "bobs").await["points"]["oldest_expiry"]
        .as_f64()
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    assert!(
        expires > now + 89.0 * 86400.0 && expires < now + 91.0 * 86400.0,
        "expires in 90 days"
    );

    a.ok("points-grant", json!({"key_id": bobs, "points": -80}))
        .await;
    assert_eq!(
        key(&a, "bobs").await["points"]["balance"],
        0,
        "taking back stops at zero"
    );
    assert_eq!(
        a.act("points-grant", json!({"key_id": visitor, "points": 5}))
            .await
            .0,
        400,
        "a guest key cannot be granted points"
    );

    // off: shown as off, balances kept
    a.ok("points-grant", json!({"key_id": bobs, "points": 7}))
        .await;
    a.ok("points-set", json!({"enabled": false})).await;
    let st = a.state().await;
    assert_eq!(st["pool"]["points"]["enabled"], false);
    let bobs_now = key(&a, "bobs").await;
    assert_eq!(
        (
            bobs_now["points"]["enabled"].clone(),
            bobs_now["points"]["balance"].clone()
        ),
        (json!(false), json!(7))
    );
    a.ok("points-set", json!({"enabled": true})).await;
    assert_eq!(a.state().await["pool"]["points"]["enabled"], true);

    // owner actions need the session token like every other action
    let r =
        a.c.post(a.url("/api/do/points-set"))
            .header("origin", format!("http://127.0.0.1:{}", a.port))
            .json(&json!({"enabled": false}))
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 403);
    assert_eq!(a.state().await["pool"]["points"]["enabled"], true);
}

#[tokio::test]
async fn the_owner_key_cannot_be_linked_to_a_member() {
    let _g = serial();
    let a = AppProc::start(free_port()).await;
    a.ok(
        "pool-create",
        json!({"name": "barn", "mode": "local", "port": free_port()}),
    )
    .await;
    a.ok("invite", json!({"person": "ann"})).await;
    let st = a.state().await;
    let own = st["pool"]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["name"] == "app")
        .expect("the owner's key is listed")
        .clone();
    let (status, body) = a
        .act("key-link", json!({"key_id": own["id"], "person": "ann"}))
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body.to_string().contains("owner's key cannot be linked"),
        "{body}"
    );
    let st = a.state().await;
    let own = st["pool"]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["name"] == "app")
        .unwrap()
        .clone();
    assert_eq!(own["linked_to"], Value::Null, "{own}");
    assert!(!own.to_string().contains("\"points\":{"), "{own}");
    // ann can still get a key of her own
    a.ok("key-create-for", json!({"person": "ann"})).await;
}

#[tokio::test]
async fn a_member_who_never_joined_is_not_offered_in_the_link_menu() {
    let _g = serial();
    let fb = FakeBackend::new("m", BackendOpts::default()).await;
    let a = AppProc::start(free_port()).await;
    a.ok(
        "pool-create",
        json!({"name": "barn", "mode": "local", "port": free_port()}),
    )
    .await;
    // ann joins; ghost is invited and never shows up
    let code = a.ok("invite", json!({"person": "ann"})).await["code"]
        .as_str()
        .unwrap()
        .to_string();
    a.ok("invite", json!({"person": "ghost"})).await;
    let b = AppProc::start(free_port()).await;
    b.ok(
        "join",
        json!({"invite": code, "name": "ann-mac", "backend": fb.url(), "models": ["m1"]}),
    )
    .await;
    until(20, "ann's machine in the pool", async || {
        a.state().await["pool"]["members"]
            .as_array()
            .is_some_and(|m| !m.is_empty())
    })
    .await;
    let machines = async |who: &str| {
        let st = a.state().await;
        let p = st["pool"]["people"].as_array().unwrap().iter().cloned();
        let p = p.into_iter().find(|p| p["name"] == who).unwrap();
        p["machines"].clone()
    };
    assert_eq!(
        machines("ann").await,
        1,
        "the page lists members with machines"
    );
    assert_eq!(
        machines("ghost").await,
        0,
        "no machine: the page hides them"
    );
}

#[tokio::test]
async fn an_own_invite_for_a_member_is_refused() {
    let _g = serial();
    let a = AppProc::start(free_port()).await;
    a.ok(
        "pool-create",
        json!({"name": "barn", "mode": "local", "port": free_port()}),
    )
    .await;
    let (status, body) = a.act("invite", json!({"own": true, "person": "ann"})).await;
    assert_eq!(status, 400);
    assert!(body.to_string().contains("belongs to the owner"), "{body}");
    assert!(!body.to_string().contains("parameter"), "plain text");
    let people = a.state().await["pool"]["people"].clone();
    assert!(
        !people
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "ann"),
        "no person row is made"
    );
    a.ok("invite", json!({"own": true})).await;
    a.ok("invite", json!({"person": "ann"})).await;
}

// ---- tuner-06: My machine, machine tuner ----------------------------------------------

/// An app that joined a pool with a fake Ollama behind it.
async fn joined_app(fb: &FakeBackend) -> (AppProc, AppProc) {
    let a = AppProc::start(free_port()).await;
    a.ok(
        "pool-create",
        json!({"name": "barn", "mode": "local", "port": free_port()}),
    )
    .await;
    let b = AppProc::start(free_port()).await;
    let code = a.ok("invite", json!({"own": false})).await["code"]
        .as_str()
        .unwrap()
        .to_string();
    b.ok(
        "join",
        json!({"invite": code, "name": "tuned", "backend": fb.url(), "models": ["m1"]}),
    )
    .await;
    (a, b)
}

#[tokio::test]
async fn tuner_state_default_suggest() {
    let _g = serial();
    let fb = FakeBackend::new("m", BackendOpts::default()).await;
    let (_a, b) = joined_app(&fb).await;
    let t = b.state().await["agent"]["tuner"].clone();
    assert_eq!(t["mode"], "suggest", "{t}");
    assert_eq!(t["ceiling"], 1);
    assert_eq!(t["limit"], 1);
    assert!(t["advice"].is_array() && t["log"].is_array() && t["loaded"].is_array());
    // a config that predates the tuner reads as Suggest
    let path = b._home.path().join("agent.json");
    let mut cfg: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    cfg.as_object_mut().unwrap().remove("tuner_mode");
    assert!(
        serde_json::from_value::<barnraise::agent::AgentCfg>(cfg)
            .unwrap()
            .tuner_mode
            == barnraise::tune::Mode::Suggest
    );
    // llama-server is not Ollama: Off, with the reason
    let lb = FakeBackend::new(
        "l",
        BackendOpts {
            ollama: false,
            ..Default::default()
        },
    )
    .await;
    let (_a2, c) = joined_app(&lb).await;
    c.state().await; // the first look detects the backend
    let t = c.state().await["agent"]["tuner"].clone();
    assert_eq!(t["mode"], "off", "{t}");
    assert!(t["reason"].as_str().unwrap().contains("Ollama only"), "{t}");
}

#[tokio::test]
async fn mode_switch_persists() {
    let _g = serial();
    let fb = FakeBackend::new("m", BackendOpts::default()).await;
    let (_a, b) = joined_app(&fb).await;
    for mode in ["auto", "off", "suggest"] {
        b.ok("tuner-mode", json!({"mode": mode})).await;
        assert_eq!(b.state().await["agent"]["tuner"]["mode"], mode);
        let saved: Value =
            serde_json::from_slice(&std::fs::read(b._home.path().join("agent.json")).unwrap())
                .unwrap();
        assert_eq!(saved["tuner_mode"], mode);
    }
    assert_eq!(b.act("tuner-mode", json!({"mode": "turbo"})).await.0, 400);
    // the actions keep the CSRF and Origin rules
    for act in ["tuner-mode", "tuner-do", "tuner-hide"] {
        let r =
            b.c.post(b.url(&format!("/api/do/{act}")))
                .header("origin", format!("http://127.0.0.1:{}", b.port))
                .json(&json!({}))
                .send()
                .await
                .unwrap();
        assert_eq!(r.status(), 403, "{act}: no csrf token");
        let r =
            b.c.post(b.url(&format!("/api/do/{act}")))
                .header("origin", "http://evil.example")
                .header("x-csrf-token", &b.csrf)
                .json(&json!({}))
                .send()
                .await
                .unwrap();
        assert_eq!(r.status(), 403, "{act}: foreign origin");
    }
    // a stale card gets a plain message
    let (s, v) = b.act("tuner-do", json!({"id": "unload:nothing"})).await;
    assert_eq!(s, 400);
    assert!(v["error"].as_str().unwrap().contains("out of date"), "{v}");
}

// ---- tuner-09: Pool tab, owner view --------------------------------------------------

/// The owner's row for the joined machine, once the pool has polled it in `mode`.
async fn tuner_row(a: &AppProc, b: &AppProc, mode: &str) -> Value {
    b.ok("tuner-mode", json!({"mode": mode})).await;
    until(20, "pool sees the mode", async || {
        a.state().await["pool"]["members"][0]["tuner"]["mode"] == mode
    })
    .await;
    a.state().await["pool"]["members"][0]["tuner"].clone()
}

#[tokio::test]
async fn owner_sees_tuner_rows() {
    let _g = serial();
    let fb = FakeBackend::new("m", BackendOpts::default()).await;
    let (a, b) = joined_app(&fb).await;
    let t = tuner_row(&a, &b, "auto").await;
    assert_eq!(t["reporting"], true, "{t}");
    assert_eq!(t["ceiling"], 1);
    assert_eq!(t["limit"], 1);
    assert!(
        t["spare"]
            .as_f64()
            .is_some_and(|s| (0.0..=1.0).contains(&s)),
        "{t}"
    );
    assert!(t["loaded"].is_array(), "{t}");
}

#[tokio::test]
async fn owner_never_sees_member_log() {
    let _g = serial();
    let fb = FakeBackend::new("m", BackendOpts::default()).await;
    let (a, b) = joined_app(&fb).await;
    let t = tuner_row(&a, &b, "suggest").await;
    let keys: Vec<&String> = t.as_object().unwrap().keys().collect();
    for k in ["log", "advice", "last_action", "advice_count"] {
        assert!(!keys.iter().any(|x| x.as_str() == k), "{k} leaked: {t}");
    }
    let row = a.state().await["pool"]["members"][0].to_string();
    assert!(
        !row.contains("\"log\"") && !row.contains("\"advice\""),
        "{row}"
    );
}

#[tokio::test]
async fn off_shows_mode_only() {
    let _g = serial();
    let fb = FakeBackend::new("m", BackendOpts::default()).await;
    let (a, b) = joined_app(&fb).await;
    let t = tuner_row(&a, &b, "off").await;
    assert_eq!(t, json!({"reporting": true, "mode": "off"}));
}

#[tokio::test]
async fn member_overview_unchanged() {
    let _g = serial();
    let fb = FakeBackend::new("m", BackendOpts::default()).await;
    let (a, b) = joined_app(&fb).await;
    tuner_row(&a, &b, "auto").await;
    let text = a.state().await["pool"]["members"].to_string();
    assert!(text.contains("tuner"));
    // the machines a member sees carry no tuner detail
    let o = b.state().await.to_string();
    assert!(!o.contains("\"spare\""), "{o}");
}

/// "Do it" waits on Ollama; other buttons must not wait behind it.
#[tokio::test]
async fn tuner_do_does_not_hold_the_app_lock() {
    use std::sync::atomic::Ordering;
    let _g = serial();
    let fb = FakeBackend::new("m", BackendOpts::default()).await;
    let (_a, b) = joined_app(&fb).await;
    fb.fb.get_delay_ms.store(1500, Ordering::SeqCst);
    let slow = b.act("tuner-do", json!({"id": "unload:nothing"}));
    let quick = async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let t = std::time::Instant::now();
        let r = b.act("tuner-hide", json!({"id": "limit:1"})).await;
        (r.0, t.elapsed())
    };
    let (slow, (status, took)) = tokio::join!(slow, quick);
    assert_eq!(slow.0, 400, "a stale card gets its plain message");
    assert_eq!(status, 200);
    assert!(
        took < std::time::Duration::from_millis(700),
        "another action waited {took:?} behind Do it"
    );
}
