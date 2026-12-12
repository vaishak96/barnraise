//! barnraise command line (same commands and flags as the Python implementation).

use crate::agent::{AgentCfg, agent_file, notify_pool_leave, run_agent};
use crate::db::{Db, NewKey};
use crate::guard::Limits;
use crate::tls::{self, Identity};
use crate::util::*;
use crate::{dashboard, discover, idle, pool, serve};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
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
        /// how long the code stays valid (default 1 hour)
        #[arg(long, default_value_t = 1.0)]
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
        /// serve the client API as plain HTTP; allowed on loopback only
        #[arg(long)]
        plain_http_loopback: bool,
        /// per-address requests per second (0 = off, default 100)
        #[arg(long, default_value_t = 100)]
        rate_limit: u32,
        /// jobs that may wait per key when every member is busy (default 64)
        #[arg(long, default_value_t = 64)]
        queue_cap: usize,
        /// longest a job waits for a free member, in seconds; 0 turns queueing off (default 60)
        #[arg(long, default_value_t = 60)]
        queue_wait: u64,
        /// most simultaneous connections (default 512)
        #[arg(long, default_value_t = 512)]
        max_connections: usize,
        /// run as a warm standby of this primary pool (its https address)
        #[arg(long, requires = "pin")]
        standby_of: Option<String>,
        /// certificate fingerprint of the primary pool (shown by its `serve`)
        #[arg(long)]
        pin: Option<String>,
        /// seconds between syncs from the primary (standby only)
        #[arg(long, default_value_t = 5)]
        sync_every: u64,
        /// seconds the primary must be unreachable before taking over (standby only)
        #[arg(long, default_value_t = 15)]
        takeover_after: u64,
    },
    /// manage warm standby pools (run on the primary)
    Standby {
        #[command(subcommand)]
        action: StandbyCmd,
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
        /// listen mode: the pool dials this machine (default is an outbound tunnel, no open port)
        #[arg(long)]
        listen: bool,
        /// take part in sharded models (llama.cpp RPC); off unless you say so
        #[arg(long)]
        allow_shard: bool,
        /// most memory (MB) this machine offers to a shard
        #[arg(long)]
        shard_mem: Option<u64>,
        /// path of llama.cpp's rpc-server (default: found on PATH)
        #[arg(long)]
        rpc_bin: Option<String>,
        /// use an rpc-server you already run on this loopback port
        #[arg(long)]
        rpc_port: Option<u16>,
        /// listen mode bind: lan (default), loopback, or an address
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
    /// make a new certificate for this pool or member
    RotateCert {
        /// rotate the pool's certificate
        #[arg(long)]
        pool: bool,
        /// rotate this member's certificate
        #[arg(long)]
        agent: bool,
        /// a fresh invite code, so the pool accepts the new certificate
        #[arg(long)]
        invite: Option<String>,
    },
    /// run one model split across several members (llama.cpp RPC; LAN only)
    Shard {
        #[command(subcommand)]
        action: ShardCmd,
    },
    /// list barnraise pools/agents visible on the LAN (mDNS)
    Discover {
        #[arg(long, default_value_t = 3.0)]
        seconds: f64,
    },
}

#[derive(Subcommand)]
enum StandbyCmd {
    /// let the standby with this certificate fingerprint copy this pool's state
    Approve {
        fp: String,
        /// the standby's https address, which new invites hand to members
        #[arg(long)]
        url: String,
    },
    /// stop a standby from syncing and drop it from new invites
    Revoke { fp: String },
    /// list approved standbys
    List,
}

