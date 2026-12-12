//! Small shared helpers: tokens, hashing, invites, state files, JSON errors, bind addresses.

use axum::Json;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use subtle::ConstantTimeEq;

pub const MAX_BODY: usize = 8 * 1024 * 1024;
/// How long a client may take to deliver a request body.
pub const BODY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// `^[A-Za-z0-9._-]{1,40}$`
pub fn valid_name(s: &str) -> bool {
    (1..=40).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

static HOME: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// `--home DIR` (set once, before any state is touched).
pub fn set_home(p: PathBuf) {
    let _ = HOME.set(p);
}

/// State directory: `--home`, else `$BARNRAISE_HOME`, else `~/.barnraise` (mode 700).
pub fn home() -> PathBuf {
    let p = HOME
        .get()
        .cloned()
        .or_else(|| std::env::var_os("BARNRAISE_HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".barnraise")))
        .unwrap_or_else(|| PathBuf::from(".barnraise"));
    let _ = std::fs::create_dir_all(&p);
    set_mode(&p, 0o700);
    p
}

#[cfg(unix)]
pub fn set_mode(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode));
}
#[cfg(not(unix))]
pub fn set_mode(_p: &Path, _mode: u32) {}

pub fn new_secret(prefix: &str) -> String {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("system randomness");
    format!("{prefix}{}", URL_SAFE_NO_PAD.encode(b))
}

pub fn sha_bytes(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// HMAC-SHA256 (RFC 2104), hex.
pub fn hmac_hex(key: &[u8], msg: &[u8]) -> String {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let pad = |x: u8| k.iter().map(|b| b ^ x).collect::<Vec<u8>>();
    let mut inner = Sha256::new();
    inner.update(pad(0x36));
    inner.update(msg);
    let mut outer = Sha256::new();
    outer.update(pad(0x5c));
    outer.update(inner.finalize());
    outer
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Four pronounceable words from the first 48 bits of a certificate fingerprint, for people to
/// compare out loud. Each word is consonant-vowel-consonant-vowel (12 bits). The full
/// fingerprint stays the thing that is actually checked.
pub fn fp_words(fp: &str) -> String {
    const C: &[u8; 16] = b"bdfghklmnprstvzj";
    const V: &[u8; 4] = b"aeio";
    let digits = fp.chars().take(12).collect::<Vec<_>>();
    if digits.len() < 12 || !digits.iter().all(char::is_ascii_hexdigit) {
        return String::new();
    }
    digits
        .chunks(3)
        .map(|g| {
            let n = g.iter().fold(0usize, |a, c| {
                (a << 4) | c.to_digit(16).unwrap_or(0) as usize
            });
            [
                C[n >> 8 & 15] as char,
                V[n >> 6 & 3] as char,
                C[n >> 2 & 15] as char,
                V[n & 3] as char,
            ]
            .iter()
            .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn sha(text: &str) -> String {
    sha_bytes(text.as_bytes())
}

/// Constant-time string comparison.
pub fn same(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

pub fn now_ts() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn read_json_file<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Atomic write, mode 600 (files hold tokens).
pub fn write_json_file<T: Serialize>(path: &Path, data: &T) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("f"),
        std::process::id()
    ));
    std::fs::write(&tmp, serde_json::to_vec_pretty(data)?)?;
    set_mode(&tmp, 0o600);
    std::fs::rename(&tmp, path)
}

// ---- invites ------------------------------------------------------------
#[derive(Debug, PartialEq, Eq)]
pub struct Invite {
    pub urls: Vec<String>,
    pub secret: String,
    pub name: String,
    /// SHA-256 fingerprint of the pool's certificate, bound into the invite ("" in old invites).
    pub fp: String,
    /// A warm standby pool: its addresses and certificate fingerprint.
    pub backup: Option<Backup>,
    /// Models the pool owner would like this machine to share (a hint, never a rule).
    pub want: Vec<String>,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Backup {
    pub urls: Vec<String>,
    pub fp: String,
}

pub fn encode_invite(urls: &[String], secret: &str, pool_name: &str, fp: &str) -> String {
    encode_invite_with(urls, secret, pool_name, fp, None)
}

pub fn encode_invite_with(
    urls: &[String],
    secret: &str,
    pool_name: &str,
    fp: &str,
    backup: Option<&Backup>,
) -> String {
    encode_invite_full(urls, secret, pool_name, fp, backup, &[])
}

pub fn encode_invite_full(
    urls: &[String],
    secret: &str,
    pool_name: &str,
    fp: &str,
    backup: Option<&Backup>,
    want: &[String],
) -> String {
    let mut v = serde_json::json!({"u": urls, "s": secret, "n": pool_name, "f": fp});
    if !want.is_empty() {
        v["m"] = serde_json::json!(want);
    }
    if let Some(b) = backup {
        v["b"] = serde_json::json!({"u": b.urls, "f": b.fp});
    }
    format!("br1_{}", URL_SAFE_NO_PAD.encode(v.to_string()))
}

pub fn decode_invite(code: &str) -> Result<Invite, String> {
    let code = code.trim();
    let body = code
        .strip_prefix("br1_")
        .ok_or("not a barnraise invite (expected br1_...)")?;
    let damaged = || "invite code is damaged".to_string();
    let body = body.trim_end_matches('=');
    let raw = URL_SAFE_NO_PAD.decode(body).map_err(|_| damaged())?;
    let v: serde_json::Value = serde_json::from_slice(&raw).map_err(|_| damaged())?;
    let secret = v["s"].as_str().ok_or_else(damaged)?.to_string();
    let urls = v["u"]
        .as_array()
        .ok_or_else(damaged)?
        .iter()
        .map(|u| {
            u.as_str()
                .map(String::from)
                .unwrap_or_else(|| u.to_string())
        })
        .collect();
    let name = v["n"].as_str().unwrap_or("").to_string();
    let fp = v["f"].as_str().unwrap_or("").to_string();
    let backup = v.get("b").and_then(|b| {
        let urls: Vec<String> = b["u"]
            .as_array()?
            .iter()
            .filter_map(|u| u.as_str().map(String::from))
            .collect();
        Some(Backup {
            urls,
            fp: b["f"].as_str()?.to_string(),
        })
    });
    let want = v["m"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| m.as_str().filter(|m| m.len() <= 200).map(String::from))
                .take(8)
                .collect()
        })
        .unwrap_or_default();
    Ok(Invite {
        urls,
        secret,
        name,
        fp,
        backup,
        want,
    })
}

// ---- addresses ------------------------------------------------------------
/// Address of the primary LAN interface (UDP connect sends no packets).
pub fn lan_ip() -> Option<String> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("10.255.255.255:9").ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() => Some(ip.to_string()),
        _ => None,
    }
}

/// Every non-loopback IPv4 address of this machine (from `ifconfig` or `ip`; the standard
/// library cannot list interfaces). Used to check that a local service is not reachable
/// from the network.
pub fn local_ips() -> Vec<IpAddr> {
    let mut out: Vec<IpAddr> = vec![];
    for (cmd, args) in [("ifconfig", vec![]), ("ip", vec!["-4", "-o", "addr"])] {
        let Ok(o) = std::process::Command::new(cmd).args(&args).output() else {
            continue;
        };
        let text = String::from_utf8_lossy(&o.stdout);
        let mut words = text.split_whitespace().peekable();
        while let Some(w) = words.next() {
            if w == "inet"
                && let Some(next) = words.peek()
                && let Ok(ip) = next
                    .split('/')
                    .next()
                    .unwrap_or("")
                    .parse::<std::net::Ipv4Addr>()
                && !ip.is_loopback()
            {
                out.push(IpAddr::V4(ip));
            }
        }
    }
    if let Some(ip) = lan_ip().and_then(|s| s.parse().ok()) {
        out.push(ip);
    }
    out.sort();
    out.dedup();
    out
}

/// 'lan' -> LAN interface address, 'loopback' -> 127.0.0.1, else the literal address.
pub fn resolve_bind(spec: &str, default: &str) -> String {
    match spec {
        "lan" => lan_ip().unwrap_or_else(|| default.to_string()),
        "loopback" | "local" => "127.0.0.1".into(),
        other => other.into(),
    }
}

/// Split `http(s)://host[:port]` into (host, port).
pub fn split_url(url: &str) -> Result<(String, u16), String> {
    let bad = || format!("bad url: {url:?}");
    let (scheme, rest) = url.split_once("://").ok_or_else(bad)?;
    let default = match scheme {
        "http" => 80,
        "https" => 443,
        _ => return Err(bad()),
    };
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    let auth = auth.rsplit_once('@').map_or(auth, |(_, h)| h);
    if auth.is_empty() {
        return Err(bad());
    }
    if let Some(v6) = auth.strip_prefix('[') {
        let (h, tail) = v6.split_once(']').ok_or_else(bad)?;
        let port = match tail.strip_prefix(':') {
            Some(p) => p.parse().map_err(|_| bad())?,
            None => default,
        };
        return Ok((h.to_string(), port));
    }
    match auth.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() => Ok((h.to_string(), p.parse().map_err(|_| bad())?)),
        Some(_) => Err(bad()),
        None => Ok((auth.to_string(), default)),
    }
}

