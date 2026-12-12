//! Pool state in SQLite: members, hashed API keys, invites, usage ledger. No prompt text is stored.

use crate::util::{new_secret, now_ts, set_mode, sha};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT);
CREATE TABLE IF NOT EXISTS members(
  name TEXT PRIMARY KEY, url TEXT NOT NULL, token TEXT NOT NULL, own INTEGER NOT NULL DEFAULT 0,
  joined REAL NOT NULL, fp TEXT NOT NULL DEFAULT '');
CREATE TABLE IF NOT EXISTS keys(
  id INTEGER PRIMARY KEY, name TEXT UNIQUE NOT NULL, hash TEXT UNIQUE NOT NULL,
  daily_tokens INTEGER NOT NULL DEFAULT 0, daily_requests INTEGER NOT NULL DEFAULT 0,
  max_concurrent INTEGER NOT NULL DEFAULT 4, keep_local INTEGER NOT NULL DEFAULT 0,
  revoked INTEGER NOT NULL DEFAULT 0, created REAL NOT NULL);
CREATE TABLE IF NOT EXISTS invites(
  id INTEGER PRIMARY KEY, hash TEXT UNIQUE NOT NULL, expires REAL NOT NULL,
  uses_left INTEGER NOT NULL, own INTEGER NOT NULL DEFAULT 0, created REAL NOT NULL);
CREATE TABLE IF NOT EXISTS usage(
  id INTEGER PRIMARY KEY, ts REAL NOT NULL, key_id INTEGER, member TEXT, model TEXT,
  prompt_tokens INTEGER, completion_tokens INTEGER, ms INTEGER, status INTEGER,
  estimated INTEGER NOT NULL DEFAULT 0);
CREATE INDEX IF NOT EXISTS usage_key_ts ON usage(key_id, ts);
CREATE TABLE IF NOT EXISTS queue_log(
  id INTEGER PRIMARY KEY, ts REAL NOT NULL, key_id INTEGER, kind TEXT, outcome TEXT, wait_ms INTEGER);
";

/// Start of the current UTC day (unix seconds).
pub fn day_start(now: f64) -> f64 {
    (now / 86400.0).floor() * 86400.0
}

#[derive(Debug, Clone)]
pub struct Member {
    pub name: String,
    pub url: String,
    pub token: String,
    pub own: bool,
    /// SHA-256 of the member's pinned certificate (hex).
    pub fp: String,
}