#[derive(Subcommand)]
enum ShardCmd {
    /// start a shard of MODEL (a .gguf file on this machine)
    Start {
        model: String,
        /// comma list of member names (default: pick by free memory)
        #[arg(long)]
        members: Option<String>,
        /// name clients use for the model (default: the file name)
        #[arg(long)]
        name: Option<String>,
        /// path of llama-server (default: found on PATH)
        #[arg(long)]
        llama_server: Option<String>,
        /// memory (MB) the model needs, for the automatic pick
        #[arg(long)]
        need_mb: Option<u64>,
    },
    /// stop the shard and release the members
    Stop,
    /// show the shard
    Status,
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
    let port = cfg
        .port
        .map_or_else(|| split_url(&cfg.advertise).map(|x| x.1), Ok)?;
    // the control port speaks mutual TLS with this machine's own pinned certificate
    let me = Identity::load(&home(), "agent").ok_or("no agent certificate here")?;
    let c = tls::pinned_reqwest_mtls(&me.fp, &me, 5.0, 5.0)?;
    let url = format!("https://localhost:{port}{path}");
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
fn admin_token_path() -> std::path::PathBuf {
    home().join("admin-token")
}

/// The operator's shard-control token (created on first use, mode 600).
fn admin_token() -> String {
    let p = admin_token_path();
    if let Ok(t) = std::fs::read_to_string(&p)
        && !t.trim().is_empty()
    {
        return t.trim().to_string();
    }
    let t = new_secret("bra_admin_");
    std::fs::write(&p, &t).unwrap_or_else(|e| die(format!("cannot write {}: {e}", p.display())));
    set_mode(&p, 0o600);
    t
}

fn pool_identity() -> Identity {
    Identity::load_or_create(&home(), "pool", &tls::default_sans())
        .unwrap_or_else(|e| die(format!("pool certificate: {e}")))
}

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
    let id = pool_identity();
    println!("pool {name:?} created in {}", home().display());
    println!("certificate sha256: {}\n", id.fp);
    println!("Trust and privacy: {PRIVACY}\n");
    println!(
        "next:\n  barnraise keys create me          # an API key for yourself\n  barnraise serve                    # start the pool (HTTPS, loopback by default)\n  barnraise invite --own --url https://<lan-or-public-host>:8740   # invite a machine"
    );
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

fn cmd_invite(own: bool, uses: i64, hours: f64, url: Vec<String>, discover: bool) {
    let cfg = pool_cfg();
    let db = pool_db();
    let id = pool_identity();
    let mut urls = url;
    if urls.is_empty() && !discover {
        let host = resolve_bind(cfg["bind"].as_str().unwrap_or("loopback"), "127.0.0.1");
        urls = vec![format!("https://{host}:{}", cfg["port"])];
        if host.starts_with("127.") {
            eprintln!(
                "note: pool is bound to loopback, so only this machine can use this invite. Use --url https://<lan-or-public-host>:8740 (and serve --bind ...)."
            );
        }
    }
    for u in &urls {
        let (host, _) = split_url(u).unwrap_or_else(|e| die(e));
        if !u.starts_with("https://") && !is_loopback_host(&host) {
            die(format!(
                "refusing {u}: a pool address outside this machine must be https://"
            ));
        }
    }
    if !(hours > 0.0 && uses > 0) {
        die("--hours and --uses must be positive");
    }
    let secret = db
        .create_invite(uses, hours, own)
        .unwrap_or_else(|e| die(e));
    let backup = db.standbys().into_iter().next().map(|(fp, url)| Backup {
        urls: vec![url],
        fp,
    });
    println!(
        "{}",
        encode_invite_with(
            &urls,
            &secret,
            cfg["name"].as_str().unwrap_or(""),
            &id.fp,
            backup.as_ref()
        )
    );
}

fn cmd_standby(action: StandbyCmd) {
    let db = pool_db();
    match action {
        StandbyCmd::Approve { fp, url } => {
            if !tls::valid_fp(&fp) {
                die("fp must be the standby's 64-character certificate fingerprint");
            }
            if !url.starts_with("https://") {
                die("the standby's address must be https://");
            }
            db.approve_standby(&fp, &url).unwrap_or_else(|e| die(e));
            println!("approved. New invites carry this standby, so new members know both pools.");
            println!(
                "Existing members learn about it from a fresh invite: `barnraise rotate-cert --agent --invite CODE`, or join again."
            );
        }
        StandbyCmd::Revoke { fp } => println!(
            "{}",
            if db.revoke_standby(&fp) {
                "revoked"
            } else {
                "no such standby"
            }
        ),
        StandbyCmd::List => {
            for (fp, url) in db.standbys() {
                println!("{url}  {fp}");
            }
        }
    }
}

struct ServeArgs {
    bind: Option<String>,
    port: Option<u16>,
    dash: Option<u16>,
    timeout: f64,
    no_mdns: bool,
    plain: bool,
    rate: u32,
    queue: (usize, std::time::Duration),
    max_conns: usize,
    /// (primary url, primary fingerprint, sync every, takeover after)
    standby: Option<(String, String, std::time::Duration, std::time::Duration)>,
}

async fn cmd_serve(a: ServeArgs) {
    let ServeArgs {
        bind,
        port,
        dash,
        timeout,
        no_mdns,
        plain,
        rate,
        queue,
        max_conns,
        standby,
    } = a;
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
    if plain && !is_loopback_host(&host) {
        die(format!(
            "refusing plain HTTP on {host}: --plain-http-loopback only works on a loopback bind. Serve HTTPS (the default) for anything reachable from the network."
        ));
    }
    if host == "0.0.0.0" {
        eprintln!(
            "WARNING: binding 0.0.0.0 exposes the endpoint on every interface. Prefer --bind lan or a specific address."
        );
    }
    cfg["bind"] = json!(spec);
    cfg["port"] = json!(port);
    cfg["dashboard_port"] = json!(dash);
    save_json(&home().join("pool.json"), &cfg);
    let id = pool_identity();
    let listener = tokio::net::TcpListener::bind((host.as_str(), port))
        .await
        .unwrap_or_else(|e| die(format!("cannot bind {host}:{port}: {e}")));
    let dlistener = tokio::net::TcpListener::bind(("127.0.0.1", dash))
        .await
        .unwrap_or_else(|e| die(format!("cannot bind 127.0.0.1:{dash}: {e}")));
    let limits = Limits {
        rate_per_sec: rate,
        ..Limits::default()
    };
    let p = pool::Pool::new(db.clone(), id.clone(), timeout, pool::POLL_EVERY, limits);
    *p.admin_token.lock().unwrap_or_else(|e| e.into_inner()) = admin_token();
    p.set_queue(queue.0, queue.1);
    if let Some((url, fp, every, takeover)) = &standby {
        p.start_standby(url, fp, *every, *takeover);
    }
    p.start();
    if !no_mdns && !plain {
        pool::announce_pool(&p, &host, port);
    }
    let dpool = p.clone();
    tokio::spawn(async move {
        let _ = axum::serve(dlistener, dashboard::router(dpool, dash, !no_mdns)).await;
    });
    let scheme = if plain { "http" } else { "https" };
    println!(
        "pool {:?}: {scheme}://{host}:{port}/v1  dashboard: http://127.0.0.1:{dash}/",
        cfg["name"].as_str().unwrap_or("")
    );
    println!("certificate sha256: {}", id.fp);
    if standby.is_some() {
        println!(
            "STANDBY: syncing from the primary, serving clients only if the primary is lost. On the primary run:\n  barnraise standby approve {} --url {scheme}://<this-address>:{port}",
            id.fp
        );
    }
    if let Some(pin) = id.spki_pin() {
        println!(
            "curl pin: --pinnedpubkey '{pin}' --cacert <(cat {}/pool-cert.pem)",
            home().display()
        );
    }
    println!("{PRIVACY}");
    if plain {
        println!(
            "PLAIN HTTP on loopback: only this machine can reach the API; members cannot join over it except from this machine."
        );
    }
    if p.db.keys_with_usage().is_empty() {
        println!("no API keys yet: `barnraise keys create NAME`");
    }
    let opts = serve::Opts {
        max_conns,
        ..Default::default()
    };
    let mut server = pool::serve_api(&p, listener, plain, opts).unwrap_or_else(|e| die(e));
    let _ = tokio::signal::ctrl_c().await;
    p.stop();
    server.stop().await;
}

fn cmd_join(a: JoinArgs) {
    let inv = decode_invite(&a.code).unwrap_or_else(|e| die(format!("error: {e}")));
    if !tls::valid_fp(&inv.fp) {
        die(
            "this invite carries no certificate fingerprint: ask the pool owner for a new invite from a current barnraise",
        );
    }
    if a.models.is_none() && !a.all_models {
        die("choose what to share: --models a,b  or  --all-models");
    }
    let name = a.name.unwrap_or_else(hostname);
    if !valid_name(&name) {
        die("name: letters, digits, . _ - (max 40)");
    }
    let mode = if a.listen { "listen" } else { "tunnel" };
    if mode == "tunnel" && !inv.urls.iter().any(|u| u.starts_with("https://")) {
        die(
            "tunnel mode dials out over HTTPS, but this invite has no https pool address. Use --listen on a trusted LAN, or ask for an invite with --url https://...",
        );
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
    // a fresh certificate for every join: the pool pins it
    let id = Identity::generate(&tls::default_sans())
        .unwrap_or_else(|e| die(format!("certificate: {e}")));
    id.save(&home(), "agent")
        .unwrap_or_else(|e| die(format!("cannot save certificate: {e}")));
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
            .unwrap_or_else(|| format!("https://{host}:{}", a.port)),
        pool_urls: inv.urls,
        pool_name: inv.name.clone(),
        invite_secret: Some(inv.secret),
        host: Some(host.clone()),
        port: Some(a.port),
        left: false,
        paused: false,
        registered: false,
        timeout: None,
        pool_fp: inv.fp,
        mode: mode.into(),
        allow_shard: a.allow_shard,
        shard_mem: a.shard_mem,
        rpc_bin: a.rpc_bin,
        rpc_port: a.rpc_port,
        backup_urls: inv
            .backup
            .as_ref()
            .map(|b| b.urls.clone())
            .unwrap_or_default(),
        backup_fp: inv
            .backup
            .as_ref()
            .map(|b| b.fp.clone())
            .unwrap_or_default(),
        failover_after: 15,
    };
    save_json(&path, &cfg);
    println!(
        "joined config written for {name:?} (pool {}).",
        if inv.name.is_empty() { "?" } else { &inv.name }
    );
    println!("pool certificate sha256 (from the invite): {}", cfg.pool_fp);
    println!("this machine's certificate sha256: {}", id.fp);
    if mode == "tunnel" {
        println!(
            "start sharing with: barnraise agent   (dials out; no port is opened to the network)"
        );
    } else {
        println!(
            "start sharing with: barnraise agent   (binds {host}:{})",
            a.port
        );
    }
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
    listen: bool,
    allow_shard: bool,
    shard_mem: Option<u64>,
    rpc_bin: Option<String>,
    rpc_port: Option<u16>,
    host: String,
    port: u16,
    advertise: Option<String>,
    force: bool,
}

fn cmd_rotate(pool_side: bool, agent_side: bool, invite: Option<String>) {
    let has_pool = home().join("pool.json").exists();
    let has_agent = agent_file().exists();
    let pool_side = match (pool_side, agent_side) {
        (true, false) => true,
        (false, true) => false,
        (false, false) if has_pool != has_agent => has_pool,
        _ => die("say which one: rotate-cert --pool or rotate-cert --agent"),
    };
    let id = Identity::generate(&tls::default_sans()).unwrap_or_else(|e| die(e));
    if pool_side {
        id.save(&home(), "pool").unwrap_or_else(|e| die(e));
        println!("new pool certificate sha256: {}", id.fp);
        println!(
            "Restart `barnraise serve`. Every member pinned the old certificate: each one runs `barnraise rotate-cert --agent --invite <new invite>` (the invite carries the new fingerprint)."
        );
        return;
    }
    let mut cfg: AgentCfg =
        read_json_file(&agent_file()).unwrap_or_else(|| die("this machine has not joined a pool"));
    id.save(&home(), "agent").unwrap_or_else(|e| die(e));
    println!("new member certificate sha256: {}", id.fp);
    match invite {
        Some(code) => {
            let inv = decode_invite(&code).unwrap_or_else(|e| die(format!("error: {e}")));
            if !tls::valid_fp(&inv.fp) {
                die("that invite carries no certificate fingerprint");
            }
            cfg.pool_fp = inv.fp;
            cfg.pool_urls = inv.urls;
            cfg.invite_secret = Some(inv.secret);
            cfg.registered = false;
            save_json(&agent_file(), &cfg);
            println!(
                "restart `barnraise agent`: it re-registers and the pool pins the new certificate."
            );
        }
        None => println!(
            "The pool still pins the old certificate. Ask the pool owner for an invite and run `barnraise rotate-cert --agent --invite CODE`."
        ),
    }
}

async fn shard_call(act: &str, body: Value) -> Result<Value, String> {
    let cfg = pool_cfg();
    let port = cfg["dashboard_port"]
        .as_u64()
        .unwrap_or(DEFAULT_DASH as u64);
    let c = http_client(5.0, 30.0);
    let r = c
        .post(format!("http://127.0.0.1:{port}/api/shard/{act}"))
        .bearer_auth(admin_token())
        .json(&body)
        .send()
        .await
        .map_err(|_| "pool is not running (start `barnraise serve`)".to_string())?;
    let ok = r.status().is_success();
    let v: Value = r.json().await.map_err(|e| e.to_string())?;
    if ok {
        Ok(v)
    } else {
        Err(v["error"].as_str().unwrap_or("failed").to_string())
    }
}

async fn cmd_shard(action: ShardCmd) {
    let res = match action {
        ShardCmd::Start {
            model,
            members,
            name,
            llama_server,
            need_mb,
        } => {
            let members: Vec<String> = members
                .unwrap_or_default()
                .split(',')
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty())
                .collect();
            let model =
                std::fs::canonicalize(&model).map_or(model, |p| p.to_string_lossy().into_owned());
            shard_call("start", json!({"model": model, "alias": name, "members": members, "llama_server": llama_server, "need_mb": need_mb})).await
        }
        ShardCmd::Stop => shard_call("stop", json!({})).await,
        ShardCmd::Status => shard_call("status", json!({})).await,
    };
    match res {
        Ok(v) => println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default()),
        Err(e) => die(e),
    }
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
        if let Some(id) = Identity::load(&home(), "pool") {
            println!("  certificate sha256: {}", id.fp);
        }
        if let Some(sh) = st.as_ref().map(|s| &s["shard"]).filter(|s| !s.is_null()) {
            println!(
                "  shard {}: members {}, ready {}, failed {}",
                sh["model"], sh["members"], sh["ready"], sh["failed"]
            );
        }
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
        set_home(h.into());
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
            plain_http_loopback,
            rate_limit,
            queue_cap,
            queue_wait,
            max_connections,
            standby_of,
            pin,
            sync_every,
            takeover_after,
        } => {
            let queue = (queue_cap, std::time::Duration::from_secs(queue_wait));
            let standby = standby_of.zip(pin).map(|(u, f)| {
                if !tls::valid_fp(&f) || !u.starts_with("https://") {
                    die("--standby-of needs an https:// address and --pin the primary's 64-character fingerprint");
                }
                (u, f, std::time::Duration::from_secs(sync_every.max(1)), std::time::Duration::from_secs(takeover_after))
            });
            cmd_serve(ServeArgs {
                bind,
                port,
                dash: dashboard_port,
                timeout,
                no_mdns,
                plain: plain_http_loopback,
                rate: rate_limit,
                queue,
                max_conns: max_connections,
                standby,
            })
            .await
        }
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
            listen,
            allow_shard,
            shard_mem,
            rpc_bin,
            rpc_port,
            host,
            port,
            advertise,
            force,
        } => cmd_join(JoinArgs {
            listen,
            allow_shard,
            shard_mem,
            rpc_bin,
            rpc_port,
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
        Cmd::RotateCert {
            pool,
            agent,
            invite,
        } => cmd_rotate(pool, agent, invite),
        Cmd::Shard { action } => cmd_shard(action).await,
        Cmd::Standby { action } => cmd_standby(action),
        Cmd::Discover { seconds } => cmd_discover(seconds).await,
    }
}