pub fn is_loopback(addr: &SocketAddr) -> bool {
    addr.ip().to_canonical().is_loopback()
}

// ---- HTTP helpers -------------------------------------------------------
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
    /// Seconds for a `Retry-After` header (503 and 429 answers that are worth retrying).
    pub retry_after: Option<u32>,
}

impl ApiError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            message: message.into(),
            retry_after: None,
        }
    }

    pub fn retry_after(mut self, secs: u32) -> Self {
        self.retry_after = Some(secs);
        self
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut r = (
            self.status,
            Json(serde_json::json!({"error": {"message": self.message}})),
        )
            .into_response();
        if let Some(n) = self.retry_after {
            r.headers_mut().insert("retry-after", n.into());
        }
        r
    }
}

pub type ApiResult = Result<Response, ApiError>;

pub fn json_response(status: u16, v: &serde_json::Value) -> Response {
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
        [("content-type", "application/json")],
        v.to_string(),
    )
        .into_response()
}

pub fn bearer(h: &HeaderMap) -> String {
    let v = h
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if v.len() > 7 && v[..7].eq_ignore_ascii_case("bearer ") {
        v[7..].trim().to_string()
    } else {
        String::new()
    }
}

pub fn header<'a>(h: &'a HeaderMap, name: &str) -> &'a str {
    h.get(name).and_then(|v| v.to_str().ok()).unwrap_or("")
}

