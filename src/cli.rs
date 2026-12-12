//! barnraise command line (same commands and flags as the Python implementation).

use crate::agent::{AgentCfg, agent_file, notify_pool_leave, run_agent};
use crate::db::{Db, NewKey};
use crate::util::*;
use crate::{dashboard, discover, idle, pool};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;

const PRIVACY: &str = "Members can read every prompt they serve and every answer they give. Only pool with people you trust.";
const DEFAULT_PORT: u16 = 8740;
const DEFAULT_DASH: u16 = 8741;
const DEFAULT_AGENT: u16 = 8742;

#[derive(Parser)]
#[command(
    name = "barnraise",
    version,
    about = "Pool machines into one OpenAI-compatible LLM endpoint"
)]
struct Cli {
    /// state directory (default ~/.barnraise or $BARNRAISE_HOME)
    #[arg(long, global = true)]
    home: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// create a pool on this machine
    Init {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        force: bool,
    },
    /// print an invite code for a member
    Invite {
        /// the joiner is one of your own machines (keep-local target)
        #[arg(long)]
        own: bool,
        #[arg(long, default_value_t = 1)]
        uses: i64,
        #[arg(long, default_value_t = 24.0)]
        hours: f64,
        /// pool URL the member should use (repeatable)
        #[arg(long)]
        url: Vec<String>,
        /// no URL in the code; find the pool by mDNS
        #[arg(long)]
        discover: bool,
    },
    /// run the pool endpoint + dashboard
    Serve {
        /// loopback (default), lan, or an address such as a Tailscale IP
        #[arg(long)]
        bind: Option<String>,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        dashboard_port: Option<u16>,
        /// seconds a member may stay silent
        #[arg(long, default_value_t = 600.0)]
        timeout: f64,
        #[arg(long)]
        no_mdns: bool,
    },
    /// join a pool with an invite code (then run `agent`)
    Join {
        code: String,
        #[arg(long)]
        name: Option<String>,
        /// comma list of models to share
        #[arg(long)]
        models: Option<String>,
        #[arg(long)]
        all_models: bool,
        #[arg(long, default_value = "http://127.0.0.1:11434")]
        backend: String,
        #[arg(long, default_value = "auto", value_parser = ["auto", "ollama", "llamacpp"])]
        kind: String,
        #[arg(long, default_value_t = 1)]
        max_concurrent: usize,
        /// only share after N idle seconds (default 300)
        #[arg(long, num_args = 0..=1, default_missing_value = "300")]
        idle_only: Option<u64>,
        /// share only in this local window, e.g. 22:00-07:00
        #[arg(long)]
        schedule: Option<String>,
        /// agent bind: lan (default), loopback, or an address
        #[arg(long, default_value = "lan")]
        host: String,
        #[arg(long, default_value_t = DEFAULT_AGENT)]
        port: u16,
        /// URL the pool should use to reach this agent
        #[arg(long)]
        advertise: Option<String>,
        #[arg(long)]
        force: bool,
    },
    /// run the member agent
    Agent {
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        no_mdns: bool,
    },
    /// pool and agent state
    Status,
    /// list members, or `members remove NAME`
    Members {
        #[arg(value_parser = ["list", "remove"], default_value = "list")]
        action: String,
        name: Option<String>,
    },
    /// stop serving at once and leave the pool
    Leave,
    /// stop accepting requests until resumed
    Pause,
    /// accept requests again
    Resume,
    /// API keys: list | create NAME | revoke NAME
    Keys {
        #[arg(value_parser = ["list", "create", "revoke"], default_value = "list")]
        action: String,
        name: Option<String>,
        #[arg(long, default_value_t = 0)]
        daily_tokens: i64,
        #[arg(long, default_value_t = 0)]
        daily_requests: i64,
        #[arg(long, default_value_t = 4)]
        max_concurrent: i64,
        #[arg(long)]
        keep_local: bool,
    },
    /// list barnraise pools/agents visible on the LAN (mDNS)
    Discover {
        #[arg(long, default_value_t = 3.0)]
        seconds: f64,
    },
}

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("{msg}");
    std::process::exit(1)
}

fn hostname() -> String {
    let out = std::process::Command::new("hostname").output().ok();
    let h = out
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    h.split('.')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("machine")
        .to_string()
}

