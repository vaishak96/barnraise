//! Optional sharding: one model split across several machines with llama.cpp's RPC backend.
//!
//! Each member runs `rpc-server` on its own loopback address only. The member's agent pipes
//! that port through the pool's mutual-TLS link (`POST /barnraise/shard/rpc`), and the pool
//! opens one local loopback listener per member for `llama-server --rpc`. llama.cpp's RPC
//! protocol has no authentication or encryption of its own, so it must never see a network.

use crate::agent::AgentCfg;
use crate::link;
use crate::pool::{Pool, lock};
use crate::util::*;
use axum::body::Body;
use bytes::Bytes;
use futures_util::StreamExt;
use http_body_util::{BodyExt, StreamBody};
use hyper::body::Frame;
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::ReceiverStream;

const LOOPBACK: &str = "127.0.0.1";
/// A sharded `llama-server` answers a few requests at once.
const SHARD_SLOTS: usize = 4;
const IDLE_FOREVER: Duration = Duration::from_secs(86_400);

// ---- pure helpers (unit-tested) -------------------------------------------
/// Arguments for `rpc-server`: always the loopback address, never `0.0.0.0`.
pub fn rpc_args(port: u16) -> Vec<String> {
    vec!["-H".into(), LOOPBACK.into(), "-p".into(), port.to_string()]
}

/// True when every `-H <host>` in `args` is a loopback address and there is at least one.
pub fn loopback_only(args: &[String]) -> bool {
    let hosts: Vec<&String> = args
        .iter()
        .zip(args.iter().skip(1))
        .filter(|(k, _)| *k == "-H" || *k == "--host")
        .map(|(_, v)| v)
        .collect();
    !hosts.is_empty()
        && hosts.iter().all(|h| {
            h.parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
        })
}

