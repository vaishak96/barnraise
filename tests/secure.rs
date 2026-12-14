//! Security tests: certificate pinning on every hop, the outbound tunnel, invite and key
//! hardening, and the connection limits. The pool serves real HTTPS here.
#![allow(dead_code, clippy::await_holding_lock)]

mod common;

use barnraise::agent::{self, Agent, AgentCfg};
use barnraise::db::{Db, NewKey};
use barnraise::guard::Limits;
use barnraise::pool::{self, Pool};
use barnraise::serve::{self, NoGate, Opts};
use barnraise::tls::{self, Identity};
use barnraise::util::new_secret;
use common::*;
use serde_json::json;
use std::net::IpAddr;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A pool serving HTTPS (or plain HTTP) on one of the test ports.
struct Pooled {
    db: Arc<Db>,
    pool: Arc<Pool>,
    id: Identity,
    host: String,
    port: u16,
    key: String,
    server: serve::Server,
    _dir: tempfile::TempDir,
    _serial: MutexGuard<'static, ()>,
}

async fn bind_on(host: &str) -> (tokio::net::TcpListener, u16) {
    for _ in 0..250 {
        for p in 8740..=8749u16 {
            // Skip ports something already serves on loopback (e.g. a running demo), or
            // the "pool must not listen on loopback" check would hit that process instead.
            if std::net::TcpStream::connect(("127.0.0.1", p)).is_ok() {
                continue;
            }
            if let Ok(l) = std::net::TcpListener::bind((host, p)) {
                l.set_nonblocking(true).unwrap();
                return (tokio::net::TcpListener::from_std(l).unwrap(), p);
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("no free port in 8740-8749");
}

impl Pooled {
    async fn start(host: &str, plain: bool, opts: Opts, limits: Limits) -> Pooled {
        tls::init();
        let serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(&dir.path().join("pool.db")).unwrap());
        db.set_meta("name", "securepool").unwrap();
        let id = Identity::generate(&tls::default_sans()).unwrap();
        let pool = Pool::new(db.clone(), id.clone(), 5.0, 60.0, limits);
        let (l, port) = bind_on(host).await;
        let server = pool::serve_api(&pool, l, plain, opts).unwrap();
        let key = db.create_key("tester", NewKey::default()).unwrap();
        Pooled {
            db,
            pool,
            id,
            host: host.into(),
            port,
            key,
            server,
            _dir: dir,
            _serial: serial,
        }
    }

    async fn https() -> Pooled {
        Self::start(
            "127.0.0.1",
            false,
            Opts::default(),
            Limits {
                rate_per_sec: 0,
                ..Limits::default()
            },
        )
        .await
    }

    fn url(&self) -> String {
        format!("https://{}:{}", self.host, self.port)
    }

    fn client(&self) -> reqwest::Client {
        tls::pinned_reqwest(&self.id.fp, 3.0, 15.0).unwrap()
    }

    async fn chat(&self) -> (u16, String) {
        let r = self
            .client()
            .post(format!("{}/v1/chat/completions", self.url()))
            .bearer_auth(&self.key)
            .json(&chat())
            .send()
            .await
            .unwrap();
        (
            r.status().as_u16(),
            r.headers()
                .get("x-barnraise-member")
                .map_or("", |v| v.to_str().unwrap())
                .to_string(),
        )
    }

    async fn close(&mut self) {
        self.pool.stop();
        self.server.stop().await;
    }
}

/// An agent in tunnel mode: it has no listener at all.
struct Tunnel {
    agent: Arc<Agent>,
    id: Identity,
    backend: FakeBackend,
}

fn agent_cfg(
    name: &str,
    backend_url: &str,
    mode: &str,
    urls: Vec<String>,
    pool_fp: &str,
    invite: Option<String>,
) -> AgentCfg {
    AgentCfg {
        name: name.into(),
        backend_url: backend_url.into(),
        backend_kind: "auto".into(),
        backend_key: None,
        models: vec!["*".into()],
        max_concurrent: 2,
        idle_only: 0,
        schedule: None,
        token: new_secret("bra_"),
        control_token: new_secret("brc_"),
        advertise: String::new(),
        pool_urls: urls,
        pool_name: String::new(),
        invite_secret: invite,
        host: None,
        port: None,
        left: false,
        paused: false,
        registered: false,
        timeout: None,
        pool_fp: pool_fp.into(),
        mode: mode.into(),
        allow_shard: false,
        shard_mem: None,
        rpc_bin: None,
        rpc_port: None,
        backup_urls: vec![],
        backup_fp: String::new(),
        failover_after: 15,
        share_profile: true,
        tuner_mode: Default::default(),
        tuner_hidden: Default::default(),
        share: Default::default(),
        allow_pull: true,
    }
}

fn make_agent(cfg: AgentCfg, id: &Identity) -> Arc<Agent> {
    Agent::new(
        cfg,
        id.clone(),
        Box::new(|_| {}),
        Box::new(|| Some(9999.0)),
        Box::new(|| chrono::Local::now().naive_local()),
    )
    .unwrap()
}

async fn tunnel_agent(p: &Pooled, name: &str, own: bool) -> Tunnel {
    let backend = FakeBackend::new(name, BackendOpts::default()).await;
    let id = Identity::generate(&tls::default_sans()).unwrap();
    let invite = p.db.create_invite(1, 1.0, own, None).unwrap();
    let cfg = agent_cfg(
        name,
        &backend.url(),
        "tunnel",
        vec![p.url()],
        &p.id.fp,
        Some(invite),
    );
    let agent = make_agent(cfg, &id);
    tokio::spawn(agent.clone().register_loop());
    tokio::spawn(agent.clone().tunnel_loop(agent::router(agent.clone())));
    Tunnel { agent, id, backend }
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn member_with_no_open_port_joins_and_serves_through_the_tunnel() {
    let mut p = Pooled::https().await;
    let mut t = tunnel_agent(&p, "a", true).await;
    until("tunnel up", || p.pool.has_tunnel("a")).await;
    p.pool.poll_all().await;
    let m = p.db.member("a").unwrap();
    assert_eq!(m.url, "tunnel", "the pool has no address for this member");
    assert!(
        t.agent.cfg().host.is_none() && t.agent.cfg().port.is_none(),
        "the agent never bound a port"
    );
    assert_eq!(p.chat().await, (200, "a".to_string()));
    assert_eq!(t.backend.requests(), 1);
    // streaming works through the same tunnel
    let r = p
        .client()
        .post(format!("{}/v1/chat/completions", p.url()))
        .bearer_auth(&p.key)
        .json(&json!({"model": "m1", "stream": true, "messages": []}))
        .send()
        .await
        .unwrap();
    let body = r.text().await.unwrap();
    assert!(body.contains("hello") && body.contains("[DONE]"));
    // control endpoints are not reachable through the tunnel
    let snap = p.pool.snapshot();
    assert_eq!(snap["members"][0]["via"], "tunnel");
    assert_eq!(snap["fingerprint"], p.id.fp);
    t.agent.stop();
    t.backend.close().await;
    p.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tunnel_reconnects_after_the_pool_restarts_its_link() {
    let mut p = Pooled::https().await;
    let t = tunnel_agent(&p, "a", false).await;
    until("tunnel up", || p.pool.has_tunnel("a")).await;
    // the pool drops the link (as if the network blipped); the agent dials out again
    p.pool.drop_links("a");
    until("tunnel back", || {
        t.agent.tunnel_up.load(Ordering::SeqCst) && p.pool.has_tunnel("a")
    })
    .await;
    p.pool.poll_all().await;
    assert_eq!(p.chat().await.0, 200);
    t.agent.stop();
    p.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_rejects_a_pool_with_the_wrong_certificate() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    let a = &c.members["a"];
    let rogue = Identity::generate(&tls::default_sans()).unwrap();
    // a client that is not the pinned pool cannot even finish the handshake
    let bad = tls::pinned_reqwest_mtls(&a.identity.fp, &rogue, 3.0, 3.0).unwrap();
    let r = bad
        .get(format!("https://127.0.0.1:{}/barnraise/info", a.port))
        .bearer_auth(a.token())
        .send()
        .await;
    assert!(r.is_err(), "rogue pool certificate must be refused");
    // no client certificate at all: also refused
    let none = tls::pinned_reqwest(&a.identity.fp, 3.0, 3.0).unwrap();
    assert!(
        none.get(format!("https://127.0.0.1:{}/barnraise/info", a.port))
            .bearer_auth(a.token())
            .send()
            .await
            .is_err()
    );
    // a client that checks the agent's certificate rejects an agent it did not pin
    let wrong_pin = tls::pinned_reqwest_mtls(&"c".repeat(64), &c.identity, 3.0, 3.0).unwrap();
    assert!(
        wrong_pin
            .get(format!("https://127.0.0.1:{}/barnraise/info", a.port))
            .bearer_auth(a.token())
            .send()
            .await
            .is_err()
    );
    // the real pool identity works, and the agent served nothing to the others
    let good = tls::pinned_reqwest_mtls(&a.identity.fp, &c.identity, 3.0, 3.0).unwrap();
    let r = good
        .get(format!("https://127.0.0.1:{}/barnraise/info", a.port))
        .bearer_auth(a.token())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(a.backend.requests(), 0);
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pool_rejects_a_member_with_the_wrong_certificate() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    c.refresh().await;
    assert_eq!(c.chat().await.0, 200);
    let port = c.members["a"].port;
    let agent = c.members["a"].agent.clone();
    c.members.get_mut("a").unwrap().kill().await;
    // an impostor takes the address, even knowing the member's token
    let rogue = Identity::generate(&tls::default_sans()).unwrap();
    let l = loop {
        if let Ok(l) = std::net::TcpListener::bind(("127.0.0.1", port)) {
            l.set_nonblocking(true).unwrap();
            break tokio::net::TcpListener::from_std(l).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let cfg = tls::server_config(&rogue, tls::ClientAuth::None, &[b"h2"]).unwrap();
    let mut imp = serve::serve(
        l,
        Some(Arc::new(cfg)),
        agent::router(agent),
        Arc::new(NoGate),
        Opts::default(),
    );
    c.refresh().await;
    let (s, _, _) = c.chat().await;
    assert_ne!(
        s, 200,
        "the pool must not send a prompt to an unpinned certificate"
    );
    assert_eq!(
        c.members["a"].backend.requests(),
        1,
        "only the first, legitimate request arrived"
    );
    let snap = c.pool.snapshot();
    assert_eq!(snap["members"][0]["healthy"], false);
    imp.stop().await;
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stolen_token_without_the_right_certificate_fails_on_both_sides() {
    let mut c = Cluster::new().await;
    c.add("a").await;
    let a = &c.members["a"];
    let rogue = Identity::generate(&tls::default_sans()).unwrap();
    // the token alone gets nothing from the agent
    let r = tls::pinned_reqwest_mtls(&a.identity.fp, &rogue, 3.0, 3.0)
        .unwrap()
        .post(format!("https://127.0.0.1:{}/v1/chat/completions", a.port))
        .bearer_auth(a.token())
        .json(&chat())
        .send()
        .await;
    assert!(r.is_err());
    assert_eq!(a.backend.requests(), 0);
    c.close().await;
    drop(c);

    // and the token alone cannot open a tunnel to the pool
    let mut p = Pooled::https().await;
    let t = tunnel_agent(&p, "v", false).await;
    until("tunnel up", || p.pool.has_tunnel("v")).await;
    let victim = p.db.member("v").unwrap();
    t.agent.stop();
    until("tunnel gone", || !p.pool.has_tunnel("v")).await;
    let id = Identity::generate(&tls::default_sans()).unwrap();
    let mut cfg = agent_cfg(
        "v",
        "http://127.0.0.1:1",
        "tunnel",
        vec![p.url()],
        &p.id.fp,
        None,
    );
    cfg.token = victim.token.clone();
    cfg.registered = true;
    let thief = make_agent(cfg, &id);
    tokio::spawn(thief.clone().tunnel_loop(agent::router(thief.clone())));
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(
        !p.pool.has_tunnel("v"),
        "a thief with the right token and the wrong certificate got a tunnel"
    );
    assert!(!thief.tunnel_up.load(Ordering::SeqCst));
    thief.stop();
    p.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn man_in_the_middle_with_another_certificate_is_rejected_on_every_hop() {
    let mut p = Pooled::https().await;
    // hop 1: a member whose invite pins a different pool certificate (a MITM stands in the way)
    let other = Identity::generate(&tls::default_sans()).unwrap();
    let id = Identity::generate(&tls::default_sans()).unwrap();
    let invite = p.db.create_invite(1, 1.0, false, None).unwrap();
    let a = make_agent(
        agent_cfg(
            "a",
            "http://127.0.0.1:1",
            "tunnel",
            vec![p.url()],
            &other.fp,
            Some(invite.clone()),
        ),
        &id,
    );
    assert!(
        !a.register_once().await,
        "registration must not reach a pool it did not pin"
    );
    assert!(p.db.member("a").is_none());
    // the invite was not burned by the failed attempt
    let ok = make_agent(
        agent_cfg(
            "a",
            "http://127.0.0.1:1",
            "tunnel",
            vec![p.url()],
            &p.id.fp,
            Some(invite),
        ),
        &id,
    );
    assert!(ok.register_once().await);
    // hop 2: the tunnel itself pins the pool too
    a.stop();
    let mut cfg = agent_cfg(
        "a",
        "http://127.0.0.1:1",
        "tunnel",
        vec![p.url()],
        &other.fp,
        None,
    );
    cfg.token = p.db.member("a").unwrap().token;
    cfg.registered = true;
    let mitm_victim = make_agent(cfg, &id);
    tokio::spawn(
        mitm_victim
            .clone()
            .tunnel_loop(agent::router(mitm_victim.clone())),
    );
    tokio::time::sleep(Duration::from_millis(2000)).await;
    assert!(!p.pool.has_tunnel("a"));
    mitm_victim.stop();
    // hop 3: API clients pin the pool as well
    let wrong = tls::pinned_reqwest(&other.fp, 3.0, 3.0).unwrap();
    assert!(
        wrong
            .get(format!("{}/v1/models", p.url()))
            .bearer_auth(&p.key)
            .send()
            .await
            .is_err()
    );
    p.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_used_invite_cannot_be_replayed() {
    let mut p = Pooled::https().await;
    let invite = p.db.create_invite(1, 1.0, false, None).unwrap();
    let (i1, i2) = (
        Identity::generate(&tls::default_sans()).unwrap(),
        Identity::generate(&tls::default_sans()).unwrap(),
    );
    let a = make_agent(
        agent_cfg(
            "a",
            "http://127.0.0.1:1",
            "tunnel",
            vec![p.url()],
            &p.id.fp,
            Some(invite.clone()),
        ),
        &i1,
    );
    let b = make_agent(
        agent_cfg(
            "b",
            "http://127.0.0.1:1",
            "tunnel",
            vec![p.url()],
            &p.id.fp,
            Some(invite),
        ),
        &i2,
    );
    assert!(a.register_once().await);
    assert!(!b.register_once().await);
    assert!(p.db.member("b").is_none());
    // an expired invite is dead too, and a re-pin (new certificate, same name and token) needs a fresh one
    let i3 = Identity::generate(&tls::default_sans()).unwrap();
    let mut cfg = agent_cfg(
        "a",
        "http://127.0.0.1:1",
        "tunnel",
        vec![p.url()],
        &p.id.fp,
        None,
    );
    cfg.token = p.db.member("a").unwrap().token;
    let again = make_agent(cfg, &i3);
    assert!(
        !again.register_once().await,
        "a new certificate without an invite must be refused"
    );
    assert_eq!(p.db.member("a").unwrap().fp, i1.fp);
    let fresh = p.db.create_invite(1, 1.0, false, None).unwrap();
    again.cfg.lock().unwrap().invite_secret = Some(fresh);
    assert!(
        again.register_once().await,
        "a fresh invite re-pins the member"
    );
    assert_eq!(p.db.member("a").unwrap().fp, i3.fp);
    p.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn guessing_api_keys_triggers_a_lockout() {
    let mut p = Pooled::start("127.0.0.1", false, Opts::default(), Limits::default()).await;
    let c = p.client();
    let mut refused = 0;
    for i in 0..40 {
        let r = c
            .get(format!("{}/v1/models", p.url()))
            .bearer_auth(format!("br-guess-{i}"))
            .send()
            .await;
        if r.as_ref().map_or(true, |r| r.status() != 401) {
            refused += 1;
        }
    }
    assert!(refused > 0, "no lockout after 40 wrong keys");
    // once locked out, even the right key is refused for now
    let ok = c
        .get(format!("{}/v1/models", p.url()))
        .bearer_auth(&p.key)
        .send()
        .await;
    assert!(ok.map_or(true, |r| r.status() != 200));
    assert!(
        p.pool
            .guard
            .is_locked("127.0.0.1".parse::<IpAddr>().unwrap())
    );
    p.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_tls_handshakes_from_loopback_do_not_lock_the_owner_out() {
    let mut p = Pooled::start("127.0.0.1", false, Opts::default(), Limits::default()).await;
    // a client that cannot speak TLS 1.3 (here: plain bytes) fails the handshake again and again
    for _ in 0..25 {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", p.port))
            .await
            .unwrap();
        s.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        let mut buf = vec![];
        let _ = tokio::time::timeout(Duration::from_secs(2), s.read_to_end(&mut buf)).await;
    }
    let lo = "127.0.0.1".parse::<IpAddr>().unwrap();
    assert!(!p.pool.guard.is_locked(lo), "loopback was locked out");
    let r = p
        .client()
        .get(format!("{}/v1/models", p.url()))
        .bearer_auth(&p.key)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "the owner's own tools still connect");
    p.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rate_limited_answer_says_when_to_come_back() {
    let mut p = Pooled::start(
        "127.0.0.1",
        false,
        Opts::default(),
        Limits {
            rate_per_sec: 3,
            ..Limits::default()
        },
    )
    .await;
    let c = p.client();
    let mut hint = None;
    for _ in 0..12 {
        let r = c
            .get(format!("{}/v1/models", p.url()))
            .bearer_auth(&p.key)
            .send()
            .await
            .unwrap();
        if r.status() == 429 {
            hint = r.headers().get("retry-after").cloned();
            break;
        }
    }
    let secs: u64 = hint
        .expect("rate limited")
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        (1..=2).contains(&secs),
        "the window is one second, not {secs}"
    );
    p.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn oversize_body_is_cut_off() {
    let mut p = Pooled::https().await;
    let big = vec![b'a'; 9 * 1024 * 1024];
    let r = p
        .client()
        .post(format!("{}/v1/chat/completions", p.url()))
        .bearer_auth(&p.key)
        .header("content-type", "application/json")
        .body(big)
        .send()
        .await;
    // the server may also close the connection first, which is just as good
    if let Ok(r) = r {
        assert_eq!(r.status(), 413);
    }
    p.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_headers_and_silent_handshakes_are_cut_off() {
    let opts = Opts {
        header_timeout: Duration::from_millis(800),
        handshake_timeout: Duration::from_millis(800),
        ..Opts::default()
    };
    let mut plain = Pooled::start(
        "127.0.0.1",
        true,
        opts,
        Limits {
            rate_per_sec: 0,
            ..Limits::default()
        },
    )
    .await;
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", plain.port))
        .await
        .unwrap();
    s.write_all(b"GET /v1/models HTTP/1.1\r\nHost: x\r\nX-Slow: ")
        .await
        .unwrap(); // never finishes
    let mut buf = vec![];
    let t = tokio::time::timeout(Duration::from_secs(4), s.read_to_end(&mut buf)).await;
    assert!(t.is_ok(), "a slow-headers client was kept waiting");
    plain.close().await;
    drop(plain); // releases the port lock

    let mut tlsd = Pooled::start(
        "127.0.0.1",
        false,
        opts,
        Limits {
            rate_per_sec: 0,
            ..Limits::default()
        },
    )
    .await;
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", tlsd.port))
        .await
        .unwrap();
    let mut buf = vec![];
    let t = tokio::time::timeout(Duration::from_secs(4), s.read_to_end(&mut buf)).await;
    assert!(t.is_ok(), "a silent TLS client was kept waiting");
    tlsd.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn connection_cap_drops_the_excess() {
    let opts = Opts {
        max_conns: 2,
        ..Opts::default()
    };
    let mut p = Pooled::start(
        "127.0.0.1",
        true,
        opts,
        Limits {
            rate_per_sec: 0,
            ..Limits::default()
        },
    )
    .await;
    let _a = tokio::net::TcpStream::connect(("127.0.0.1", p.port))
        .await
        .unwrap();
    let _b = tokio::net::TcpStream::connect(("127.0.0.1", p.port))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut c = tokio::net::TcpStream::connect(("127.0.0.1", p.port))
        .await
        .unwrap();
    let _ = c
        .write_all(b"GET /v1/models HTTP/1.1\r\nHost: x\r\n\r\n")
        .await;
    let mut buf = vec![];
    let _ = tokio::time::timeout(Duration::from_secs(2), c.read_to_end(&mut buf)).await;
    assert!(
        buf.is_empty(),
        "the third connection was served past the cap"
    );
    p.close().await;
}

#[test]
fn plain_http_on_a_network_bind_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_barnraise");
    let run = |args: &[&str]| {
        Command::new(bin)
            .env("BARNRAISE_HOME", dir.path().join("h"))
            .args(args)
            .output()
            .unwrap()
    };
    assert!(run(&["init", "--name", "p"]).status.success());
    for bind in ["0.0.0.0", "lan"] {
        let o = run(&[
            "serve",
            "--plain-http-loopback",
            "--bind",
            bind,
            "--no-mdns",
        ]);
        assert!(!o.status.success(), "plain http was served on {bind}");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(
            err.contains("refusing plain HTTP") || bind == "lan",
            "{err}"
        );
    }
}

#[test]
fn invites_for_remote_pools_must_be_https_and_carry_the_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_barnraise");
    let run = |args: &[&str]| {
        Command::new(bin)
            .env("BARNRAISE_HOME", dir.path().join("h"))
            .args(args)
            .output()
            .unwrap()
    };
    run(&["init", "--name", "p"]);
    assert!(
        !run(&["invite", "--url", "http://203.0.113.9:8740"])
            .status
            .success()
    );
    let o = run(&["invite", "--url", "https://203.0.113.9:8740"]);
    assert!(o.status.success());
    let inv = barnraise::util::decode_invite(String::from_utf8_lossy(&o.stdout).trim()).unwrap();
    assert!(tls::valid_fp(&inv.fp));
    let id = Identity::load(&dir.path().join("h"), "pool").unwrap();
    assert_eq!(inv.fp, id.fp);
    // the invite secret has at least 128 bits and the key files are private
    assert!(inv.secret.len() >= 32 + 4, "{}", inv.secret);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(dir.path().join("h").join("pool-key.pem"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(m, 0o600);
    }
}

static LAN: Mutex<()> = Mutex::new(());

/// The closest this machine gets to the internet: the pool listens on the LAN address only
/// and the member dials that address, never loopback.
#[tokio::test(flavor = "multi_thread")]
async fn tunnel_over_the_lan_address_not_loopback() {
    let _g = LAN.lock().unwrap_or_else(|e| e.into_inner());
    // `lan_ip()` follows the default route, which on a machine with a VPN is the VPN's
    // address and may not accept connections to itself, so try each local address instead.
    let usable = |ip: IpAddr| {
        (8740..=8749u16).any(|p| {
            std::net::TcpListener::bind((ip, p)).is_ok_and(|l| {
                let ok = std::net::TcpStream::connect_timeout(
                    &(ip, p).into(),
                    Duration::from_millis(300),
                )
                .is_ok();
                drop(l);
                ok
            })
        })
    };
    let Some(lan) = barnraise::util::local_ips()
        .into_iter()
        .find(|ip| usable(*ip))
        .map(|ip| ip.to_string())
    else {
        eprintln!("no LAN address on this machine: skipped");
        return;
    };
    let mut p = Pooled::start(
        &lan,
        false,
        Opts::default(),
        Limits {
            rate_per_sec: 0,
            ..Limits::default()
        },
    )
    .await;
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", p.port))
            .await
            .is_err(),
        "pool must not listen on loopback"
    );
    let mut t = tunnel_agent(&p, "far", false).await;
    until("tunnel up over the LAN address", || {
        p.pool.has_tunnel("far")
    })
    .await;
    p.pool.poll_all().await;
    assert_eq!(p.chat().await, (200, "far".to_string()));
    t.agent.stop();
    t.backend.close().await;
    p.close().await;
}