fn pool_db() -> Arc<Db> {
    Arc::new(
        Db::open(&home().join("pool.db"))
            .unwrap_or_else(|e| die(format!("cannot open pool.db: {e}"))),
    )
}

fn pool_cfg() -> Value {
    read_json_file(&home().join("pool.json"))
        .unwrap_or_else(|| die("no pool here: run `barnraise init` first"))
}

fn save_json(path: &std::path::Path, v: &impl serde::Serialize) {
    write_json_file(path, v)
        .unwrap_or_else(|e| die(format!("cannot write {}: {e}", path.display())));
}

async fn control(path: &str, post: bool) -> Result<Value, String> {
    let cfg: AgentCfg = read_json_file(&agent_file())
        .unwrap_or_else(|| die("no agent config here (run `barnraise join`)"));
    let (_, port) = split_url(&cfg.advertise)?;
    let c = http_client(5.0, 5.0);
    let url = format!("http://127.0.0.1:{port}{path}");
    let rb = if post {
        c.post(url).body("{}")
    } else {
        c.get(url)
    };
    let r = rb
        .bearer_auth(&cfg.control_token)
        .header("content-type", "application/json")
        .send()
        .await
        .map_err(|e| e.to_string())?;
    r.json().await.map_err(|e| e.to_string())
}

/// Live view from a running pool's dashboard API, or `None` when it is not running.
async fn pool_state() -> Option<Value> {
    let cfg: Value = read_json_file(&home().join("pool.json"))?;
    let port = cfg["dashboard_port"]
        .as_u64()
        .unwrap_or(DEFAULT_DASH as u64);
    let c = http_client(2.0, 2.0);
    c.get(format!("http://127.0.0.1:{port}/api/state"))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()
}

fn fmt_member(m: &Value) -> String {
    let reason = m["reason"].as_str().unwrap_or("");
    let state = if m["accepting"].as_bool().unwrap_or(false) {
        "accepting".to_string()
    } else if m["healthy"].as_bool().unwrap_or(false) {
        format!("refusing: {reason}")
    } else {
        format!("DOWN: {reason}")
    };
    let models: Vec<&str> = m["models"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).take(4).collect())
        .unwrap_or_default();
    format!(
        "  {:<16} {:<34} load {}/{}  {}{}",
        m["name"].as_str().unwrap_or(""),
        state,
        m["in_flight"],
        m["max_concurrent"],
        if m["own"].as_bool().unwrap_or(false) {
            "own "
        } else {
            "    "
        },
        models.join(", ")
    )
}

// ---- commands ------------------------------------------------------------
fn cmd_init(name: Option<String>, force: bool) {
    let p = home().join("pool.json");
    if p.exists() && !force {
        die(format!(
            "pool already initialised in {} (use --force to overwrite config)",
            home().display()
        ));
    }
    let name = name.unwrap_or_else(hostname);
    if !valid_name(&name) {
        die("name: letters, digits, . _ - (max 40)");
    }
    save_json(
        &p,
        &json!({"name": name, "port": DEFAULT_PORT, "dashboard_port": DEFAULT_DASH, "bind": "loopback"}),
    );
    pool_db().set_meta("name", &name).unwrap_or_else(|e| die(e));
    println!("pool {name:?} created in {}\n", home().display());
    println!("Trust and privacy: {PRIVACY}\n");
    println!(
        "next:\n  barnraise keys create me          # an API key for yourself\n  barnraise serve                    # start the pool (loopback by default)\n  barnraise invite --own --url ...   # invite your other machines"
    );
}

fn cmd_invite(own: bool, uses: i64, hours: f64, url: Vec<String>, discover: bool) {
    let cfg = pool_cfg();
    let db = pool_db();
    let mut urls = url;
    if urls.is_empty() && !discover {
        let host = resolve_bind(cfg["bind"].as_str().unwrap_or("loopback"), "127.0.0.1");
        urls = vec![format!("http://{host}:{}", cfg["port"])];
        if host.starts_with("127.") {
            eprintln!(
                "note: pool is bound to loopback, so only this machine can use this invite. Use --url http://<lan-or-tailscale-ip>:8740 (and serve --bind ...)."
            );
        }
    }
    let secret = db
        .create_invite(uses, hours, own)
        .unwrap_or_else(|e| die(e));
    println!(
        "{}",
        encode_invite(&urls, &secret, cfg["name"].as_str().unwrap_or(""))
    );
}