/// Read a request body, refusing anything over `cap` bytes (checked on Content-Length first).
pub async fn read_body(
    headers: &HeaderMap,
    body: axum::body::Body,
    cap: usize,
) -> Result<bytes::Bytes, ApiError> {
    if let Some(v) = headers.get("content-length") {
        match v.to_str().ok().and_then(|s| s.trim().parse::<i64>().ok()) {
            None => return Err(ApiError::new(400, "bad Content-Length")),
            Some(n) if n < 0 || n as usize > cap => {
                return Err(ApiError::new(413, format!("body over {cap} bytes")));
            }
            _ => {}
        }
    }
    // a client that stops sending mid-body is cut off (slowloris)
    match tokio::time::timeout(BODY_TIMEOUT, axum::body::to_bytes(body, cap)).await {
        Ok(Ok(b)) => Ok(b),
        Ok(Err(_)) => Err(ApiError::new(413, format!("body over {cap} bytes"))),
        Err(_) => Err(ApiError::new(408, "request body too slow")),
    }
}

/// JSON-only bodies: Content-Type must be application/json, the body an object.
pub async fn read_json(
    headers: &HeaderMap,
    body: axum::body::Body,
    cap: usize,
) -> Result<serde_json::Map<String, serde_json::Value>, ApiError> {
    let ctype = header(headers, "content-type")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if ctype != "application/json" {
        return Err(ApiError::new(415, "Content-Type must be application/json"));
    }
    let raw = read_body(headers, body, cap).await?;
    let v: serde_json::Value = if raw.is_empty() {
        serde_json::json!({})
    } else {
        serde_json::from_slice(&raw).map_err(|_| ApiError::new(400, "invalid JSON"))?
    };
    match v {
        serde_json::Value::Object(m) => Ok(m),
        _ => Err(ApiError::new(400, "JSON object expected")),
    }
}