#[derive(Debug, Clone)]
pub struct Key {
    pub id: i64,
    pub name: String,
    pub daily_tokens: i64,
    pub daily_requests: i64,
    pub max_concurrent: i64,
    pub keep_local: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct KeyUsage {
    pub id: i64,
    pub name: String,
    pub daily_tokens: i64,
    pub daily_requests: i64,
    pub max_concurrent: i64,
    pub keep_local: bool,
    pub revoked: bool,
    pub created: f64,
    pub tokens_today: i64,
    pub requests_today: i64,
    pub tokens_total: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct NewKey {
    pub daily_tokens: i64,
    pub daily_requests: i64,
    pub max_concurrent: i64,
    pub keep_local: bool,
}

impl Default for NewKey {
    fn default() -> Self {
        Self {
            daily_tokens: 0,
            daily_requests: 0,
            max_concurrent: 4,
            keep_local: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Default)]
pub struct Served {
    pub requests: i64,
    pub tokens: i64,
}

pub struct Usage<'a> {
    pub key_id: i64,
    pub member: &'a str,
    pub model: &'a str,
    pub prompt: i64,
    pub completion: i64,
    pub ms: i64,
    pub status: i64,
    pub estimated: bool,
}

pub struct Db {
    pub path: PathBuf,
    conn: Mutex<Connection>,
}

type R<T> = rusqlite::Result<T>;

impl Db {
    pub fn open(path: &Path) -> R<Db> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        conn.execute_batch(SCHEMA)?;
        // databases created by the Python version have no `fp` column
        let has_fp: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('members') WHERE name='fp'")?
            .exists([])?;
        if !has_fp {
            conn.execute(
                "ALTER TABLE members ADD COLUMN fp TEXT NOT NULL DEFAULT ''",
                [],
            )?;
        }
        set_mode(path, 0o600);
        Ok(Db {
            path: path.to_path_buf(),
            conn: Mutex::new(conn),
        })
    }

    fn c(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    // meta
    pub fn get_meta(&self, k: &str) -> Option<String> {
        self.c()
            .query_row("SELECT v FROM meta WHERE k=?", [k], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    pub fn set_meta(&self, k: &str, v: &str) -> R<()> {
        self.c().execute(
            "INSERT INTO meta VALUES(?,?) ON CONFLICT(k) DO UPDATE SET v=excluded.v",
            [k, v],
        )?;
        Ok(())
    }

    // members
    fn member_row(r: &rusqlite::Row) -> R<Member> {
        Ok(Member {
            name: r.get("name")?,
            url: r.get("url")?,
            token: r.get("token")?,
            own: r.get::<_, i64>("own")? != 0,
            fp: r.get("fp")?,
        })
    }

    pub fn members(&self) -> Vec<Member> {
        let c = self.c();
        let Ok(mut st) = c.prepare("SELECT * FROM members ORDER BY joined") else {
            return vec![];
        };
        st.query_map([], Self::member_row)
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    pub fn member(&self, name: &str) -> Option<Member> {
        self.c()
            .query_row(
                "SELECT * FROM members WHERE name=?",
                [name],
                Self::member_row,
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn upsert_member(&self, m: &Member) -> R<()> {
        self.c().execute(
            "INSERT INTO members(name,url,token,own,joined,fp) VALUES(?,?,?,?,?,?) \
             ON CONFLICT(name) DO UPDATE SET url=excluded.url, token=excluded.token, fp=excluded.fp",
            params![m.name, m.url, m.token, m.own as i64, now_ts(), m.fp],
        )?;
        Ok(())
    }

    /// Is `fp` the pinned certificate of any member? (TLS client-certificate check.)
    pub fn has_member_fp(&self, fp: &str) -> bool {
        !fp.is_empty()
            && self
                .c()
                .query_row("SELECT 1 FROM members WHERE fp=?", [fp], |_| Ok(()))
                .optional()
                .ok()
                .flatten()
                .is_some()
    }

    pub fn remove_member(&self, name: &str) -> bool {
        self.c()
            .execute("DELETE FROM members WHERE name=?", [name])
            .map(|n| n > 0)
            .unwrap_or(false)
    }

    // invites
    pub fn create_invite(&self, uses: i64, hours: f64, own: bool) -> R<String> {
        let secret = new_secret("bri_");
        let now = now_ts();
        self.c().execute(
            "INSERT INTO invites(hash,expires,uses_left,own,created) VALUES(?,?,?,?,?)",
            params![sha(&secret), now + hours * 3600.0, uses, own as i64, now],
        )?;
        Ok(secret)
    }

    /// Atomically spend one use of a valid invite; returns `Some(own)` or `None`.
    pub fn consume_invite(&self, secret: &str) -> Option<bool> {
        let mut c = self.c();
        let tx = c
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .ok()?;
        let row: Option<(i64, i64)> = tx
            .query_row(
                "SELECT id, own FROM invites WHERE hash=? AND uses_left>0 AND expires>?",
                params![sha(secret), now_ts()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()?;
        let (id, own) = row?;
        tx.execute("UPDATE invites SET uses_left=uses_left-1 WHERE id=?", [id])
            .ok()?;
        tx.commit().ok()?;
        Some(own != 0)
    }

    // keys
    pub fn create_key(&self, name: &str, k: NewKey) -> R<String> {
        let secret = new_secret("br-");
        self.c().execute(
            "INSERT INTO keys(name,hash,daily_tokens,daily_requests,max_concurrent,keep_local,created) \
             VALUES(?,?,?,?,?,?,?)",
            params![name, sha(&secret), k.daily_tokens, k.daily_requests, k.max_concurrent, k.keep_local as i64, now_ts()],
        )?;
        Ok(secret)
    }

    pub fn key_by_secret(&self, secret: &str) -> Option<Key> {
        self.c()
            .query_row(
                "SELECT id,name,daily_tokens,daily_requests,max_concurrent,keep_local FROM keys \
                 WHERE hash=? AND revoked=0",
                [sha(secret)],
                |r| {
                    Ok(Key {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        daily_tokens: r.get(2)?,
                        daily_requests: r.get(3)?,
                        max_concurrent: r.get(4)?,
                        keep_local: r.get::<_, i64>(5)? != 0,
                    })
                },
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn revoke_key(&self, ident: &str) -> bool {
        let id: i64 = if ident.bytes().all(|b| b.is_ascii_digit()) && !ident.is_empty() {
            ident.parse().unwrap_or(-1)
        } else {
            -1
        };
        self.c()
            .execute(
                "UPDATE keys SET revoked=1 WHERE (name=? OR id=?) AND revoked=0",
                params![ident, id],
            )
            .map(|n| n > 0)
            .unwrap_or(false)
    }

    pub fn keys_with_usage(&self) -> Vec<KeyUsage> {
        let since = day_start(now_ts());
        let c = self.c();
        let Ok(mut st) = c.prepare(
            "SELECT k.id,k.name,k.daily_tokens,k.daily_requests,k.max_concurrent,k.keep_local,\
             k.revoked,k.created,\
             COALESCE(SUM(CASE WHEN u.ts>=?1 THEN u.prompt_tokens+u.completion_tokens END),0),\
             COUNT(CASE WHEN u.ts>=?1 THEN 1 END),\
             COALESCE(SUM(u.prompt_tokens+u.completion_tokens),0) \
             FROM keys k LEFT JOIN usage u ON u.key_id=k.id GROUP BY k.id ORDER BY k.id",
        ) else {
            return vec![];
        };
        st.query_map([since], |r| {
            Ok(KeyUsage {
                id: r.get(0)?,
                name: r.get(1)?,
                daily_tokens: r.get(2)?,
                daily_requests: r.get(3)?,
                max_concurrent: r.get(4)?,
                keep_local: r.get::<_, i64>(5)? != 0,
                revoked: r.get::<_, i64>(6)? != 0,
                created: r.get(7)?,
                tokens_today: r.get(8)?,
                requests_today: r.get(9)?,
                tokens_total: r.get(10)?,
            })
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    // ledger
    /// (tokens, requests) spent today by a key.
    pub fn usage_today(&self, key_id: i64) -> (i64, i64) {
        self.c()
            .query_row(
                "SELECT COALESCE(SUM(prompt_tokens+completion_tokens),0), COUNT(*) \
                 FROM usage WHERE key_id=? AND ts>=?",
                params![key_id, day_start(now_ts())],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap_or((0, 0))
    }

    pub fn record_usage(&self, u: &Usage) {
        let _ = self.c().execute(
            "INSERT INTO usage(ts,key_id,member,model,prompt_tokens,completion_tokens,ms,status,estimated) \
             VALUES(?,?,?,?,?,?,?,?,?)",
            params![now_ts(), u.key_id, u.member, u.model, u.prompt, u.completion, u.ms, u.status, u.estimated as i64],
        );
    }

    /// One finished wait in the queue: outcome is `served`, `expired` or `cancelled`.
    pub fn record_queue(&self, key_id: i64, kind: &str, outcome: &str, wait_ms: i64) {
        let _ = self.c().execute(
            "INSERT INTO queue_log(ts,key_id,kind,outcome,wait_ms) VALUES(?,?,?,?,?)",
            params![now_ts(), key_id, kind, outcome, wait_ms],
        );
    }

    /// Queue outcomes today: (outcome, count).
    pub fn queue_counts_today(&self) -> HashMap<String, i64> {
        let c = self.c();
        let Ok(mut st) =
            c.prepare("SELECT outcome, COUNT(*) FROM queue_log WHERE ts>=? GROUP BY outcome")
        else {
            return HashMap::new();
        };
        st.query_map([day_start(now_ts())], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    pub fn served_by_member(&self) -> HashMap<String, Served> {
        let c = self.c();
        let Ok(mut st) = c.prepare(
            "SELECT member, COUNT(*), COALESCE(SUM(prompt_tokens+completion_tokens),0) \
             FROM usage WHERE status=200 GROUP BY member",
        ) else {
            return HashMap::new();
        };
        st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Served {
                    requests: r.get(1)?,
                    tokens: r.get(2)?,
                },
            ))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> (tempfile::TempDir, Db) {
        let d = tempfile::tempdir().unwrap();
        let db = Db::open(&d.path().join("pool.db")).unwrap();
        (d, db)
    }

    #[test]
    fn invites_are_single_use_and_expire() {
        let (_d, db) = db();
        let s = db.create_invite(1, 1.0, true).unwrap();
        assert_eq!(db.consume_invite(&s), Some(true));
        assert_eq!(db.consume_invite(&s), None);
        let e = db.create_invite(1, -1.0, false).unwrap();
        assert_eq!(db.consume_invite(&e), None);
        assert_eq!(db.consume_invite("bri_forged"), None);
    }

    #[test]
    fn keys_hashed_and_revocable() {
        let (_d, db) = db();
        let s = db.create_key("a", NewKey::default()).unwrap();
        assert_eq!(db.key_by_secret(&s).unwrap().name, "a");
        assert!(db.key_by_secret("br-nope").is_none());
        assert!(db.revoke_key("a"));
        assert!(db.key_by_secret(&s).is_none());
        assert!(!db.revoke_key("a"));
    }

    #[test]
    fn ledger_sums_per_key_per_day() {
        let (_d, db) = db();
        db.create_key("a", NewKey::default()).unwrap();
        let u = Usage {
            key_id: 1,
            member: "m",
            model: "x",
            prompt: 7,
            completion: 4,
            ms: 5,
            status: 200,
            estimated: false,
        };
        db.record_usage(&u);
        db.record_usage(&u);
        assert_eq!(db.usage_today(1), (22, 2));
        assert_eq!(db.served_by_member()["m"].requests, 2);
        assert!(day_start(86400.0 * 3.0 + 5.0) == 86400.0 * 3.0);
    }
}