async fn cmd_serve(
    bind: Option<String>,
    port: Option<u16>,
    dash: Option<u16>,
    timeout: f64,
    no_mdns: bool,
) {
    let mut cfg = pool_cfg();
    let db = pool_db();
    let spec = bind.unwrap_or_else(|| cfg["bind"].as_str().unwrap_or("loopback").to_string());
    let host = resolve_bind(&spec, "127.0.0.1");
    let port = port.unwrap_or_else(|| cfg["port"].as_u64().unwrap_or(DEFAULT_PORT as u64) as u16);
    let dash = dash.unwrap_or_else(|| {
        cfg["dashboard_port"]
            .as_u64()
            .unwrap_or(DEFAULT_DASH as u64) as u16
    });
    if host == "0.0.0.0" {
        eprintln!(
            "WARNING: binding 0.0.0.0 exposes the endpoint on every interface. Prefer --bind lan or a Tailscale address."
        );
    }
    cfg["bind"] = json!(spec);
    cfg["port"] = json!(port);
    cfg["dashboard_port"] = json!(dash);
    save_json(&home().join("pool.json"), &cfg);
    let listener = tokio::net::TcpListener::bind((host.as_str(), port))
        .await
        .unwrap_or_else(|e| die(format!("cannot bind {host}:{port}: {e}")));
    let dlistener = tokio::net::TcpListener::bind(("127.0.0.1", dash))
        .await
        .unwrap_or_else(|e| die(format!("cannot bind 127.0.0.1:{dash}: {e}")));
    let p = pool::Pool::new(db.clone(), timeout, pool::POLL_EVERY);
    p.start();
    if !no_mdns {
        pool::announce_pool(&p, &host, port);
    }
    let dpool = p.clone();
    tokio::spawn(async move {
        let _ = axum::serve(dlistener, dashboard::router(dpool, dash, !no_mdns)).await;
    });
    println!(
        "pool {:?}: http://{host}:{port}/v1  dashboard: http://127.0.0.1:{dash}/",
        cfg["name"].as_str().unwrap_or("")
    );
    println!("{PRIVACY}");
    if p.db.keys_with_usage().is_empty() {
        println!("no API keys yet: `barnraise keys create NAME`");
    }
    let app = pool::router(p.clone()).into_make_service_with_connect_info::<SocketAddr>();
    let _ = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await;
    p.stop();
}

fn cmd_join(a: JoinArgs) {
    let inv = decode_invite(&a.code).unwrap_or_else(|e| die(format!("error: {e}")));
    if a.models.is_none() && !a.all_models {
        die("choose what to share: --models a,b  or  --all-models");
    }
    let name = a.name.unwrap_or_else(hostname);
    if !valid_name(&name) {
        die("name: letters, digits, . _ - (max 40)");
    }
    let host = resolve_bind(&a.host, "127.0.0.1");
    let path = agent_file();
    if path.exists() && !a.force {
        die(format!(
            "{} exists (this machine already joined); `barnraise leave` first or --force",
            path.display()
        ));
    }
    if let Some(s) = &a.schedule {
        idle::parse_schedule(s).unwrap_or_else(|e| die(e));
    }
    let models = if a.all_models {
        vec!["*".to_string()]
    } else {
        a.models
            .unwrap_or_default()
            .split(',')
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .collect()
    };
    let cfg = AgentCfg {
        name: name.clone(),
        backend_url: a.backend,
        backend_kind: a.kind,
        backend_key: None,
        models,
        max_concurrent: a.max_concurrent,
        idle_only: a.idle_only.unwrap_or(0),
        schedule: a.schedule,
        token: new_secret("bra_"),
        control_token: new_secret("brc_"),
        advertise: a
            .advertise
            .unwrap_or_else(|| format!("http://{host}:{}", a.port)),
        pool_urls: inv.urls,
        pool_name: inv.name.clone(),
        invite_secret: Some(inv.secret),
        host: Some(host.clone()),
        port: Some(a.port),
        left: false,
        paused: false,
        registered: false,
        timeout: None,
    };
    save_json(&path, &cfg);
    println!(
        "joined config written for {name:?} (pool {}).",
        if inv.name.is_empty() { "?" } else { &inv.name }
    );
    println!(
        "start sharing with: barnraise agent   (binds {host}:{})",
        a.port
    );
    println!("Reminder: the pool can read every prompt this machine serves.");
}

