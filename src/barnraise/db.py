"""Pool state in SQLite: members, hashed API keys, invites, usage ledger. No prompt text is stored."""

from __future__ import annotations

import os
import sqlite3
import time
from contextlib import contextmanager
from datetime import datetime, timezone
from pathlib import Path

from .util import new_secret, sha

SCHEMA = """
CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT);
CREATE TABLE IF NOT EXISTS members(
  name TEXT PRIMARY KEY, url TEXT NOT NULL, token TEXT NOT NULL, own INTEGER NOT NULL DEFAULT 0,
  joined REAL NOT NULL);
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
"""


def day_start(now: float | None = None) -> float:
    d = datetime.fromtimestamp(now or time.time(), tz=timezone.utc)
    return d.replace(hour=0, minute=0, second=0, microsecond=0).timestamp()


class DB:
    def __init__(self, path: Path):
        self.path = Path(path)
        with self.conn() as c:
            c.executescript(SCHEMA)
        os.chmod(self.path, 0o600)

    @contextmanager
    def conn(self):
        c = sqlite3.connect(self.path, timeout=10)
        c.row_factory = sqlite3.Row
        c.execute("PRAGMA journal_mode=WAL")
        try:
            yield c
            c.commit()
        finally:
            c.close()

    # meta
    def get_meta(self, k: str, default: str | None = None) -> str | None:
        with self.conn() as c:
            r = c.execute("SELECT v FROM meta WHERE k=?", (k,)).fetchone()
        return r["v"] if r else default

    def set_meta(self, k: str, v: str) -> None:
        with self.conn() as c:
            c.execute("INSERT INTO meta VALUES(?,?) ON CONFLICT(k) DO UPDATE SET v=excluded.v", (k, v))

    # members
    def members(self) -> list[dict]:
        with self.conn() as c:
            return [dict(r) for r in c.execute("SELECT * FROM members ORDER BY joined")]

    def member(self, name: str) -> dict | None:
        with self.conn() as c:
            r = c.execute("SELECT * FROM members WHERE name=?", (name,)).fetchone()
        return dict(r) if r else None

    def upsert_member(self, name: str, url: str, token: str, own: bool) -> None:
        with self.conn() as c:
            c.execute(
                "INSERT INTO members(name,url,token,own,joined) VALUES(?,?,?,?,?) "
                "ON CONFLICT(name) DO UPDATE SET url=excluded.url, token=excluded.token",
                (name, url, token, int(own), time.time()))

    def remove_member(self, name: str) -> bool:
        with self.conn() as c:
            return c.execute("DELETE FROM members WHERE name=?", (name,)).rowcount > 0

    # invites
    def create_invite(self, uses: int, hours: float, own: bool) -> str:
        secret = new_secret("bri_")
        now = time.time()
        with self.conn() as c:
            c.execute("INSERT INTO invites(hash,expires,uses_left,own,created) VALUES(?,?,?,?,?)",
                      (sha(secret), now + hours * 3600, uses, int(own), now))
        return secret

    def consume_invite(self, secret: str) -> dict | None:
        """Atomically spend one use of a valid invite; returns {'own': bool} or None."""
        with self.conn() as c:
            c.execute("BEGIN IMMEDIATE")
            r = c.execute("SELECT * FROM invites WHERE hash=? AND uses_left>0 AND expires>?",
                          (sha(secret), time.time())).fetchone()
            if not r:
                return None
            c.execute("UPDATE invites SET uses_left=uses_left-1 WHERE id=?", (r["id"],))
            return {"own": bool(r["own"])}

    # keys
    def create_key(self, name: str, daily_tokens=0, daily_requests=0, max_concurrent=4,
                   keep_local=False) -> str:
        secret = new_secret("br-")
        with self.conn() as c:
            c.execute(
                "INSERT INTO keys(name,hash,daily_tokens,daily_requests,max_concurrent,keep_local,"
                "created) VALUES(?,?,?,?,?,?,?)",
                (name, sha(secret), daily_tokens, daily_requests, max_concurrent,
                 int(keep_local), time.time()))
        return secret

    def key_by_secret(self, secret: str) -> dict | None:
        with self.conn() as c:
            r = c.execute("SELECT * FROM keys WHERE hash=? AND revoked=0", (sha(secret),)).fetchone()
        return dict(r) if r else None

    def revoke_key(self, ident: str) -> bool:
        with self.conn() as c:
            return c.execute("UPDATE keys SET revoked=1 WHERE (name=? OR id=?) AND revoked=0",
                             (ident, ident if ident.isdigit() else -1)).rowcount > 0

    def keys_with_usage(self) -> list[dict]:
        since = day_start()
        with self.conn() as c:
            rows = c.execute(
                "SELECT k.id,k.name,k.daily_tokens,k.daily_requests,k.max_concurrent,k.keep_local,"
                "k.revoked,k.created,"
                "COALESCE(SUM(CASE WHEN u.ts>=? THEN u.prompt_tokens+u.completion_tokens END),0) AS tokens_today,"
                "COUNT(CASE WHEN u.ts>=? THEN 1 END) AS requests_today,"
                "COALESCE(SUM(u.prompt_tokens+u.completion_tokens),0) AS tokens_total "
                "FROM keys k LEFT JOIN usage u ON u.key_id=k.id GROUP BY k.id ORDER BY k.id",
                (since, since)).fetchall()
        return [dict(r) for r in rows]

    # ledger
    def usage_today(self, key_id: int) -> tuple[int, int]:
        with self.conn() as c:
            r = c.execute(
                "SELECT COALESCE(SUM(prompt_tokens+completion_tokens),0) t, COUNT(*) n "
                "FROM usage WHERE key_id=? AND ts>=?", (key_id, day_start())).fetchone()
        return int(r["t"]), int(r["n"])

    def record_usage(self, key_id, member, model, prompt, completion, ms, status, estimated) -> None:
        with self.conn() as c:
            c.execute(
                "INSERT INTO usage(ts,key_id,member,model,prompt_tokens,completion_tokens,ms,status,"
                "estimated) VALUES(?,?,?,?,?,?,?,?,?)",
                (time.time(), key_id, member, model, prompt, completion, ms, status, int(estimated)))

    def served_by_member(self) -> dict[str, dict]:
        with self.conn() as c:
            rows = c.execute(
                "SELECT member, COUNT(*) n, COALESCE(SUM(prompt_tokens+completion_tokens),0) t "
                "FROM usage WHERE status=200 GROUP BY member").fetchall()
        return {r["member"]: {"requests": r["n"], "tokens": r["t"]} for r in rows}