/// HTTP client for hops inside a pool: no proxies from the environment, bounded connect time.
pub fn http_client(connect_secs: f64, read_secs: f64) -> reqwest::Client {
    crate::tls::init();
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(std::time::Duration::from_secs_f64(connect_secs))
        .read_timeout(std::time::Duration::from_secs_f64(read_secs))
        .build()
        .expect("http client")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_roundtrip_and_damage() {
        let code = encode_invite(
            &["https://10.0.0.5:8740".into()],
            "bri_x",
            "home",
            &"a".repeat(64),
        );
        assert_eq!(
            decode_invite(&code).unwrap(),
            Invite {
                urls: vec!["https://10.0.0.5:8740".into()],
                secret: "bri_x".into(),
                name: "home".into(),
                fp: "a".repeat(64),
                backup: None,
                want: vec![],
            }
        );
        let b = Backup {
            urls: vec!["https://10.0.0.6:8740".into()],
            fp: "b".repeat(64),
        };
        let with = encode_invite_with(
            &["https://10.0.0.5:8740".into()],
            "bri_x",
            "home",
            &"a".repeat(64),
            Some(&b),
        );
        assert_eq!(decode_invite(&with).unwrap().backup, Some(b));
        for bad in ["nope", "br1_@@@", "br1_e30"] {
            assert!(decode_invite(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn python_invites_decode() {
        // produced by the Python implementation: {"u":["http://a:1"],"s":"bri_s","n":"p"}
        let code = "br1_eyJ1IjpbImh0dHA6Ly9hOjEiXSwicyI6ImJyaV9zIiwibiI6InAifQ";
        let i = decode_invite(code).unwrap();
        assert_eq!(
            (i.secret.as_str(), i.fp.as_str()),
            ("bri_s", ""),
            "old invites carry no fingerprint"
        );
    }

    #[test]
    fn names_and_urls() {
        assert!(
            valid_name("a.b_c-9")
                && !valid_name("")
                && !valid_name("a b")
                && !valid_name(&"x".repeat(41))
        );
        assert_eq!(
            split_url("http://127.0.0.1:8740").unwrap(),
            ("127.0.0.1".into(), 8740)
        );
        assert_eq!(split_url("https://h").unwrap(), ("h".into(), 443));
        assert!(split_url("ftp://h").is_err() && split_url("nonsense").is_err());
    }

    #[test]
    fn secrets_and_hashes() {
        let s = new_secret("br-");
        assert!(s.starts_with("br-") && s.len() == 3 + 43);
        assert_eq!(sha("abc").len(), 64);
        assert!(same("a", "a") && !same("a", "b") && !same("a", "ab"));
    }

    #[test]
    fn bearer_parsing() {
        let mut h = HeaderMap::new();
        h.insert("authorization", "Bearer  tok ".parse().unwrap());
        assert_eq!(bearer(&h), "tok");
        h.insert("authorization", "Basic x".parse().unwrap());
        assert_eq!(bearer(&h), "");
    }
}