pub struct JoinArgs {
    code: String,
    name: Option<String>,
    models: Option<String>,
    all_models: bool,
    backend: String,
    kind: String,
    max_concurrent: usize,
    idle_only: Option<u64>,
    schedule: Option<String>,
    host: String,
    port: u16,
    advertise: Option<String>,
    force: bool,
}

async fn cmd_agent(host: Option<String>, port: Option<u16>, no_mdns: bool) {
    let cfg: Option<AgentCfg> = read_json_file(&agent_file());
    let cfg_host = cfg
        .as_ref()
        .and_then(|c| c.host.clone())
        .unwrap_or_else(|| "127.0.0.1".into());
    let host = host.map_or(cfg_host.clone(), |h| resolve_bind(&h, &cfg_host));
    let port = port
        .or(cfg.as_ref().and_then(|c| c.port))
        .unwrap_or(DEFAULT_AGENT);
    if let Err(e) = run_agent(&host, port, !no_mdns).await {
        die(e);
    }
}

async fn cmd_status() {
    let mut shown = false;
    if let Some(cfg) = read_json_file::<Value>(&home().join("pool.json")) {
        let st = pool_state().await;
        println!(
            "pool {:?}: {}",
            cfg["name"].as_str().unwrap_or(""),
            if st.is_some() {
                "running"
            } else {
                "not running"
            }
        );
        match st {
            Some(st) => st["members"].as_array().into_iter().flatten().for_each(|m| println!("{}", fmt_member(m))),
            None => pool_db().members().iter().for_each(|m| {
                println!(
                    "{}",
                    fmt_member(&json!({"name": m.name, "own": m.own, "healthy": false, "accepting": false,
                        "reason": "pool not running", "in_flight": 0, "max_concurrent": 0, "models": []}))
                )
            }),
        }
        shown = true;
    }
    if let Some(ac) = read_json_file::<AgentCfg>(&agent_file()) {
        match control("/barnraise/control/status", false).await {
            Ok(s) if s.get("accepting").is_some() => println!(
                "agent {:?}: running, accepting={} ({}), in flight {}/{}, registered={}",
                ac.name,
                py_bool(&s["accepting"]),
                s["reason"].as_str().unwrap_or(""),
                s["in_flight"],
                s["max_concurrent"],
                py_bool(&s["registered"])
            ),
            _ => println!(
                "agent {:?}: not running{}",
                ac.name,
                if ac.left { "  (LEFT)" } else { "" }
            ),
        }
        shown = true;
    }
    if !shown {
        println!("nothing here yet. `barnraise init` (pool) or `barnraise join CODE` (member)");
    }
}

fn py_bool(v: &Value) -> &'static str {
    if v.as_bool().unwrap_or(false) {
        "True"
    } else {
        "False"
    }
}

async fn cmd_members(action: String, name: Option<String>) {
    let db = pool_db();
    if action == "remove" {
        println!(
            "{}",
            if db.remove_member(&name.unwrap_or_default()) {
                "removed"
            } else {
                "no such member"
            }
        );
        return;
    }
    match pool_state().await {
        Some(st) => st["members"]
            .as_array()
            .into_iter()
            .flatten()
            .for_each(|m| println!("{}", fmt_member(m))),
        None => db.members().iter().for_each(|m| {
            println!(
                "  {:<16} {}  {}  (pool not running)",
                m.name,
                m.url,
                if m.own { "own" } else { "" }
            )
        }),
    }
}

async fn cmd_leave() {
    let mut cfg: AgentCfg =
        read_json_file(&agent_file()).unwrap_or_else(|| die("this machine has not joined a pool"));
    cfg.left = true;
    save_json(&agent_file(), &cfg);
    if control("/barnraise/control/leave", true).await.is_err() {
        notify_pool_leave(&cfg).await; // agent not running: tell the pool ourselves
    }
    println!("left the pool: this machine no longer serves any request.");
}

