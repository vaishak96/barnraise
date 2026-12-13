//! Pool state in SQLite: members, hashed API keys, invites, usage ledger. No prompt text is stored.

use crate::util::{new_secret, now_ts, set_mode, sha};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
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
CREATE TABLE IF NOT EXISTS standbys(fp TEXT PRIMARY KEY, url TEXT NOT NULL DEFAULT '', approved REAL NOT NULL);
CREATE TABLE IF NOT EXISTS queue_log(
  id INTEGER PRIMARY KEY, ts REAL NOT NULL, key_id INTEGER, kind TEXT, outcome TEXT, wait_ms INTEGER);
CREATE TABLE IF NOT EXISTS people(
  id INTEGER PRIMARY KEY, name TEXT UNIQUE NOT NULL, owner INTEGER NOT NULL DEFAULT 0, created REAL NOT NULL);
CREATE TABLE IF NOT EXISTS pod_suggestions(
  machine TEXT NOT NULL, model TEXT NOT NULL, first_shown REAL NOT NULL, last_shown REAL NOT NULL,
  hidden_until REAL NOT NULL DEFAULT 0, loaded_at REAL, PRIMARY KEY(machine, model));
";

/// What the owner and the clock settled about suggestions; not part of `Replica`.
impl crate::pod_service::SuggestStore for Db {
    fn load(&self) -> Vec<crate::pod::Seen> {
        let c = self.c();
        let Ok(mut st) = c.prepare(
            "SELECT machine, model, first_shown, last_shown, hidden_until, loaded_at FROM pod_suggestions",
        ) else {
            return vec![];
        };
        st.query_map([], |r| {
            Ok(crate::pod::Seen {
                machine: r.get(0)?,
                model: r.get(1)?,
                first_shown: r.get(2)?,
                last_shown: r.get(3)?,
                hidden_until: r.get(4)?,
                loaded_at: r.get(5)?,
            })
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    fn save(&self, s: &crate::pod::Seen) {
        let _ = self.c().execute(
            "INSERT OR REPLACE INTO pod_suggestions(machine,model,first_shown,last_shown,hidden_until,loaded_at) VALUES(?,?,?,?,?,?)",
            params![s.machine, s.model, s.first_shown, s.last_shown, s.hidden_until, s.loaded_at],
        );
    }
}

pub type KeyId = i64;
pub type PersonId = i64;

/// A human being: the owner, or one member (who may run several machines).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    pub id: PersonId,
    pub name: String,
    pub owner: bool,
}

/// Why a key cannot be linked to a member (or two members merged).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkError {
    NoSuchKey,
    NoSuchPerson,
    Revoked,
    PersonHasKey,
    KeyAlreadyLinked,
    OwnerPerson,
    /// Unlinking a key that holds points would move them to another person.
    HasPoints,
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            LinkError::NoSuchKey => "no such key",
            LinkError::NoSuchPerson => "no such member",
            LinkError::Revoked => "that key is revoked",
            LinkError::PersonHasKey => "that member already has a key",
            LinkError::KeyAlreadyLinked => "that key already belongs to a member",
            LinkError::OwnerPerson => "the owner has no key to link",
            LinkError::HasPoints => "that key holds points and cannot change member",
        })
    }
}

/// What spending an invite gives the joining machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Joined {
    pub own: bool,
    /// The member the invite names, if any.
    pub person: Option<String>,
}

/// Add a column to databases written before it existed.
fn add_column(conn: &Connection, table: &str, column: &str, ddl: &str) -> R<()> {
    let has: bool = conn
        .prepare(&format!(
            "SELECT 1 FROM pragma_table_info('{table}') WHERE name='{column}'"
        ))?
        .exists([])?;
    if !has {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {ddl}"),
            [],
        )?;
    }
    Ok(())
}

/// Make sure the owner person exists and every machine belongs to a person: own machines to
/// the owner, any other machine to a person named after it. Safe to run any number of times.
fn ensure_people(conn: &Connection) -> R<()> {
    conn.execute(
        "INSERT INTO people(name,owner,created) SELECT 'owner',1,? WHERE NOT EXISTS (SELECT 1 FROM people WHERE owner=1)",
        [now_ts()],
    )?;
    conn.execute(
        "UPDATE members SET person_id=(SELECT id FROM people WHERE owner=1) WHERE own=1 AND person_id IS NULL",
        [],
    )?;
    let loose: Vec<String> = conn
        .prepare("SELECT name FROM members WHERE person_id IS NULL")?
        .query_map([], |r| r.get(0))?
        .flatten()
        .collect();
    for name in loose {
        // a machine called like an existing person (the owner's, say) still gets its own person
        let mut person = name.clone();
        while conn
            .prepare("SELECT 1 FROM people WHERE name=?")?
            .exists([&person])?
        {
            person = format!("{person} (member)");
        }
        conn.execute(
            "INSERT INTO people(name,owner,created) VALUES(?,0,?)",
            params![person, now_ts()],
        )?;
        conn.execute(
            "UPDATE members SET person_id=last_insert_rowid() WHERE name=?",
            [&name],
        )?;
    }
    Ok(())
}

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
    /// The member this key belongs to; `None` for a guest key.
    pub linked_to: Option<String>,
    /// The owner's own key.
    pub owner: bool,
}

