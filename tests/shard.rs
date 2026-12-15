//! Sharding with fake endpoints: an echo server stands in for llama.cpp's `rpc-server` and a
//! small script stands in for `llama-server`. The real llama.cpp was not available.
#![allow(dead_code, clippy::await_holding_lock)]

mod common;

use barnraise::shard::ShardReq;
use common::*;
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const FAKE_LLAMA: &str = r#"#!/usr/bin/env python3
import sys, socket, json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
a = sys.argv[1:]
opt = lambda n: a[a.index(n) + 1]
port, rpc = int(opt('--port')), opt('--rpc').split(',')
assert opt('--host') == '127.0.0.1'
class H(BaseHTTPRequestHandler):
    def log_message(self, *x): pass
    def reply(self, code, obj):
        b = json.dumps(obj).encode()
        self.send_response(code); self.send_header('content-type', 'application/json')
        self.send_header('content-length', str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_GET(self): self.reply(200, {'status': 'ok'})
    def do_POST(self):
        self.rfile.read(int(self.headers.get('content-length', 0)))
        out = []
        for r in rpc:
            h, p = r.split(':'); s = socket.create_connection((h, int(p)), timeout=5)
            s.sendall(b'ping'); out.append(s.recv(32).decode()); s.close()
        self.reply(200, {'choices': [{'message': {'role': 'assistant', 'content': ','.join(out)}}],
                         'usage': {'prompt_tokens': 3, 'completion_tokens': 2}})
ThreadingHTTPServer(('127.0.0.1', port), H).serve_forever()
"#;

fn python_ok() -> bool {
    std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok()
}

/// Echo server: replies "echo:" + what it read. Returns its port.
async fn fake_rpc() -> (u16, tokio::task::JoinHandle<()>) {
    let (l, port) = bind_free().await;
    let t = tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 64];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut out = b"echo:".to_vec();
                    out.extend_from_slice(&buf[..n]);
                    if s.write_all(&out).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    (port, t)
}

fn write_fake(dir: &std::path::Path) -> (String, String) {
    let bin = dir.join("llama-server");
    std::fs::write(&bin, FAKE_LLAMA).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let model = dir.join("fake-70b.gguf");
    std::fs::write(&model, b"not a model").unwrap();
    (bin.to_string_lossy().into(), model.to_string_lossy().into())
}

fn allow(c: &Cluster, name: &str, rpc_port: u16) {
    let mut cfg = c.members[name].agent.cfg.lock().unwrap();
    cfg.allow_shard = true;
    cfg.shard_mem = Some(8000);
    cfg.rpc_port = Some(rpc_port);
}