async fn cmd_pause(act: &str) {
    let s = control(&format!("/barnraise/control/{act}"), true)
        .await
        .unwrap_or_else(|e| die(format!("agent not reachable: {e}")));
    println!(
        "{} - {}",
        if act == "pause" { "paused" } else { "resumed" },
        s["reason"].as_str().unwrap_or("None")
    );
}

fn cmd_keys(action: &str, name: Option<String>, k: NewKey) {
    let db = pool_db();
    match action {
        "create" => {
            let Some(name) = name.filter(|n| valid_name(n)) else {
                die("give a key name: keys create NAME")
            };
            let secret = db
                .create_key(&name, k)
                .unwrap_or_else(|e| die(format!("error: {e}")));
            println!("{secret}");
            eprintln!("shown once; only its hash is stored.");
        }
        "revoke" => println!(
            "{}",
            if db.revoke_key(&name.unwrap_or_default()) {
                "revoked"
            } else {
                "no such active key"
            }
        ),
        _ => {
            println!(
                "{:<4}{:<16}{:>13}{:>10}  quota (tok/req)  flags",
                "id", "name", "tokens today", "req today"
            );
            for k in db.keys_with_usage() {
                let flags = format!(
                    "{}{}",
                    if k.revoked { "revoked " } else { "" },
                    if k.keep_local { "keep-local" } else { "" }
                );
                let q = |n: i64| if n > 0 { n.to_string() } else { "-".into() };
                println!(
                    "{:<4}{:<16}{:>13}{:>10}  {}/{}  {}",
                    k.id,
                    k.name,
                    k.tokens_today,
                    k.requests_today,
                    q(k.daily_tokens),
                    q(k.daily_requests),
                    flags
                );
            }
        }
    }
}

async fn cmd_discover(seconds: f64) {
    if !discover::available() {
        die("mDNS support was not compiled in: cargo install --features mdns");
    }
    for kind in ["pool", "agent"] {
        let found = tokio::task::spawn_blocking(move || discover::browse(kind, seconds))
            .await
            .unwrap_or_default();
        for s in found {
            println!("{kind:<6} {:<16} {}:{}", s.name, s.host, s.port);
        }
    }
    println!(
        "(this machine's LAN address: {})",
        lan_ip().unwrap_or_else(|| "none".into())
    );
}

pub async fn main() {
    let cli = Cli::parse();
    if let Some(h) = &cli.home {
        // SAFETY: single-threaded at this point (before any task is spawned).
        unsafe { std::env::set_var("BARNRAISE_HOME", h) };
    }
    match cli.cmd {
        Cmd::Init { name, force } => cmd_init(name, force),
        Cmd::Invite {
            own,
            uses,
            hours,
            url,
            discover,
        } => cmd_invite(own, uses, hours, url, discover),
        Cmd::Serve {
            bind,
            port,
            dashboard_port,
            timeout,
            no_mdns,
        } => cmd_serve(bind, port, dashboard_port, timeout, no_mdns).await,
        Cmd::Join {
            code,
            name,
            models,
            all_models,
            backend,
            kind,
            max_concurrent,
            idle_only,
            schedule,
            host,
            port,
            advertise,
            force,
        } => cmd_join(JoinArgs {
            code,
            name,
            models,
            all_models,
            backend,
            kind,
            max_concurrent,
            idle_only,
            schedule,
            host,
            port,
            advertise,
            force,
        }),
        Cmd::Agent {
            host,
            port,
            no_mdns,
        } => cmd_agent(host, port, no_mdns).await,
        Cmd::Status => cmd_status().await,
        Cmd::Members { action, name } => cmd_members(action, name).await,
        Cmd::Leave => cmd_leave().await,
        Cmd::Pause => cmd_pause("pause").await,
        Cmd::Resume => cmd_pause("resume").await,
        Cmd::Keys {
            action,
            name,
            daily_tokens,
            daily_requests,
            max_concurrent,
            keep_local,
        } => cmd_keys(
            &action,
            name,
            NewKey {
                daily_tokens,
                daily_requests,
                max_concurrent,
                keep_local,
            },
        ),
        Cmd::Discover { seconds } => cmd_discover(seconds).await,
    }
}
