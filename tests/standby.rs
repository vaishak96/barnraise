//! Warm standby: replication, takeover, move back, and the rules that prevent two pools
//! serving at once.
#![allow(dead_code, clippy::await_holding_lock)]

mod common;

use barnraise::agent::{self, Agent, AgentCfg};
use barnraise::db::{Db, Member, NewKey};
use barnraise::guard::Limits;
use barnraise::pool::{self, Pool};
use barnraise::serve::{self, Opts};
use barnraise::tls::{self, Identity};
use barnraise::util::new_secret;
use common::*;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

struct Node {
    db: Arc<Db>,
    pool: Arc<Pool>,
    id: Identity,
    port: u16,
    server: serve::Server,
    _dir: tempfile::TempDir,
}

impl Node {
    async fn new() -> Node {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(&dir.path().join("pool.db")).unwrap());
        db.set_meta("name", "ha").unwrap();
        let id = Identity::generate(&tls::default_sans()).unwrap();
        let (l, port) = bind_free().await;
        let pool = Pool::new(db.clone(), id.clone(), 5.0, 1.0, limits());
        pool.set_queue(8, Duration::ZERO);
        let server = pool::serve_api(&pool, l, false, Opts::default()).unwrap();
        pool.start();
        Node {
            db,
            pool,
            id,
            port,
            server,
            _dir: dir,
        }
    }

    fn url(&self) -> String {
        format!("https://127.0.0.1:{}", self.port)
    }

    async fn chat(&self, key: &str) -> (u16, String) {
        let r = tls::pinned_reqwest(&self.id.fp, 3.0, 10.0)
            .unwrap()
            .post(format!("{}/v1/chat/completions", self.url()))
            .bearer_auth(key)
            .json(&chat())
            .send()
            .await;
        match r {
            Ok(r) => (
                r.status().as_u16(),
                r.headers()
                    .get("x-barnraise-member")
                    .map_or("", |v| v.to_str().unwrap())
                    .to_string(),
            ),
            Err(_) => (0, String::new()),
        }
    }

    /// The primary restarts: a new process on the same address with the same state.
    async fn restart(&mut self) {
        let l = loop {
            if let Ok(l) = std::net::TcpListener::bind(("127.0.0.1", self.port)) {
                l.set_nonblocking(true).unwrap();
                break tokio::net::TcpListener::from_std(l).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        self.pool = Pool::new(self.db.clone(), self.id.clone(), 5.0, 1.0, limits());
        self.pool.set_queue(8, Duration::ZERO);
        self.server = pool::serve_api(&self.pool, l, false, Opts::default()).unwrap();
        self.pool.start();
    }

    async fn die(&mut self) {
        self.pool.stop();
        self.server.stop().await;
    }
}

fn limits() -> Limits {
    Limits {
        rate_per_sec: 0,
        ..Limits::default()
    }
}

async fn until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    for _ in 0..secs * 20 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

/// A tunnel member that knows both pools.
async fn member(p: &Node, s: &Node, name: &str) -> (Arc<Agent>, FakeBackend) {
    let backend = FakeBackend::new(name, BackendOpts::default()).await;
    let id = Identity::generate(&tls::default_sans()).unwrap();
    let cfg = AgentCfg {
        name: name.into(),
        backend_url: backend.url(),
        backend_kind: "auto".into(),
        backend_key: None,
        models: vec!["*".into()],
        max_concurrent: 2,
        idle_only: 0,
        schedule: None,
        token: new_secret("bra_"),
        control_token: new_secret("brc_"),
        advertise: String::new(),
        pool_urls: vec![p.url()],
        pool_name: String::new(),
        invite_secret: Some(p.db.create_invite(1, 1.0, true, None).unwrap()),
        host: None,
        port: None,
        left: false,
        paused: false,
        registered: false,
        timeout: None,
        pool_fp: p.id.fp.clone(),
        mode: "tunnel".into(),
        allow_shard: false,
        shard_mem: None,
        rpc_bin: None,
        rpc_port: None,
        backup_urls: vec![s.url()],
        backup_fp: s.id.fp.clone(),
        failover_after: 2,
        share_profile: true,
        share: Default::default(),
        allow_pull: true,
        tuner_mode: Default::default(),
        tuner_hidden: Default::default(),
    };
    let agent = Agent::new(
        cfg,
        id,
        Box::new(|_| {}),
        Box::new(|| Some(9999.0)),
        Box::new(|| chrono::Local::now().naive_local()),
    )
    .unwrap();
    tokio::spawn(agent.clone().register_loop());
    tokio::spawn(agent.clone().tunnel_loop(agent::router(agent.clone())));
    (agent, backend)
}

async fn pair() -> (Node, Node) {
    let p = Node::new().await;
    let s = Node::new().await;
    p.db.approve_standby(&s.id.fp, &s.url()).unwrap();
    s.pool.start_standby(
        &p.url(),
        &p.id.fp,
        Duration::from_secs(1),
        Duration::from_secs(2),
    );
    (p, s)
}

#[tokio::test(flavor = "multi_thread")]
async fn members_fail_over_to_the_standby_and_move_back() {
    let _g = serial();
    let (mut p, s) = pair().await;
    let key = p.db.create_key("k", NewKey::default()).unwrap();
    let (a, _backend) = member(&p, &s, "a").await;
    until("tunnel to the primary", 10, || p.pool.has_tunnel("a")).await;
    until("replication of the member and the key", 10, || {
        s.db.member("a").is_some() && s.db.key_by_secret(&key).is_some()
    })
    .await;
    assert_eq!(p.chat(&key).await, (200, "a".into()));
    // while the primary is up, the standby does not serve clients
    assert_eq!(s.chat(&key).await.0, 503);
    assert_eq!(s.pool.standby_view()["active"], false);

    // the primary dies
    p.die().await;
    until("the standby takes over", 30, || {
        s.pool.standby_view()["active"] == true
    })
    .await;
    until("the member reaches the standby", 20, || {
        s.pool.has_tunnel("a")
    })
    .await;
    assert!(a.on_backup.load(std::sync::atomic::Ordering::SeqCst));
    s.pool.poll_all().await;
    assert_eq!(
        s.chat(&key).await,
        (200, "a".into()),
        "the replicated key works on the standby"
    );

    // the primary returns: the member goes back and the standby stops serving
    p.restart().await;
    until("the member returns to the primary", 30, || {
        p.pool.has_tunnel("a")
    })
    .await;
    until("the standby steps down", 15, || {
        s.pool.standby_view()["active"] == false
    })
    .await;
    assert_eq!(s.chat(&key).await.0, 503);
    p.pool.poll_all().await;
    assert_eq!(p.chat(&key).await, (200, "a".into()));
    a.stop();
    p.die().await;
    s.pool.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn revoking_a_key_on_the_primary_reaches_the_standby() {
    let _g = serial();
    let (mut p, s) = pair().await;
    let key =
        p.db.create_key(
            "temp",
            NewKey {
                daily_requests: 5,
                ..NewKey::default()
            },
        )
        .unwrap();
    until("key replicated", 10, || s.db.key_by_secret(&key).is_some()).await;
    assert_eq!(
        s.db.key_by_secret(&key).unwrap().daily_requests,
        5,
        "quotas replicate too"
    );
    assert!(p.db.revoke_key("temp"));
    until("revocation replicated", 10, || {
        s.db.key_by_secret(&key).is_none()
    })
    .await;
    p.die().await;
    s.pool.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_standby_the_primary_has_not_approved_gets_nothing() {
    let _g = serial();
    let p = Node::new().await;
    let s = Node::new().await; // never approved
    p.db.create_key("k", NewKey::default()).unwrap();
    s.pool.start_standby(
        &p.url(),
        &p.id.fp,
        Duration::from_secs(1),
        Duration::from_secs(2),
    );
    // the handshake itself fails: an unapproved certificate is not even let in
    until("the refusal shows", 10, || {
        s.pool.standby_view()["error"]
            .as_str()
            .is_some_and(|e| !e.is_empty())
    })
    .await;
    assert!(s.db.keys_with_usage().is_empty());
    p.pool.stop();
    s.pool.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_majority_of_members_the_standby_stays_passive() {
    let _g = serial();
    let (mut p, s) = pair().await;
    let key = p.db.create_key("k", NewKey::default()).unwrap();
    // two members belong to the pool, but only one of them is running
    p.db.upsert_member(&Member {
        name: "ghost".into(),
        url: "tunnel".into(),
        token: "t".repeat(30),
        own: true,
        fp: "e".repeat(64),
    })
    .unwrap();
    let (a, _backend) = member(&p, &s, "a").await;
    until("replicated", 10, || {
        s.db.member("a").is_some() && s.db.member("ghost").is_some()
    })
    .await;
    p.die().await;
    until("the running member reaches the standby", 20, || {
        s.pool.has_tunnel("a")
    })
    .await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let v = s.pool.standby_view();
    assert!(
        v["primary_down_s"].as_u64().is_some(),
        "the standby knows the primary is gone: {v}"
    );
    assert_eq!(v["active"], false, "one of two members is not a majority");
    assert_eq!(s.chat(&key).await.0, 503);
    // once the operator removes the dead member, the majority rule is met
    p.db.remove_member("ghost");
    s.db.remove_member("ghost");
    until("takeover with a majority", 15, || {
        s.pool.standby_view()["active"] == true
    })
    .await;
    a.stop();
    s.pool.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn invites_carry_the_standby() {
    let dir = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_barnraise");
    let run = |args: &[&str]| {
        std::process::Command::new(bin)
            .env("BARNRAISE_HOME", dir.path().join("h"))
            .args(args)
            .output()
            .unwrap()
    };
    run(&["init", "--name", "p"]);
    let fp = "d".repeat(64);
    assert!(
        run(&[
            "standby",
            "approve",
            &fp,
            "--url",
            "https://203.0.113.7:8740"
        ])
        .status
        .success()
    );
    assert!(
        !run(&[
            "standby",
            "approve",
            &fp,
            "--url",
            "http://203.0.113.7:8740"
        ])
        .status
        .success(),
        "the standby's address must be https"
    );
    let o = run(&["invite", "--url", "https://203.0.113.9:8740"]);
    let inv = barnraise::util::decode_invite(String::from_utf8_lossy(&o.stdout).trim()).unwrap();
    let b = inv.backup.expect("the invite should carry the standby");
    assert_eq!(
        (b.urls, b.fp),
        (vec!["https://203.0.113.7:8740".to_string()], fp.clone())
    );
    assert!(String::from_utf8_lossy(&run(&["standby", "list"]).stdout).contains(&fp));
    assert!(run(&["standby", "revoke", &fp]).status.success());
    let o = run(&["invite", "--url", "https://203.0.113.9:8740"]);
    assert!(
        barnraise::util::decode_invite(String::from_utf8_lossy(&o.stdout).trim())
            .unwrap()
            .backup
            .is_none()
    );
    let _ = json!({});
}

#[tokio::test(flavor = "multi_thread")]
async fn people_replicate_to_the_standby_and_an_older_payload_still_imports() {
    let _g = serial();
    let (mut p, s) = pair().await;
    p.db.upsert_member(&Member {
        name: "bob-laptop".into(),
        url: "http://127.0.0.1:1".into(),
        token: "t".into(),
        own: false,
        fp: String::new(),
    })
    .unwrap();
    until("people replicated", 10, || {
        s.db.person_of_member("bob-laptop").is_some()
    })
    .await;
    assert_eq!(s.db.people(), p.db.people());
    assert_eq!(s.db.owner_person(), p.db.owner_person());
    assert_eq!(
        s.db.person_of_member("bob-laptop"),
        p.db.person_of_member("bob-laptop")
    );

    // a payload from a primary that predates people: no people, no person ids
    let old = json!({"name": "pool", "members": [
        {"name": "old", "url": "http://127.0.0.1:2", "token": "t", "own": true, "fp": ""}],
        "keys": [], "usage": []});
    let rep: barnraise::db::Replica = serde_json::from_value(old).unwrap();
    s.db.import_replica(&rep).unwrap();
    assert_eq!(s.db.person_of_member("old"), Some(s.db.owner_person()));
    s.pool.stop();
    p.die().await;
}