async fn ready(c: &Cluster) -> bool {
    for _ in 0..200 {
        if c.pool.shard_status()["ready"] == true {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test(flavor = "multi_thread")]
async fn shard_runs_through_the_mtls_link_and_is_routed_like_any_model() {
    if !python_ok() {
        return;
    }
    let mut c = Cluster::new().await;
    c.pool.set_reconnect_window(0.0); // this test is about the 404 after stop, not a restart
    let (r1, t1) = fake_rpc().await;
    let (r2, t2) = fake_rpc().await;
    c.add("a").await;
    c.add("b").await;
    allow(&c, "a", r1);
    allow(&c, "b", r2);
    c.refresh().await;
    let (llama, model) = write_fake(c.dir.path());
    let started = c
        .pool
        .shard_start(ShardReq {
            model,
            members: vec!["a".into(), "b".into()],
            llama_server: Some(llama),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(started["model"], "fake-70b");
    assert!(ready(&c).await, "fake llama-server never became ready");
    // shows up in /v1/models next to ordinary models
    let (_, models) = c.get("/v1/models", &[]).await;
    let ids: Vec<&str> = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"fake-70b") && ids.contains(&"m1"), "{ids:?}");
    // a request for it goes to the shard, and the bytes crossed both members' links
    let (s, h, body) = c
        .request(&json!({"model": "fake-70b", "messages": []}), None, &[])
        .await;
    assert_eq!(s, 200);
    assert_eq!(h["x-barnraise-member"], "shard:fake-70b");
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "echo:ping,echo:ping");
    // ordinary models still go to members
    assert_eq!(c.chat().await.0, 200);
    // stopping releases the members
    c.pool.shard_stop().await;
    assert!(!c.members["a"].agent.shard.active() && !c.members["b"].agent.shard.active());
    assert_eq!(
        c.request(&json!({"model": "fake-70b", "messages": []}), None, &[])
            .await
            .0,
        404
    );
    t1.abort();
    t2.abort();
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn members_must_opt_in_and_every_one_must_be_eligible() {
    if !python_ok() {
        return;
    }
    let mut c = Cluster::new().await;
    let (r1, t1) = fake_rpc().await;
    c.add("a").await;
    c.add("b").await;
    allow(&c, "a", r1); // b never opted in
    c.refresh().await;
    let (llama, model) = write_fake(c.dir.path());
    let req = |members: Vec<&str>| ShardReq {
        model: model.clone(),
        members: members.into_iter().map(String::from).collect(),
        llama_server: Some(llama.clone()),
        ..Default::default()
    };
    let e = c.pool.shard_start(req(vec!["a", "b"])).await.unwrap_err();
    assert!(e.contains("\"b\""), "{e}");
    assert!(
        !c.members["a"].agent.shard.active(),
        "nothing starts unless every member can take part"
    );
    // paused members are not eligible either
    {
        let mut cfg = c.members["b"].agent.cfg.lock().unwrap();
        cfg.allow_shard = true;
        cfg.rpc_port = Some(r1);
        cfg.paused = true;
    }
    c.refresh().await;
    assert!(c.pool.shard_start(req(vec!["a", "b"])).await.is_err());
    assert!(!c.members["a"].agent.shard.active());
    // the agent itself refuses when called directly and not allowed
    let tok = c.members["a"].token();
    c.members
        .get_mut("a")
        .unwrap()
        .agent
        .cfg
        .lock()
        .unwrap()
        .allow_shard = false;
    let (s, _) = raw(
        c.members["a"].port,
        "POST",
        "/barnraise/shard/start",
        Some(&json!({})),
        &auth(&tok),
    )
    .await;
    assert_eq!(s, 403);
    t1.abort();
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn shard_stops_when_a_member_pauses_and_requests_fail_clearly() {
    if !python_ok() {
        return;
    }
    let mut c = Cluster::new().await;
    let (r1, t1) = fake_rpc().await;
    let (r2, t2) = fake_rpc().await;
    c.add("a").await;
    c.add("b").await;
    allow(&c, "a", r1);
    allow(&c, "b", r2);
    c.refresh().await;
    let (llama, model) = write_fake(c.dir.path());
    c.pool
        .shard_start(ShardReq {
            model,
            members: vec!["a".into(), "b".into()],
            llama_server: Some(llama),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(ready(&c).await);
    c.members["b"].agent.cfg.lock().unwrap().paused = true; // the owner pauses
    c.refresh().await;
    assert!(
        !c.members["b"].agent.shard.active(),
        "pausing removes the machine from the group"
    );
    let (s, _, body) = c
        .request(&json!({"model": "fake-70b", "messages": []}), None, &[])
        .await;
    assert_eq!(s, 503);
    let msg = String::from_utf8_lossy(&body);
    assert!(msg.contains("stopped") && msg.contains("member b"), "{msg}");
    assert!(
        !msg.contains("says hello"),
        "no silent fallback to a normal member"
    );
    assert!(
        !c.members["a"].agent.shard.active(),
        "the other members were released"
    );
    t1.abort();
    t2.abort();
    c.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_rpc_server_open_to_the_network_is_refused() {
    let mut c = Cluster::new().await;
    // deliberately bound to every interface, the mistake this check exists to catch
    let (l, port) = (8740..=8749u16)
        .find_map(|p| {
            std::net::TcpListener::bind(("0.0.0.0", p))
                .ok()
                .map(|l| (l, p))
        })
        .expect("a free test port");
    c.add("a").await;
    c.members["a"].agent.cfg.lock().unwrap().allow_shard = true;
    c.members["a"].agent.cfg.lock().unwrap().rpc_port = Some(port);
    let cfg = c.members["a"].agent.cfg();
    let e = c.members["a"].agent.shard.start(&cfg).await.unwrap_err();
    assert!(e.contains("reachable from the network"), "{e}");
    assert!(!c.members["a"].agent.shard.active());
    drop(l);
    c.close().await;
}