/// Arguments for the pool host's `llama-server`.
pub fn llama_args(model: &str, alias: &str, port: u16, rpc_ports: &[u16]) -> Vec<String> {
    let rpc: Vec<String> = rpc_ports
        .iter()
        .map(|p| format!("{LOOPBACK}:{p}"))
        .collect();
    [
        "-m",
        model,
        "--alias",
        alias,
        "--host",
        LOOPBACK,
        "--port",
        &port.to_string(),
        "--rpc",
        &rpc.join(","),
        "-ngl",
        "99",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

fn free_port() -> Result<u16, String> {
    std::net::TcpListener::bind((LOOPBACK, 0))
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .map_err(|e| e.to_string())
}

async fn reachable(addr: SocketAddr, within: Duration) -> bool {
    matches!(
        tokio::time::timeout(within, TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
}

/// Refuse an `rpc-server` that answers on any of this machine's network addresses.
async fn ensure_loopback_only(port: u16) -> Result<(), String> {
    for ip in local_ips() {
        if reachable(SocketAddr::new(ip, port), Duration::from_millis(400)).await {
            return Err(
                "rpc-server is reachable from the network; bind it to 127.0.0.1 only".into(),
            );
        }
    }
    Ok(())
}

// ---- agent side -----------------------------------------------------------
/// The agent's `rpc-server`, or the owner's own one on `rpc_port`.
#[derive(Default)]
pub struct AgentShard {
    child: Mutex<Option<Child>>,
    port: Mutex<Option<u16>>,
}

impl AgentShard {
    pub fn active(&self) -> bool {
        lock(&self.port).is_some()
    }

    pub fn stop(&self) {
        lock(&self.port).take();
        if let Some(c) = lock(&self.child).as_mut() {
            let _ = c.start_kill();
        }
        lock(&self.child).take();
    }

    /// Make sure an `rpc-server` listens on loopback; return its port.
    pub async fn start(&self, cfg: &AgentCfg) -> Result<u16, String> {
        if let Some(p) = *lock(&self.port) {
            return Ok(p);
        }
        let port = match cfg.rpc_port {
            Some(p) => p,
            None => {
                let p = free_port()?;
                let bin = cfg.rpc_bin.clone().unwrap_or_else(|| "rpc-server".into());
                let args = rpc_args(p);
                debug_assert!(loopback_only(&args));
                let child = Command::new(&bin)
                    .args(&args)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(|_| "cannot start rpc-server (is llama.cpp installed?)".to_string())?;
                *lock(&self.child) = Some(child);
                p
            }
        };
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut up = false;
        for _ in 0..50 {
            if reachable(addr, Duration::from_millis(200)).await {
                up = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !up {
            self.stop();
            return Err("rpc-server did not start".into());
        }
        if let Err(e) = ensure_loopback_only(port).await {
            self.stop();
            return Err(e);
        }
        *lock(&self.port) = Some(port);
        Ok(port)
    }

    /// Pipe a request body to the local `rpc-server` and its replies back: raw TCP over one
    /// HTTP/2 stream, so it rides the same mutual-TLS link as everything else.
    pub async fn bridge(&self, body: Body) -> Result<Body, String> {
        let port = (*lock(&self.port)).ok_or("shard not started")?;
        let sock = TcpStream::connect((LOOPBACK, port))
            .await
            .map_err(|_| "rpc-server not answering".to_string())?;
        let (rd, mut wr) = sock.into_split();
        tokio::spawn(async move {
            let mut up = body.into_data_stream();
            while let Some(Ok(chunk)) = up.next().await {
                if wr.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            let _ = wr.shutdown().await;
        });
        let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(8);
        tokio::spawn(async move {
            let mut rd = rd;
            let mut buf = vec![0u8; 32 * 1024];
            while let Ok(n) = rd.read(&mut buf).await {
                if n == 0
                    || tx
                        .send(Ok(Bytes::copy_from_slice(&buf[..n])))
                        .await
                        .is_err()
                {
                    break;
                }
            }
        });
        Ok(Body::from_stream(ReceiverStream::new(rx)))
    }
}

// ---- pool side ------------------------------------------------------------
/// What the operator asks for: `barnraise shard start`.
#[derive(Debug, Default, Deserialize)]
pub struct ShardReq {
    pub model: String,
    #[serde(default)]
    pub alias: Option<String>,
    #[serde(default)]
    pub members: Vec<String>,
    #[serde(default)]
    pub llama_server: Option<String>,
    #[serde(default)]
    pub need_mb: Option<u64>,
}

pub struct ShardState {
    alias: String,
    members: Vec<String>,
    all_own: bool,
    port: u16,
    ready: bool,
    failed: Option<String>,
    in_flight: usize,
    child: Option<Child>,
    tasks: Vec<JoinHandle<()>>,
}

impl ShardState {
    fn kill(&mut self) {
        if let Some(c) = self.child.as_mut() {
            let _ = c.start_kill();
        }
        self.child = None;
        for t in self.tasks.drain(..) {
            t.abort();
        }
        self.ready = false;
    }
}

impl Pool {
    pub fn shard_status(&self) -> Value {
        match lock(&self.shard).as_ref() {
            None => Value::Null,
            Some(s) => {
                json!({"model": s.alias, "members": s.members, "ready": s.ready, "failed": s.failed,
                              "in_flight": s.in_flight, "all_own": s.all_own})
            }
        }
    }

    /// (alias, every member is one of the operator's own machines) of a ready shard.
    pub fn shard_running(&self) -> Option<(String, bool)> {
        lock(&self.shard)
            .as_ref()
            .filter(|s| s.ready && s.failed.is_none())
            .map(|s| (s.alias.clone(), s.all_own))
    }

    /// `Some` when `model` is the shard's model: its port, or a clear error. Never a fallback.
    pub(crate) fn shard_target(
        &self,
        model: &str,
        keep_local: bool,
    ) -> Option<Result<(String, u16), String>> {
        let g = lock(&self.shard);
        let s = g.as_ref().filter(|s| s.alias == model)?;
        Some(if keep_local && !s.all_own {
            Err("this shard includes machines that are not yours".into())
        } else if let Some(f) = &s.failed {
            Err(format!("the shard for {model:?} stopped: {f}"))
        } else if !s.ready {
            Err(format!("the shard for {model:?} is still starting"))
        } else {
            Ok((s.alias.clone(), s.port))
        })
    }

    pub(crate) fn shard_acquire(&self) -> bool {
        let mut g = lock(&self.shard);
        match g.as_mut() {
            Some(s) if s.in_flight < SHARD_SLOTS => {
                s.in_flight += 1;
                true
            }
            _ => false,
        }
    }

    pub(crate) fn shard_release(&self) {
        if let Some(s) = lock(&self.shard).as_mut() {
            s.in_flight = s.in_flight.saturating_sub(1);
        }
    }

    /// Stop the local processes (sync; used on shutdown).
    pub(crate) fn shard_kill(&self) {
        if let Some(s) = lock(&self.shard).as_mut() {
            s.kill();
        }
    }

    async fn tell_members(&self, names: &[String], act: &str) {
        for n in names {
            if let Some(m) = self.db.member(n) {
                let _ = self
                    .call(
                        &m,
                        hyper::Method::POST,
                        &format!("/barnraise/shard/{act}"),
                        link::empty(),
                    )
                    .await;
            }
        }
    }

    fn pick_members(&self, req: &ShardReq) -> Result<Vec<String>, String> {
        let members = self.db.members();
        let mut eligible: Vec<(String, Option<u64>)> = vec![];
        for m in &members {
            let ok = self.with_state(&m.name, |s| {
                s.healthy && s.info.accepting && s.info.shard.allowed
            });
            if ok {
                let mem = self.with_state(&m.name, |s| s.info.shard.mem_mb);
                eligible.push((m.name.clone(), mem));
            }
        }
        if !req.members.is_empty() {
            for n in &req.members {
                if !eligible.iter().any(|(e, _)| e == n) {
                    return Err(format!(
                        "member {n:?} is not able to take part (missing, paused, busy, outside its schedule, or sharding not allowed)"
                    ));
                }
            }
            return Ok(req.members.clone());
        }
        // auto-pick: most free memory first, until the model fits
        eligible.sort_by_key(|e| std::cmp::Reverse(e.1.unwrap_or(0)));
        let need = req.need_mb.unwrap_or(0);
        let (mut picked, mut have) = (vec![], 0u64);
        for (n, mem) in eligible {
            if have >= need && !picked.is_empty() {
                break;
            }
            have += mem.unwrap_or(0);
            picked.push(n);
        }
        if picked.len() < 2 || have < need {
            return Err("not enough machines have allowed sharding for this model".into());
        }
        Ok(picked)
    }

    /// Start a shard: ask every member to open its `rpc-server`, bridge each to a local
    /// loopback port, then run `llama-server --rpc` against those ports.
    pub async fn shard_start(self: &Arc<Self>, req: ShardReq) -> Result<Value, String> {
        if lock(&self.shard)
            .as_ref()
            .is_some_and(|s| s.failed.is_none())
        {
            return Err("a shard is already running; stop it first".into());
        }
        lock(&self.shard).take();
        if !std::path::Path::new(&req.model).is_file() {
            return Err("model file not found on the pool host".into());
        }
        let names = self.pick_members(&req)?;
        // every chosen member must be eligible right now, or nothing starts
        let mut started: Vec<String> = vec![];
        for n in &names {
            let m = self.db.member(n).ok_or("member vanished")?;
            let res = match self
                .call(
                    &m,
                    hyper::Method::POST,
                    "/barnraise/shard/start",
                    link::empty(),
                )
                .await
            {
                Ok(r) if r.status() == 200 => Ok(()),
                Ok(r) => Err(format!("member {n:?} refused ({})", r.status())),
                Err(e) => Err(format!("member {n:?}: {e}")),
            };
            if let Err(e) = res {
                self.tell_members(&started, "stop").await;
                return Err(e);
            }
            started.push(n.clone());
        }
        let alias = req.alias.clone().unwrap_or_else(|| {
            std::path::Path::new(&req.model)
                .file_stem()
                .map_or("shard".into(), |s| s.to_string_lossy().into_owned())
        });
        let all_own = names
            .iter()
            .all(|n| self.db.member(n).is_some_and(|m| m.own));
        let mut tasks = vec![];
        let mut rpc_ports = vec![];
        for n in &names {
            let m = self.db.member(n).ok_or("member vanished")?;
            let l = TcpListener::bind((LOOPBACK, 0))
                .await
                .map_err(|e| e.to_string())?;
            rpc_ports.push(l.local_addr().map_err(|e| e.to_string())?.port());
            tasks.push(tokio::spawn(bridge_listener(self.clone(), m, l)));
        }
        let port = free_port()?;
        let bin = req
            .llama_server
            .clone()
            .unwrap_or_else(|| "llama-server".into());
        let child = Command::new(&bin)
            .args(llama_args(&req.model, &alias, port, &rpc_ports))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn();
        let child = match child {
            Ok(c) => c,
            Err(_) => {
                tasks.iter().for_each(|t| t.abort());
                self.tell_members(&started, "stop").await;
                return Err("cannot start llama-server (is llama.cpp installed?)".into());
            }
        };
        *lock(&self.shard) = Some(ShardState {
            alias: alias.clone(),
            members: names.clone(),
            all_own,
            port,
            ready: false,
            failed: None,
            in_flight: 0,
            child: Some(child),
            tasks,
        });
        let p = self.clone();
        let a = alias.clone();
        tokio::spawn(async move { p.wait_ready(&a, port).await });
        Ok(json!({"ok": true, "model": alias, "members": names, "port": port}))
    }

    /// Poll `llama-server`'s /health until the model is loaded (large models take minutes).
    async fn wait_ready(self: Arc<Self>, alias: &str, port: u16) {
        let c = http_client(2.0, 5.0);
        for _ in 0..1800 {
            let alive = lock(&self.shard)
                .as_ref()
                .is_some_and(|s| s.alias == alias && s.failed.is_none());
            if !alive {
                return;
            }
            if c.get(format!("http://{LOOPBACK}:{port}/health"))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                if let Some(s) = lock(&self.shard).as_mut()
                    && s.alias == alias
                {
                    s.ready = true;
                }
                return;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        self.shard_fail("llama-server never became ready").await;
    }

    async fn shard_fail(&self, why: &str) {
        let names = {
            let mut g = lock(&self.shard);
            let Some(s) = g.as_mut() else { return };
            if s.failed.is_some() {
                return;
            }
            s.kill();
            s.failed = Some(why.to_string());
            s.members.clone()
        };
        self.tell_members(&names, "stop").await;
    }

    /// Called every poll: the shard stops the moment any member is gone, paused or busy.
    pub(crate) async fn shard_health(&self) {
        let (names, child_dead) = {
            let mut g = lock(&self.shard);
            let Some(s) = g.as_mut().filter(|s| s.failed.is_none()) else {
                return;
            };
            let dead = s
                .child
                .as_mut()
                .is_some_and(|c| c.try_wait().ok().flatten().is_some());
            (s.members.clone(), dead)
        };
        if child_dead {
            return self.shard_fail("llama-server exited").await;
        }
        for n in names {
            let ok = self.db.member(&n).is_some()
                && self.with_state(&n, |s| {
                    s.healthy && s.info.accepting && s.info.shard.allowed
                });
            if !ok {
                return self
                    .shard_fail(&format!("member {n} is no longer available"))
                    .await;
            }
        }
    }

    pub async fn shard_stop(&self) -> Value {
        let taken = lock(&self.shard).take();
        if let Some(mut s) = taken {
            s.kill();
            self.tell_members(&s.members, "stop").await;
        }
        json!({"ok": true})
    }
}

/// Accept `llama-server`'s connections for one member and pipe each through the member link.
async fn bridge_listener(pool: Arc<Pool>, m: crate::db::Member, l: TcpListener) {
    while let Ok((sock, _)) = l.accept().await {
        tokio::spawn(pipe(pool.clone(), m.clone(), sock));
    }
}

async fn pipe(pool: Arc<Pool>, m: crate::db::Member, sock: TcpStream) {
    let (mut rd, mut wr) = sock.into_split();
    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(8);
    tokio::spawn(async move {
        let mut buf = vec![0u8; 32 * 1024];
        while let Ok(n) = rd.read(&mut buf).await {
            if n == 0
                || tx
                    .send(Ok(Frame::data(Bytes::copy_from_slice(&buf[..n]))))
                    .await
                    .is_err()
            {
                break;
            }
        }
    });
    let body = BodyExt::boxed(StreamBody::new(ReceiverStream::new(rx)));
    let Ok(mut send) = pool.link(&m).await else {
        return;
    };
    let Ok(resp) = link::call(
        &mut send,
        hyper::Method::POST,
        "/barnraise/shard/rpc",
        &m.token,
        body,
        IDLE_FOREVER,
    )
    .await
    else {
        return;
    };
    if resp.status != 200 {
        return;
    }
    let mut s = Box::pin(resp.stream());
    while let Some(Ok(c)) = s.next().await {
        if wr.write_all(&c).await.is_err() {
            break;
        }
    }
    let _ = wr.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_server_args_are_loopback_only() {
        let a = rpc_args(50052);
        assert_eq!(a, ["-H", "127.0.0.1", "-p", "50052"]);
        assert!(loopback_only(&a));
        for bad in [["-H", "0.0.0.0"], ["-H", "192.168.1.5"], ["--host", "::"]] {
            assert!(!loopback_only(&bad.map(String::from)), "{bad:?}");
        }
        assert!(
            !loopback_only(&[]),
            "no explicit host means rpc-server's own default, which we do not trust"
        );
    }

    #[test]
    fn llama_server_only_sees_loopback_rpc_ports() {
        let a = llama_args("/m/x.gguf", "x", 9000, &[41000, 41001]);
        let joined = a.join(" ");
        assert!(joined.contains("--rpc 127.0.0.1:41000,127.0.0.1:41001"));
        assert!(joined.contains("--host 127.0.0.1"));
        assert!(!joined.contains("0.0.0.0"));
    }
}
