//! Short join codes: a 12-character code the pool owner reads out or shows, valid for 15 minutes
//! and one use, that lets a machine fetch the long invite without typing it.
//!
//! Why a short code is safe enough (the arithmetic is in docs/specs/12-app.md):
//! - 12 symbols from a 32-symbol alphabet is 60 bits.
//! - The member never sends the code. It proves it knows it with an HMAC bound to the pool
//!   certificate fingerprint it actually connected to, so a machine-in-the-middle cannot relay
//!   the proof to the real pool, and cannot fake the pool's answer (it carries a tag the same way).
//! - The pool allows 30 wrong guesses in total, then burns every open code; each address is also
//!   rate limited by the pool's guard.

use crate::tls;
use crate::util::*;
use std::time::{Duration, Instant};

const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const LIFETIME_SECS: u64 = 15 * 60;
/// 15 minutes; `BARNRAISE_JOIN_TTL_SECS` shortens it (for tests only: the owner's own environment).
pub fn lifetime() -> Duration {
    let secs = std::env::var("BARNRAISE_JOIN_TTL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|s| (1..=LIFETIME_SECS).contains(s))
        .unwrap_or(LIFETIME_SECS);
    Duration::from_secs(secs)
}

pub const MAX_FAILS: u32 = 30;

/// A fresh code, shown as `XXXX-XXXX-XXXX`.
pub fn generate() -> String {
    let mut b = [0u8; 12];
    getrandom::fill(&mut b).expect("system randomness");
    let s: Vec<char> = b
        .iter()
        .map(|x| ALPHABET[(*x & 31) as usize] as char)
        .collect();
    s.chunks(4)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("-")
}

/// Upper-case, drop dashes and spaces; `None` unless it is 12 symbols of the alphabet.
pub fn normalize(s: &str) -> Option<String> {
    let n: String = s
        .chars()
        .filter(|c| !matches!(c, '-' | ' '))
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (n.len() == 12 && n.bytes().all(|b| ALPHABET.contains(&b))).then_some(n)
}

fn req_mac(code: &str, nonce: &str, fp: &str) -> String {
    hmac_hex(
        code.as_bytes(),
        format!("barnraise-join-v1|req|{nonce}|{fp}").as_bytes(),
    )
}

fn resp_tag(code: &str, nonce_m: &str, nonce_p: &str, fp: &str, invite: &str) -> String {
    hmac_hex(
        code.as_bytes(),
        format!("barnraise-join-v1|resp|{nonce_m}|{nonce_p}|{fp}|{invite}").as_bytes(),
    )
}

struct Entry {
    code: String,
    invite: String,
    expires: Instant,
}

/// The pool's open codes (memory only: a restart voids them).
#[derive(Default)]
pub struct Codes {
    open: Vec<Entry>,
    fails: u32,
}

/// What the pool answers a valid proof with.
pub struct Reply {
    pub nonce: String,
    pub invite: String,
    pub tag: String,
}

impl Codes {
    /// Make a code for `invite`. A new code starts a fresh guess budget.
    pub fn issue(&mut self, invite: String) -> String {
        let code = generate();
        self.open.retain(|e| e.expires > Instant::now());
        self.fails = 0;
        self.open.push(Entry {
            code: normalize(&code).unwrap_or_default(),
            invite,
            expires: Instant::now() + lifetime(),
        });
        code
    }

    pub fn open_count(&mut self) -> usize {
        self.open.retain(|e| e.expires > Instant::now());
        self.open.len()
    }

    /// Check a member's proof against every open code. One use: a match removes the code.
    /// `None` for anything else, and the wrong guess counts against everyone.
    pub fn redeem(&mut self, nonce_m: &str, mac: &str, own_fp: &str) -> Option<Reply> {
        self.open.retain(|e| e.expires > Instant::now());
        let hit = self
            .open
            .iter()
            .position(|e| same(&req_mac(&e.code, nonce_m, own_fp), mac));
        let Some(i) = hit else {
            self.fails += 1;
            if self.fails >= MAX_FAILS {
                self.open.clear(); // too many guesses: burn every open code
                self.fails = 0;
            }
            return None;
        };
        let e = self.open.remove(i);
        let nonce = new_secret("n_");
        let tag = resp_tag(&e.code, nonce_m, &nonce, own_fp, &e.invite);
        Some(Reply {
            nonce,
            invite: e.invite,
            tag,
        })
    }
}

/// Member side: prove the code to the pool at `url`, get the long invite back.
/// The certificate that answers is the one the proof is bound to and the one pinned afterwards.
pub async fn fetch(url: &str, code: &str) -> Result<String, String> {
    let code =
        normalize(code).ok_or("a join code is 12 letters and digits, like ABCD-EFGH-JKMN")?;
    if !url.starts_with("https://") {
        return Err("the pool address must start with https://".into());
    }
    let (host, port) = split_url(url)?;
    let fp = tls::peer_fingerprint(&host, port)
        .await
        .map_err(|e| format!("cannot reach the pool at {url}: {e}"))?;
    let nonce = new_secret("n_");
    let client = tls::pinned_reqwest(&fp, 5.0, 10.0)?;
    let r = client
        .post(format!("{url}/pool/join-code"))
        .json(&serde_json::json!({"nonce": nonce, "mac": req_mac(&code, &nonce, &fp)}))
        .send()
        .await
        .map_err(|e| format!("cannot reach the pool at {url}: {e}"))?;
    if r.status() != 200 {
        return Err("the pool did not accept that code (wrong, already used or expired)".into());
    }
    let d: serde_json::Value = r.json().await.map_err(|e| e.to_string())?;
    let (nonce_p, invite, tag) = (
        d["nonce"].as_str().unwrap_or(""),
        d["invite"].as_str().unwrap_or(""),
        d["tag"].as_str().unwrap_or(""),
    );
    if !same(&resp_tag(&code, &nonce, nonce_p, &fp, invite), tag) {
        return Err("the answer did not prove it came from the pool that owns the code".into());
    }
    let inv = decode_invite(invite)?;
    if !same(&inv.fp, &fp) {
        return Err("the invite does not match the pool certificate".into());
    }
    Ok(invite.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_twelve_symbols_and_normalise() {
        let c = generate();
        assert_eq!(c.len(), 14);
        assert_eq!(
            normalize(&c.to_lowercase()).as_deref(),
            Some(c.replace('-', "").as_str())
        );
        assert!(normalize("ABCD-EFGH-JKM").is_none());
        assert!(
            normalize("ABCD-EFGH-JKM0").is_none(),
            "0 is not in the alphabet"
        );
        assert_ne!(generate(), generate());
    }

    fn proof(code: &str, nonce: &str, fp: &str) -> String {
        req_mac(&normalize(code).unwrap(), nonce, fp)
    }

    #[test]
    fn a_code_works_once_and_only_for_the_certificate_it_was_bound_to() {
        let mut c = Codes::default();
        let code = c.issue("br1_invite".into());
        assert_eq!(c.open_count(), 1);
        // a proof made for another certificate (a machine in the middle) does not open it
        assert!(
            c.redeem("n1", &proof(&code, "n1", "mitm-fp"), "real-fp")
                .is_none()
        );
        let r = c
            .redeem("n1", &proof(&code, "n1", "real-fp"), "real-fp")
            .expect("valid proof");
        assert_eq!(r.invite, "br1_invite");
        assert_eq!(
            r.tag,
            resp_tag(
                &normalize(&code).unwrap(),
                "n1",
                &r.nonce,
                "real-fp",
                "br1_invite"
            )
        );
        // single use
        assert!(
            c.redeem("n1", &proof(&code, "n1", "real-fp"), "real-fp")
                .is_none()
        );
    }

    #[test]
    fn too_many_wrong_guesses_burn_every_open_code() {
        let mut c = Codes::default();
        let code = c.issue("br1_invite".into());
        for i in 0..MAX_FAILS {
            assert!(
                c.redeem("n", &proof("AAAA-AAAA-AAAA", &format!("n{i}"), "fp"), "fp")
                    .is_none()
            );
        }
        assert_eq!(c.open_count(), 0);
        assert!(
            c.redeem("n", &proof(&code, "n", "fp"), "fp").is_none(),
            "even the right code is gone"
        );
    }

    #[test]
    fn expired_codes_do_not_work() {
        let mut c = Codes::default();
        let code = c.issue("br1_invite".into());
        c.open[0].expires = Instant::now() - Duration::from_secs(1);
        assert!(c.redeem("n", &proof(&code, "n", "fp"), "fp").is_none());
    }

    #[test]
    fn four_words_from_a_fingerprint() {
        let w = fp_words(&format!("0123456789ab{}", "0".repeat(52)));
        assert_eq!(w.split(' ').count(), 4);
        assert_eq!(
            fp_words(&format!("0123456789ab{}", "f".repeat(52))),
            w,
            "only the first 48 bits"
        );
        assert_ne!(fp_words(&"1".repeat(64)), fp_words(&"2".repeat(64)));
        assert_eq!(fp_words("zz"), "");
    }
}