/// Monotonic ledger counters.
#[derive(Debug, Clone, Copy, Default)]
pub struct Totals {
    pub requests: i64,
    pub errors: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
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
    /// A standby pool writes its own ledger rows with ids far above the primary's, so a
    /// later replication from the primary never collides with them.
    standby_ids: std::sync::atomic::AtomicBool,
}

/// First ledger id a standby uses for rows it writes itself.
pub const STANDBY_ID_BASE: i64 = 1_000_000_000_000;

/// One API key as replicated to a standby (the hash, never the secret).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyRow {
    pub id: i64,
    pub name: String,
    pub hash: String,
    pub daily_tokens: i64,
    pub daily_requests: i64,
    pub max_concurrent: i64,
    pub keep_local: bool,
    pub revoked: bool,
    pub created: f64,
    #[serde(default)]
    pub person_id: Option<PersonId>,
    #[serde(default)]
    pub owner: bool,
}

/// One ledger row as replicated (no prompt text exists in it).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageRow {
    pub id: i64,
    pub ts: f64,
    pub key_id: Option<i64>,
    pub member: Option<String>,
    pub model: Option<String>,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub ms: i64,
    pub status: i64,
    pub estimated: bool,
}

/// What a standby needs from the primary: members and their pins, hashed keys with quotas,
/// and the ledger since the last sync.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Replica {
    pub name: String,
    pub members: Vec<MemberRow>,
    pub keys: Vec<KeyRow>,
    pub usage: Vec<UsageRow>,
    #[serde(default)]
    pub people: Vec<Person>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemberRow {
    pub name: String,
    pub url: String,
    pub token: String,
    pub own: bool,
    pub fp: String,
    #[serde(default)]
    pub person_id: Option<PersonId>,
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
        add_column(&conn, "members", "person_id", "INTEGER")?;
        add_column(&conn, "keys", "person_id", "INTEGER")?;
        add_column(&conn, "keys", "owner", "INTEGER NOT NULL DEFAULT 0")?;
        add_column(&conn, "invites", "person", "TEXT")?;
        conn.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS keys_person ON keys(person_id) WHERE person_id IS NOT NULL",
            [],
        )?;
        ensure_people(&conn)?;
        conn.execute(
            "UPDATE keys SET owner=1 WHERE name='app' AND revoked=0 AND owner=0",
            [],
        )?;
        // suggestions nobody has looked at for a month are not worth keeping
        conn.execute(
            "DELETE FROM pod_suggestions WHERE last_shown < ?",
            [now_ts() - 30.0 * 86400.0],
        )?;
        set_mode(path, 0o600);
        Ok(Db {
            path: path.to_path_buf(),
            conn: Mutex::new(conn),
            standby_ids: std::sync::atomic::AtomicBool::new(false),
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
        ensure_people(&self.c())
    }

    pub fn people(&self) -> Vec<Person> {
        let c = self.c();
        let Ok(mut st) = c.prepare("SELECT id,name,owner FROM people ORDER BY id") else {
            return vec![];
        };
        st.query_map([], |r| {
            Ok(Person {
                id: r.get(0)?,
                name: r.get(1)?,
                owner: r.get::<_, i64>(2)? != 0,
            })
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    pub fn person_of_member(&self, machine: &str) -> Option<PersonId> {
        self.c()
            .query_row(
                "SELECT person_id FROM members WHERE name=?",
                [machine],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten()
    }

    pub fn owner_person(&self) -> PersonId {
        self.c()
            .query_row("SELECT id FROM people WHERE owner=1", [], |r| r.get(0))
            .unwrap_or_default()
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
    /// An invite for `uses` machines. `person` names the member they belong to (made if new).
    pub fn create_invite(
        &self,
        uses: i64,
        hours: f64,
        own: bool,
        person: Option<&str>,
    ) -> R<String> {
        let secret = new_secret("bri_");
        let now = now_ts();
        let c = self.c();
        if let Some(name) = person {
            let owner: Option<i64> = c
                .query_row("SELECT owner FROM people WHERE name=?", [name], |r| {
                    r.get(0)
                })
                .optional()?;
            if owner == Some(1) {
                return Err(rusqlite::Error::InvalidParameterName(format!(
                    "{name} is the owner"
                )));
            }
            c.execute(
                "INSERT OR IGNORE INTO people(name,owner,created) VALUES(?,0,?)",
                params![name, now],
            )?;
        }
        c.execute(
            "INSERT INTO invites(hash,expires,uses_left,own,created,person) VALUES(?,?,?,?,?,?)",
            params![
                sha(&secret),
                now + hours * 3600.0,
                uses,
                own as i64,
                now,
                person
            ],
        )?;
        Ok(secret)
    }

    /// Atomically spend one use of a valid invite.
    pub fn consume_invite(&self, secret: &str) -> Option<Joined> {
        let mut c = self.c();
        let tx = c
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .ok()?;
        let row: Option<(i64, i64, Option<String>)> = tx
            .query_row(
                "SELECT id, own, person FROM invites WHERE hash=? AND uses_left>0 AND expires>?",
                params![sha(secret), now_ts()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .ok()?;
        let (id, own, person) = row?;
        tx.execute("UPDATE invites SET uses_left=uses_left-1 WHERE id=?", [id])
            .ok()?;
        tx.commit().ok()?;
        Some(Joined {
            own: own != 0,
            person,
        })
    }

    /// Put `machine` on the member called `person` (made if new). The person the machine
    /// had before goes away when nothing else belongs to it.
    pub fn assign_machine(&self, machine: &str, person: &str) -> R<()> {
        let mut c = self.c();
        let tx = c.transaction()?;
        let old: Option<i64> = tx
            .query_row(
                "SELECT person_id FROM members WHERE name=?",
                [machine],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        tx.execute(
            "INSERT OR IGNORE INTO people(name,owner,created) VALUES(?,0,?)",
            params![person, now_ts()],
        )?;
        let id: i64 = tx.query_row(
            "SELECT id FROM people WHERE name=? AND owner=0",
            [person],
            |r| r.get(0),
        )?;
        tx.execute(
            "UPDATE members SET person_id=? WHERE name=?",
            params![id, machine],
        )?;
        if let Some(old) = old.filter(|o| *o != id) {
            tx.execute(
                "DELETE FROM people WHERE id=? AND owner=0 \
                 AND NOT EXISTS (SELECT 1 FROM members WHERE person_id=people.id) \
                 AND NOT EXISTS (SELECT 1 FROM keys WHERE person_id=people.id)",
                [old],
            )?;
        }
        tx.commit()
    }

    /// Make the guest key `key` the key of `person`. Usage stays on the key.
    pub fn link_key(&self, key: KeyId, person: PersonId) -> Result<(), LinkError> {
        let db_err = |_| LinkError::NoSuchKey;
        let mut c = self.c();
        let tx = c.transaction().map_err(db_err)?;
        let k: Option<(bool, Option<PersonId>)> = tx
            .query_row(
                "SELECT revoked, person_id FROM keys WHERE id=?",
                [key],
                |r| Ok((r.get::<_, i64>(0)? != 0, r.get(1)?)),
            )
            .optional()
            .map_err(db_err)?;
        let (revoked, linked) = k.ok_or(LinkError::NoSuchKey)?;
        if revoked {
            return Err(LinkError::Revoked);
        }
        let owner: Option<i64> = tx
            .query_row("SELECT owner FROM people WHERE id=?", [person], |r| {
                r.get(0)
            })
            .optional()
            .map_err(db_err)?;
        match owner {
            None => return Err(LinkError::NoSuchPerson),
            Some(1) => return Err(LinkError::OwnerPerson),
            _ => {}
        }
        if linked.is_some() {
            return Err(LinkError::KeyAlreadyLinked);
        }
        // a revoked key does not keep its member from getting a new one
        tx.execute(
            "UPDATE keys SET person_id=NULL WHERE person_id=? AND revoked=1",
            [person],
        )
        .map_err(db_err)?;
        let has: bool = tx
            .prepare("SELECT 1 FROM keys WHERE person_id=?")
            .and_then(|mut s| s.exists([person]))
            .map_err(db_err)?;
        if has {
            return Err(LinkError::PersonHasKey);
        }
        tx.execute(
            "UPDATE keys SET person_id=? WHERE id=?",
            params![person, key],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// Turn a member's key back into a guest key.
    pub fn unlink_key(&self, key: KeyId) -> Result<(), LinkError> {
        let n = self
            .c()
            .execute("UPDATE keys SET person_id=NULL WHERE id=?", [key])
            .map_err(|_| LinkError::NoSuchKey)?;
        if n == 0 {
            return Err(LinkError::NoSuchKey);
        }
        Ok(())
    }

    /// Join two people who are one human: `from`'s machines and key move to `to`.
    pub fn merge_people(&self, from: PersonId, to: PersonId) -> Result<(), LinkError> {
        let db_err = |_| LinkError::NoSuchPerson;
        let mut c = self.c();
        let tx = c.transaction().map_err(db_err)?;
        let owner = |id: PersonId| -> Result<bool, LinkError> {
            tx.query_row("SELECT owner FROM people WHERE id=?", [id], |r| {
                Ok(r.get::<_, i64>(0)? != 0)
            })
            .optional()
            .map_err(db_err)?
            .ok_or(LinkError::NoSuchPerson)
        };
        let (from_owner, to_owner) = (owner(from)?, owner(to)?);
        if from_owner || to_owner {
            return Err(LinkError::OwnerPerson);
        }
        if from == to {
            return Ok(());
        }
        let live_key = |id: PersonId| -> bool {
            tx.query_row(
                "SELECT 1 FROM keys WHERE person_id=? AND revoked=0",
                [id],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
        };
        if live_key(from) && live_key(to) {
            return Err(LinkError::PersonHasKey);
        }
        // revoked keys do not travel: they would collide with the live one
        tx.execute(
            "UPDATE keys SET person_id=NULL WHERE revoked=1 AND person_id IN (?,?)",
            [from, to],
        )
        .map_err(db_err)?;
        tx.execute(
            "UPDATE members SET person_id=? WHERE person_id=?",
            [to, from],
        )
        .map_err(db_err)?;
        tx.execute("UPDATE keys SET person_id=? WHERE person_id=?", [to, from])
            .map_err(db_err)?;
        tx.execute("DELETE FROM people WHERE id=?", [from])
            .map_err(db_err)?;
        tx.commit().map_err(db_err)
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

    /// A fresh key called `name`: any earlier key of that name is revoked and renamed out of the way.
    pub fn reset_key(&self, name: &str, k: NewKey) -> R<String> {
        {
            self.c().execute(
                "UPDATE keys SET revoked=1, name=name||'-old-'||id WHERE name=?",
                [name],
            )?;
        }
        let secret = self.create_key(name, k)?;
        if name == "app" {
            self.c()
                .execute("UPDATE keys SET owner=1 WHERE hash=?", [sha(&secret)])?;
        }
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
             COALESCE(SUM(u.prompt_tokens+u.completion_tokens),0),\
             (SELECT name FROM people WHERE id=k.person_id), k.owner \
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
                linked_to: r.get(11)?,
                owner: r.get::<_, i64>(12)? != 0,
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
        let c = self.c();
        let id: Option<i64> = self
            .standby_ids
            .load(std::sync::atomic::Ordering::SeqCst)
            .then(|| {
                c.query_row(
                    "SELECT MAX(COALESCE(MAX(id),0), ?) + 1 FROM usage",
                    [STANDBY_ID_BASE],
                    |r| r.get(0),
                )
                .unwrap_or(STANDBY_ID_BASE + 1)
            });
        let _ = c.execute(
            "INSERT INTO usage(id,ts,key_id,member,model,prompt_tokens,completion_tokens,ms,status,estimated) \
             VALUES(?,?,?,?,?,?,?,?,?,?)",
            params![id, now_ts(), u.key_id, u.member, u.model, u.prompt, u.completion, u.ms, u.status, u.estimated as i64],
        );
    }

    // ---- standby replication ------------------------------------------------
    pub fn set_standby_ids(&self, on: bool) {
        self.standby_ids
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }

    /// Pool state for an approved standby: everything except invites and tokens' owners.
    pub fn export_replica(&self, usage_after: i64, limit: i64) -> Replica {
        let c = self.c();
        let members = c
            .prepare("SELECT name,url,token,own,fp,person_id FROM members")
            .and_then(|mut st| {
                st.query_map([], |r| {
                    Ok(MemberRow {
                        name: r.get(0)?,
                        url: r.get(1)?,
                        token: r.get(2)?,
                        own: r.get::<_, i64>(3)? != 0,
                        fp: r.get(4)?,
                        person_id: r.get(5)?,
                    })
                })
                .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default();
        let keys = c
            .prepare("SELECT id,name,hash,daily_tokens,daily_requests,max_concurrent,keep_local,revoked,created,person_id,owner FROM keys")
            .and_then(|mut st| {
                st.query_map([], |r| {
                    Ok(KeyRow {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        hash: r.get(2)?,
                        daily_tokens: r.get(3)?,
                        daily_requests: r.get(4)?,
                        max_concurrent: r.get(5)?,
                        keep_local: r.get::<_, i64>(6)? != 0,
                        revoked: r.get::<_, i64>(7)? != 0,
                        created: r.get(8)?,
                        person_id: r.get(9)?,
                        owner: r.get::<_, i64>(10)? != 0,
                    })
                })
                .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default();
        let usage = c
            .prepare(
                "SELECT id,ts,key_id,member,model,COALESCE(prompt_tokens,0),COALESCE(completion_tokens,0),COALESCE(ms,0),COALESCE(status,0),estimated \
                 FROM usage WHERE id>? AND id<? ORDER BY id LIMIT ?",
            )
            .and_then(|mut st| {
                st.query_map(params![usage_after, STANDBY_ID_BASE, limit], |r| {
                    Ok(UsageRow {
                        id: r.get(0)?,
                        ts: r.get(1)?,
                        key_id: r.get(2)?,
                        member: r.get(3)?,
                        model: r.get(4)?,
                        prompt_tokens: r.get(5)?,
                        completion_tokens: r.get(6)?,
                        ms: r.get(7)?,
                        status: r.get(8)?,
                        estimated: r.get::<_, i64>(9)? != 0,
                    })
                })
                .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default();
        let people = c
            .prepare("SELECT id,name,owner FROM people ORDER BY id")
            .and_then(|mut st| {
                st.query_map([], |r| {
                    Ok(Person {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        owner: r.get::<_, i64>(2)? != 0,
                    })
                })
                .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default();
        drop(c);
        Replica {
            name: self.get_meta("name").unwrap_or_default(),
            members,
            keys,
            usage,
            people,
        }
    }

    /// Make this database match the primary's members and keys, and append its ledger rows.
    pub fn import_replica(&self, r: &Replica) -> R<()> {
        let mut c = self.c();
        let tx = c.transaction()?;
        // an older primary sends no people: keep ours and fill in below
        if !r.people.is_empty() {
            let ids: Vec<i64> = r.people.iter().map(|p| p.id).collect();
            let have: Vec<i64> = tx
                .prepare("SELECT id FROM people")?
                .query_map([], |x| x.get(0))?
                .flatten()
                .collect();
            for id in have.iter().filter(|i| !ids.contains(i)) {
                tx.execute("DELETE FROM people WHERE id=?", [id])?;
            }
            for p in &r.people {
                tx.execute(
                    "INSERT INTO people(id,name,owner,created) VALUES(?,?,?,?) \
                     ON CONFLICT(id) DO UPDATE SET name=excluded.name, owner=excluded.owner",
                    params![p.id, p.name, p.owner as i64, now_ts()],
                )?;
            }
        }
        let names: Vec<&str> = r.members.iter().map(|m| m.name.as_str()).collect();
        let have: Vec<String> = tx
            .prepare("SELECT name FROM members")?
            .query_map([], |x| x.get(0))?
            .flatten()
            .collect();
        for n in have.iter().filter(|n| !names.contains(&n.as_str())) {
            tx.execute("DELETE FROM members WHERE name=?", [n])?;
        }
        for m in &r.members {
            tx.execute(
                "INSERT INTO members(name,url,token,own,joined,fp,person_id) VALUES(?,?,?,?,?,?,?) \
                 ON CONFLICT(name) DO UPDATE SET url=excluded.url, token=excluded.token, own=excluded.own, fp=excluded.fp, \
                 person_id=COALESCE(excluded.person_id, members.person_id)",
                params![m.name, m.url, m.token, m.own as i64, now_ts(), m.fp, m.person_id],
            )?;
        }
        let ids: Vec<i64> = r.keys.iter().map(|k| k.id).collect();
        let have: Vec<i64> = tx
            .prepare("SELECT id FROM keys")?
            .query_map([], |x| x.get(0))?
            .flatten()
            .collect();
        for id in have.iter().filter(|i| !ids.contains(i)) {
            tx.execute("DELETE FROM keys WHERE id=?", [id])?;
        }
        for k in &r.keys {
            tx.execute(
                "INSERT INTO keys(id,name,hash,daily_tokens,daily_requests,max_concurrent,keep_local,revoked,created,person_id,owner) VALUES(?,?,?,?,?,?,?,?,?,?,?) \
                 ON CONFLICT(id) DO UPDATE SET name=excluded.name, hash=excluded.hash, daily_tokens=excluded.daily_tokens, \
                 daily_requests=excluded.daily_requests, max_concurrent=excluded.max_concurrent, keep_local=excluded.keep_local, revoked=excluded.revoked, \
                 person_id=excluded.person_id, owner=excluded.owner",
                params![k.id, k.name, k.hash, k.daily_tokens, k.daily_requests, k.max_concurrent, k.keep_local as i64, k.revoked as i64, k.created, k.person_id, k.owner as i64],
            )?;
        }
        for u in &r.usage {
            tx.execute(
                "INSERT OR IGNORE INTO usage(id,ts,key_id,member,model,prompt_tokens,completion_tokens,ms,status,estimated) VALUES(?,?,?,?,?,?,?,?,?,?)",
                params![u.id, u.ts, u.key_id, u.member, u.model, u.prompt_tokens, u.completion_tokens, u.ms, u.status, u.estimated as i64],
            )?;
        }
        ensure_people(&tx)?;
        tx.commit()?;
        drop(c);
        if !r.name.is_empty() {
            self.set_meta("name", &r.name)?;
        }
        Ok(())
    }

    /// Highest replicated ledger id held here (below the standby's own id range).
    pub fn replicated_usage_max(&self) -> i64 {
        self.c()
            .query_row(
                "SELECT COALESCE(MAX(id),0) FROM usage WHERE id<?",
                [STANDBY_ID_BASE],
                |r| r.get(0),
            )
            .unwrap_or(0)
    }

    // ---- approved standbys (on the primary) ---------------------------------
    pub fn approve_standby(&self, fp: &str, url: &str) -> R<()> {
        self.c().execute(
            "INSERT INTO standbys(fp,url,approved) VALUES(?,?,?) ON CONFLICT(fp) DO UPDATE SET url=excluded.url",
            params![fp, url, now_ts()],
        )?;
        Ok(())
    }

    pub fn revoke_standby(&self, fp: &str) -> bool {
        self.c()
            .execute("DELETE FROM standbys WHERE fp=?", [fp])
            .map(|n| n > 0)
            .unwrap_or(false)
    }

    pub fn standbys(&self) -> Vec<(String, String)> {
        let c = self.c();
        c.prepare("SELECT fp,url FROM standbys ORDER BY approved")
            .and_then(|mut st| {
                st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default()
    }

    pub fn is_standby(&self, fp: &str) -> bool {
        !fp.is_empty()
            && self
                .c()
                .query_row("SELECT 1 FROM standbys WHERE fp=?", [fp], |_| Ok(()))
                .optional()
                .ok()
                .flatten()
                .is_some()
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

    /// (requests, tokens) served today, per member.
    pub fn served_today_by_member(&self) -> HashMap<String, Served> {
        let c = self.c();
        let Ok(mut st) = c.prepare(
            "SELECT member, COUNT(*), COALESCE(SUM(prompt_tokens+completion_tokens),0) \
             FROM usage WHERE status=200 AND ts>=? GROUP BY member",
        ) else {
            return HashMap::new();
        };
        st.query_map([day_start(now_ts())], |r| {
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

    /// All-time counters per member from the ledger (they only ever grow): successful requests,
    /// failed ones, and tokens in and out.
    pub fn totals_by_member(&self) -> HashMap<String, Totals> {
        let c = self.c();
        let Ok(mut st) = c.prepare(
            "SELECT member, COALESCE(SUM(status=200),0), COALESCE(SUM(status<>200),0), \
             COALESCE(SUM(CASE WHEN status=200 THEN prompt_tokens END),0), \
             COALESCE(SUM(CASE WHEN status=200 THEN completion_tokens END),0) \
             FROM usage GROUP BY member",
        ) else {
            return HashMap::new();
        };
        st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0).unwrap_or_default(),
                Totals {
                    requests: r.get(1)?,
                    errors: r.get(2)?,
                    tokens_in: r.get(3)?,
                    tokens_out: r.get(4)?,
                },
            ))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    /// All-time counters per key name (the name, never the secret).
    pub fn totals_by_key(&self) -> Vec<(String, Totals)> {
        let c = self.c();
        let Ok(mut st) = c.prepare(
            "SELECT k.name, COALESCE(SUM(u.status=200),0), COALESCE(SUM(u.status<>200),0), \
             COALESCE(SUM(CASE WHEN u.status=200 THEN u.prompt_tokens END),0), \
             COALESCE(SUM(CASE WHEN u.status=200 THEN u.completion_tokens END),0) \
             FROM keys k LEFT JOIN usage u ON u.key_id=k.id WHERE k.revoked=0 GROUP BY k.id ORDER BY k.id",
        ) else {
            return vec![];
        };
        st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Totals {
                    requests: r.get(1)?,
                    errors: r.get(2)?,
                    tokens_in: r.get(3)?,
                    tokens_out: r.get(4)?,
                },
            ))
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
        let s = db.create_invite(1, 1.0, true, None).unwrap();
        assert_eq!(db.consume_invite(&s).map(|j| j.own), Some(true));
        assert!(db.consume_invite(&s).is_none());
        let e = db.create_invite(1, -1.0, false, None).unwrap();
        assert!(db.consume_invite(&e).is_none());
        assert!(db.consume_invite("bri_forged").is_none());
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

    fn seen(machine: &str, last_shown: f64) -> crate::pod::Seen {
        crate::pod::Seen {
            machine: machine.into(),
            model: "q:4b".into(),
            first_shown: last_shown - 5.0,
            last_shown,
            hidden_until: last_shown + 100.0,
            loaded_at: Some(last_shown + 1.0),
        }
    }

    #[test]
    fn pod_suggestions_round_trip_update_and_survive_reopening() {
        use crate::pod_service::SuggestStore;
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("pool.db");
        let now = now_ts();
        let db = Db::open(&path).unwrap();
        db.save(&seen("a", now));
        db.save(&seen("b", now));
        let mut changed = seen("a", now);
        changed.hidden_until = now + 7.0;
        changed.loaded_at = None;
        db.save(&changed);
        drop(db);
        let mut rows = Db::open(&path).unwrap().load();
        rows.sort_by(|x, y| x.machine.cmp(&y.machine));
        assert_eq!(rows, [changed, seen("b", now)]);
    }

    #[test]
    fn pod_suggestions_older_than_30_days_go_when_the_database_opens() {
        use crate::pod_service::SuggestStore;
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("pool.db");
        let now = now_ts();
        let db = Db::open(&path).unwrap();
        db.save(&seen("old", now - 31.0 * 86400.0));
        db.save(&seen("new", now - 29.0 * 86400.0));
        drop(db);
        let rows = Db::open(&path).unwrap().load();
        assert_eq!(
            rows.iter().map(|r| r.machine.as_str()).collect::<Vec<_>>(),
            ["new"]
        );
    }

    #[test]
    fn a_database_from_the_previous_release_opens_and_gets_the_table() {
        use crate::pod_service::SuggestStore;
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("pool.db");
        let db = Db::open(&path).unwrap();
        db.create_key("kept", NewKey::default()).unwrap();
        drop(db);
        // what the previous release left behind: no pod table
        Connection::open(&path)
            .unwrap()
            .execute("DROP TABLE pod_suggestions", [])
            .unwrap();
        let db = Db::open(&path).unwrap();
        assert!(db.load().is_empty());
        assert_eq!(db.keys_with_usage().len(), 1);
    }

    /// The tables of the previous release, as a literal: what an old pool file holds.
    const PREVIOUS_SCHEMA: &str = "
CREATE TABLE meta(k TEXT PRIMARY KEY, v TEXT);
CREATE TABLE members(
  name TEXT PRIMARY KEY, url TEXT NOT NULL, token TEXT NOT NULL, own INTEGER NOT NULL DEFAULT 0,
  joined REAL NOT NULL, fp TEXT NOT NULL DEFAULT '');
CREATE TABLE keys(
  id INTEGER PRIMARY KEY, name TEXT UNIQUE NOT NULL, hash TEXT UNIQUE NOT NULL,
  daily_tokens INTEGER NOT NULL DEFAULT 0, daily_requests INTEGER NOT NULL DEFAULT 0,
  max_concurrent INTEGER NOT NULL DEFAULT 4, keep_local INTEGER NOT NULL DEFAULT 0,
  revoked INTEGER NOT NULL DEFAULT 0, created REAL NOT NULL);
CREATE TABLE invites(
  id INTEGER PRIMARY KEY, hash TEXT UNIQUE NOT NULL, expires REAL NOT NULL,
  uses_left INTEGER NOT NULL, own INTEGER NOT NULL DEFAULT 0, created REAL NOT NULL);
CREATE TABLE usage(
  id INTEGER PRIMARY KEY, ts REAL NOT NULL, key_id INTEGER, member TEXT, model TEXT,
  prompt_tokens INTEGER, completion_tokens INTEGER, ms INTEGER, status INTEGER,
  estimated INTEGER NOT NULL DEFAULT 0);
";

    fn previous_release_file(path: &Path) {
        let c = Connection::open(path).unwrap();
        c.execute_batch(PREVIOUS_SCHEMA).unwrap();
        c.execute_batch(
            "INSERT INTO members VALUES('mac','http://m','t1',1,10.0,'fp1');
             INSERT INTO members VALUES('bob-laptop','http://b','t2',0,11.0,'fp2');
             INSERT INTO members VALUES('cleo','http://c','t3',0,12.0,'fp3');
             INSERT INTO keys VALUES(1,'app','h1',0,0,4,0,0,20.0);
             INSERT INTO keys VALUES(2,'friend','h2',100,5,4,0,0,21.0);
             INSERT INTO keys VALUES(3,'app-old-0','h3',0,0,4,0,1,19.0);
             INSERT INTO usage VALUES(1,30.0,2,'bob-laptop','m',5,6,7,200,0);",
        )
        .unwrap();
    }

    fn old_columns(c: &Connection) -> Vec<String> {
        let mut out = vec![];
        for q in [
            "SELECT name||url||token||own||joined||fp FROM members ORDER BY name",
            "SELECT id||name||hash||daily_tokens||daily_requests||max_concurrent||keep_local||revoked||created FROM keys ORDER BY id",
            "SELECT id||ts||key_id||member||model||prompt_tokens||completion_tokens||ms||status||estimated FROM usage",
        ] {
            let mut st = c.prepare(q).unwrap();
            out.extend(
                st.query_map([], |r| r.get::<_, String>(0))
                    .unwrap()
                    .flatten(),
            );
        }
        out
    }

    fn owner_keys(db: &Db) -> Vec<String> {
        let c = db.c();
        let mut st = c
            .prepare("SELECT name FROM keys WHERE owner=1 ORDER BY id")
            .unwrap();
        st.query_map([], |r| r.get(0)).unwrap().flatten().collect()
    }

    #[test]
    fn migrates_previous_release_file() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("pool.db");
        previous_release_file(&path);
        let before = old_columns(&Connection::open(&path).unwrap());

        let db = Db::open(&path).unwrap();
        assert_eq!(old_columns(&db.c()), before, "no existing row changes");

        let people = db.people();
        let owners: Vec<_> = people.iter().filter(|p| p.owner).collect();
        assert_eq!(owners.len(), 1, "exactly one owner person");
        assert_eq!(db.owner_person(), owners[0].id);
        let mut names: Vec<_> = people
            .iter()
            .filter(|p| !p.owner)
            .map(|p| p.name.as_str())
            .collect();
        names.sort();
        assert_eq!(names, ["bob-laptop", "cleo"], "one person per machine name");
        assert_eq!(
            db.person_of_member("mac"),
            Some(db.owner_person()),
            "own machine belongs to the owner"
        );
        assert_ne!(
            db.person_of_member("bob-laptop"),
            db.person_of_member("cleo")
        );
        assert!(db.person_of_member("bob-laptop").is_some());
        assert_eq!(db.person_of_member("nobody"), None);
        assert_eq!(
            owner_keys(&db),
            ["app"],
            "only the live app key is the owner's"
        );

        // opening again changes nothing
        let people_before = db.people();
        drop(db);
        let db = Db::open(&path).unwrap();
        assert_eq!(db.people(), people_before);
        assert_eq!(old_columns(&db.c()), before);
        assert_eq!(owner_keys(&db), ["app"]);
    }

    #[test]
    fn reset_key_app_keeps_owner_flag() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("pool.db");
        previous_release_file(&path);
        let db = Db::open(&path).unwrap();
        db.reset_key("app", NewKey::default()).unwrap();
        db.create_key("other", NewKey::default()).unwrap();
        let c = db.c();
        let live: Vec<(String, bool)> = c
            .prepare("SELECT name, owner FROM keys WHERE revoked=0 ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0)))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(
            live,
            [
                ("friend".into(), false),
                ("app".into(), true),
                ("other".into(), false)
            ]
        );
    }

    fn machine(db: &Db, name: &str) {
        db.upsert_member(&Member {
            name: name.into(),
            url: "tunnel".into(),
            token: "t".into(),
            own: false,
            fp: String::new(),
        })
        .unwrap();
    }

    fn person(db: &Db, name: &str) -> PersonId {
        db.people().into_iter().find(|p| p.name == name).unwrap().id
    }

    fn key_id(db: &Db, name: &str) -> KeyId {
        db.keys_with_usage()
            .into_iter()
            .find(|k| k.name == name)
            .unwrap()
            .id
    }

    #[test]
    fn linking_a_guest_key_to_a_member_keeps_its_usage_and_unlinking_returns_a_guest_key() {
        let (_d, db) = db();
        machine(&db, "ann");
        db.create_key("ann-key", NewKey::default()).unwrap();
        let key = key_id(&db, "ann-key");
        db.record_usage(&Usage {
            key_id: key,
            member: "ann",
            model: "m",
            prompt: 7,
            completion: 4,
            ms: 5,
            status: 200,
            estimated: false,
        });
        let before = db.keys_with_usage();
        assert_eq!(before[0].linked_to, None, "a new key is a guest key");

        db.link_key(key, person(&db, "ann")).unwrap();
        let after = db.keys_with_usage();
        assert_eq!(after[0].linked_to.as_deref(), Some("ann"));
        assert_eq!(
            (
                after[0].tokens_total,
                after[0].tokens_today,
                after[0].requests_today
            ),
            (
                before[0].tokens_total,
                before[0].tokens_today,
                before[0].requests_today
            ),
            "usage carries over"
        );

        db.unlink_key(key).unwrap();
        assert_eq!(db.keys_with_usage()[0].linked_to, None);
        assert_eq!(db.keys_with_usage()[0].tokens_total, 11);
    }

    #[test]
    fn a_key_link_is_refused_when_it_would_break_one_key_per_member() {
        let (_d, db) = db();
        machine(&db, "ann");
        machine(&db, "bob");
        for k in ["k1", "k2", "k3"] {
            db.create_key(k, NewKey::default()).unwrap();
        }
        let (k1, k2, k3) = (key_id(&db, "k1"), key_id(&db, "k2"), key_id(&db, "k3"));
        let (ann, bob) = (person(&db, "ann"), person(&db, "bob"));

        assert_eq!(db.link_key(999, ann), Err(LinkError::NoSuchKey));
        assert_eq!(db.unlink_key(999), Err(LinkError::NoSuchKey));
        assert_eq!(db.link_key(k1, 999), Err(LinkError::NoSuchPerson));
        assert_eq!(
            db.link_key(k1, db.owner_person()),
            Err(LinkError::OwnerPerson)
        );
        db.link_key(k1, ann).unwrap();
        assert_eq!(db.link_key(k2, ann), Err(LinkError::PersonHasKey));
        assert_eq!(db.link_key(k1, bob), Err(LinkError::KeyAlreadyLinked));
        assert_eq!(db.link_key(k1, ann), Err(LinkError::KeyAlreadyLinked));
        assert!(db.revoke_key("k3"));
        assert_eq!(db.link_key(k3, bob), Err(LinkError::Revoked));

        // a revoked key does not keep its member from getting a new one
        assert!(db.revoke_key("k1"));
        db.link_key(k2, ann).unwrap();
    }

    #[test]
    fn merging_two_people_moves_machines_and_the_key_unless_both_have_keys() {
        let (_d, db) = db();
        machine(&db, "ann-laptop");
        machine(&db, "ann-desktop");
        machine(&db, "bob");
        for k in ["ak", "bk"] {
            db.create_key(k, NewKey::default()).unwrap();
        }
        let (laptop, desktop, bob) = (
            person(&db, "ann-laptop"),
            person(&db, "ann-desktop"),
            person(&db, "bob"),
        );
        db.link_key(key_id(&db, "ak"), desktop).unwrap();
        db.link_key(key_id(&db, "bk"), bob).unwrap();

        assert_eq!(db.merge_people(desktop, bob), Err(LinkError::PersonHasKey));
        assert_eq!(
            db.merge_people(laptop, db.owner_person()),
            Err(LinkError::OwnerPerson)
        );
        assert_eq!(db.merge_people(999, laptop), Err(LinkError::NoSuchPerson));

        db.merge_people(desktop, laptop).unwrap();
        assert_eq!(db.person_of_member("ann-desktop"), Some(laptop));
        assert_eq!(db.person_of_member("ann-laptop"), Some(laptop));
        let ak = db
            .keys_with_usage()
            .into_iter()
            .find(|k| k.name == "ak")
            .unwrap();
        assert_eq!(ak.linked_to.as_deref(), Some("ann-laptop"));
        assert!(
            db.people().iter().all(|p| p.id != desktop),
            "the merged person is gone"
        );
    }

    #[test]
    fn an_invite_naming_a_member_puts_the_joining_machine_on_that_person() {
        let (_d, db) = db();
        let named = db.create_invite(1, 1.0, false, Some("cleo")).unwrap();
        let plain = db.create_invite(1, 1.0, false, None).unwrap();
        let j = db.consume_invite(&named).unwrap();
        assert_eq!((j.own, j.person.as_deref()), (false, Some("cleo")));
        assert_eq!(db.consume_invite(&plain).unwrap().person, None);
        machine(&db, "cleo-mac");
        db.assign_machine("cleo-mac", "cleo").unwrap();
        assert_eq!(db.person_of_member("cleo-mac"), Some(person(&db, "cleo")));
        assert!(
            db.people().iter().all(|p| p.name != "cleo-mac"),
            "no stray person is left behind"
        );
    }
}
