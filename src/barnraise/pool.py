"""Pool: OpenAI-compatible endpoint that routes whole requests to the best member, with failover."""

from __future__ import annotations

import http.client
import json
import threading
import time
from http.server import ThreadingHTTPServer
from urllib.parse import urlsplit

from . import discover
from .db import DB
from .util import NAME_RE, ApiError, JSONHandler, same, split_url

CHAT = "/v1/chat/completions"
POLL_EVERY = 3.0
QUARANTINE = 5.0
CONNECT_TIMEOUT = 3.0


class MemberState:
    """In-memory, per-member dynamic state. Membership itself lives in SQLite."""

    def __init__(self):
        self.info: dict = {}
        self.healthy = False
        self.in_flight = 0
        self.quarantine_until = 0.0
        self.latency: float | None = None
        self.last_used = 0.0
        self.last_error = ""


class Pool:
    def __init__(self, db: DB, read_timeout: float = 600.0, poll_every: float = POLL_EVERY):
        self.db = db
        self.read_timeout, self.poll_every = read_timeout, poll_every
        self.lock = threading.Lock()
        self.state: dict[str, MemberState] = {}
        self.key_in_flight: dict[int, int] = {}
        self._stop = threading.Event()
        self.announcement = None

    # ---- membership + health ----------------------------------------
    def st(self, name: str) -> MemberState:
        with self.lock:
            return self.state.setdefault(name, MemberState())

    def poll(self, m: dict) -> None:
        s = self.st(m["name"])
        try:
            host, port = split_url(m["url"])
            c = http.client.HTTPConnection(host, port, timeout=CONNECT_TIMEOUT)
            c.request("GET", "/barnraise/info", headers={"Authorization": f"Bearer {m['token']}"})
            r = c.getresponse()
            data = r.read()
            c.close()
            if r.status != 200:
                raise OSError(f"info returned {r.status}")
            s.info, s.healthy, s.last_error = json.loads(data), True, ""
        except (OSError, ValueError, http.client.HTTPException) as e:
            s.healthy, s.last_error = False, str(e)[:120]

    def poll_all(self) -> None:
        names = set()
        for m in self.db.members():
            names.add(m["name"])
            self.poll(m)
        with self.lock:
            for gone in set(self.state) - names:
                del self.state[gone]

    def start(self) -> None:
        def loop():
            while not self._stop.is_set():
                try:
                    self.poll_all()
                except Exception:  # noqa: BLE001
                    pass
                self._stop.wait(self.poll_every)
        threading.Thread(target=loop, daemon=True).start()

    def stop(self) -> None:
        self._stop.set()
        if self.announcement:
            self.announcement.close()

    # ---- routing -----------------------------------------------------
    def candidates(self, model: str, keep_local: bool, exclude: set[str]) -> tuple[list[dict], bool]:
        """Ranked eligible members, plus whether any member lists the model at all."""
        now = time.monotonic()
        eligible, listed = [], False
        for m in self.db.members():
            if keep_local and not m["own"]:
                continue
            s = self.st(m["name"])
            if not s.healthy or model not in s.info.get("models", []):
                continue
            listed = True
            if m["name"] in exclude or now < s.quarantine_until or not s.info.get("accepting"):
                continue
            cap = max(1, int(s.info.get("max_concurrent", 1)))
            busy = max(s.in_flight, int(s.info.get("in_flight", 0)))
            if busy >= cap:
                continue
            eligible.append((m, s, busy / cap))
        lats = [s.latency for _, s, _ in eligible if s.latency is not None]
        best = min(lats) if lats else 0.0
        ranked = []
        for m, s, ratio in eligible:
            slow = s.latency is not None and s.latency > 2 * best + 0.05  # clearly slower, not noise
            score = ratio * 10 + (0 if model in s.info.get("loaded", []) else 3) + (2 if slow else 0)
            ranked.append((score, s.last_used, m))
        ranked.sort(key=lambda t: (t[0], t[1]))
        return [m for _, _, m in ranked], listed

    def models(self, keep_local: bool = False) -> list[str]:
        out: set[str] = set()
        for m in self.db.members():
            s = self.st(m["name"])
            if s.healthy and s.info.get("accepting") and (m["own"] or not keep_local):
                out.update(s.info.get("models", []))
        return sorted(out)

    # ---- dashboard snapshot -----------------------------------------
    def snapshot(self) -> dict:
        served = self.db.served_by_member()
        members = []
        for m in self.db.members():
            s, i = self.st(m["name"]), self.st(m["name"]).info
            members.append({
                "name": m["name"], "url": m["url"], "own": bool(m["own"]), "healthy": s.healthy,
                "accepting": bool(i.get("accepting")) and s.healthy,
                "reason": i.get("reason", "") if s.healthy else (s.last_error or "no answer"),
                "models": i.get("models", []),
                "loaded": i.get("loaded", []), "in_flight": max(s.in_flight, i.get("in_flight", 0)),
                "max_concurrent": i.get("max_concurrent", 0),
                "latency_ms": None if s.latency is None else round(s.latency * 1000),
                "served": served.get(m["name"], {"requests": 0, "tokens": 0})})
        keys = [{k: v for k, v in kk.items() if k != "hash"} for kk in self.db.keys_with_usage()]
        return {"pool": self.db.get_meta("name", "pool"), "members": members, "keys": keys,
                "time": time.time()}


# ---- HTTP -------------------------------------------------------------
def _estimate_tokens(text: str) -> int:
    return max(1, len(text) // 4)


class PoolHandler(JSONHandler):
    pool: Pool

    def do_GET(self):  # noqa: N802
        self.handle_errors(self._get)

    def do_POST(self):  # noqa: N802
        self.handle_errors(self._post)

    def _key(self) -> dict:
        key = self.pool.db.key_by_secret(self.bearer()) if self.bearer() else None
        if not key:
            raise ApiError(401, "valid API key required (Authorization: Bearer br-...)")
        return key

    def _keep_local(self, key: dict) -> bool:
        return bool(key["keep_local"]) or self.headers.get("X-Barnraise-Keep-Local", "") == "1"

    def _get(self):
        if urlsplit(self.path).path == "/v1/models":
            key = self._key()
            data = [{"id": m, "object": "model", "owned_by": "barnraise"}
                    for m in self.pool.models(self._keep_local(key))]
            return self.send_json(200, {"object": "list", "data": data})
        raise ApiError(404, "not found")

    def _post(self):
        path = urlsplit(self.path).path
        if path == "/pool/register":
            return self._register()
        if path == "/pool/leave":
            return self._leave()
        if path == CHAT:
            return self._chat()
        raise ApiError(404, "not found")

    # ---- membership endpoints ---------------------------------------
    def _register(self):
        d = self.read_json(16384)
        name, url, token = d.get("name"), d.get("url"), d.get("token")
        if not (isinstance(name, str) and NAME_RE.match(name) and isinstance(url, str)
                and isinstance(token, str) and 16 <= len(token) <= 200):
            raise ApiError(400, "need name, url, token")
        try:
            split_url(url)
        except ValueError:
            raise ApiError(400, "bad url") from None
        db = self.pool.db
        existing = db.member(name)
        if existing and same(existing["token"], token):
            db.upsert_member(name, url, token, bool(existing["own"]))  # address update
        else:
            if existing:
                raise ApiError(403, "name already taken")
            invite = d.get("invite")
            spent = db.consume_invite(invite) if isinstance(invite, str) else None
            if spent is None:
                raise ApiError(403, "invite invalid, expired or used up")
            db.upsert_member(name, url, token, spent["own"])
        m = db.member(name)
        self.pool.poll(m)
        self.send_json(200, {"ok": True, "pool": db.get_meta("name", "pool")})

    def _leave(self):
        d = self.read_json(4096)
        m = self.pool.db.member(str(d.get("name", "")))
        if not m or not same(m["token"], self.bearer()):
            raise ApiError(401, "unknown member or bad token")
        self.pool.db.remove_member(m["name"])
        self.pool.st(m["name"]).healthy = False
        self.send_json(200, {"ok": True})

    # ---- chat ---------------------------------------------------------
    def _chat(self):
        pool = self.pool
        key = self._key()
        try:
            req = json.loads(self.read_body())
            model, stream = req["model"], bool(req.get("stream"))
            if not isinstance(model, str):
                raise TypeError
        except (ValueError, KeyError, TypeError):
            raise ApiError(400, "JSON body with a string model is required") from None
        tokens, reqs = pool.db.usage_today(key["id"])
        if key["daily_requests"] and reqs >= key["daily_requests"]:
            raise ApiError(429, f"daily request quota reached for key {key['name']!r}")
        if key["daily_tokens"] and tokens >= key["daily_tokens"]:
            raise ApiError(429, f"daily token quota reached for key {key['name']!r}")
        with pool.lock:
            if pool.key_in_flight.get(key["id"], 0) >= key["max_concurrent"]:
                raise ApiError(429, f"key {key['name']!r} is at its concurrent limit")
            pool.key_in_flight[key["id"]] = pool.key_in_flight.get(key["id"], 0) + 1
        try:
            self._route(key, req, model, stream)
        finally:
            with pool.lock:
                pool.key_in_flight[key["id"]] -= 1

    def _route(self, key, req, model, stream):
        pool, keep_local = self.pool, self._keep_local(key)
        client_wants_usage = bool((req.get("stream_options") or {}).get("include_usage"))
        if stream:
            req["stream_options"] = {**(req.get("stream_options") or {}), "include_usage": True}
        body = json.dumps(req).encode()
        tried: set[str] = set()
        t0 = time.monotonic()
        while True:
            cands, listed = pool.candidates(model, keep_local, tried)
            if not cands:
                if tried:
                    raise ApiError(503, f"all members for {model!r} failed or are busy")
                if not listed:
                    where = " among your own machines" if keep_local else ""
                    raise ApiError(404, f"no member shares model {model!r}{where}")
                raise ApiError(503, f"no member available for {model!r} right now")
            m = cands[0]
            tried.add(m["name"])
            done = self._attempt(m, key, model, body, stream, client_wants_usage, t0, len(tried))
            if done:
                return

    def _attempt(self, m, key, model, body, stream, client_wants_usage, t0, attempt) -> bool:
        """Try one member. True when the client got a response (success or relayed client error)."""
        pool = self.pool
        s = pool.st(m["name"])
        with pool.lock:
            s.in_flight += 1
            s.last_used = time.monotonic()
        c = None
        t_req = time.monotonic()
        freed = []

        def release() -> None:  # idempotent; called before the final bytes reach the client
            if not freed:
                freed.append(1)
                with pool.lock:
                    s.in_flight -= 1

        def fail(why: str) -> bool:
            s.quarantine_until = time.monotonic() + QUARANTINE
            s.last_error = why[:120]
            return False

        try:
            host, port = split_url(m["url"])
            c = http.client.HTTPConnection(host, port, timeout=CONNECT_TIMEOUT)
            c.connect()
            c.sock.settimeout(pool.read_timeout)
            c.request("POST", CHAT, body, {"Content-Type": "application/json",
                                           "Authorization": f"Bearer {m['token']}"})
            r = c.getresponse()
            hdr = {"X-Barnraise-Member": m["name"], "X-Barnraise-Attempts": str(attempt)}
            if r.status in (401, 403, 429) or r.status >= 500:
                r.read()
                return fail(f"member answered {r.status}")
            if not stream or r.status != 200:
                data = r.read()
                if r.status == 200:
                    json.loads(data)  # truncated or garbage output means failover
                release()
                self.send_response(r.status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                for k, v in hdr.items():
                    self.send_header(k, v)
                self.end_headers()
                self.wfile.write(data)
                if r.status == 200:
                    u = json.loads(data).get("usage") or {}
                    self._ledger(key, m, model, u.get("prompt_tokens", 0),
                                 u.get("completion_tokens", 0), t0, 200, not u)
                    self._observe(s, t_req)
                return True
            return self._stream(r, hdr, m, key, model, client_wants_usage, t0, t_req, s, fail, release)
        except (OSError, ValueError, http.client.HTTPException) as e:
            return fail(f"{type(e).__name__}: {e}")
        finally:
            release()
            if c:
                c.close()

    def _stream(self, r, hdr, m, key, model, client_wants_usage, t0, t_req, s, fail, release) -> bool:
        try:
            first = r.readline()
        except (OSError, http.client.HTTPException) as e:
            return fail(f"{type(e).__name__}: {e}")
        if not first:
            return fail("empty stream")
        try:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            for k, v in hdr.items():
                self.send_header(k, v)
            self.end_headers()
        except OSError:
            return True  # client left before the first byte
        self._observe(s, t_req)
        acc = {"prompt": 0, "completion": 0, "chars": 0, "usage": False, "done": False}
        skip_blank, line, client_gone = False, first, False
        while line:
            drop, skip_blank = self._scan_sse(line, acc, skip_blank, client_wants_usage)
            if acc["done"]:
                release()  # the member is free as soon as it said [DONE]
            if not drop:
                try:
                    self.wfile.write(line)
                except OSError:
                    client_gone = True
                    break
            try:
                line = r.readline()
            except (OSError, http.client.HTTPException):
                break
        tokens = acc["completion"] or _estimate_tokens("x" * acc["chars"])
        if client_gone:
            self._ledger(key, m, model, acc["prompt"], tokens, t0, 499, not acc["usage"])
            return True
        if not acc["done"]:  # member died mid-stream: nothing sane to resume, so say so honestly
            fail("stream ended without [DONE]")
            err = {"error": {"message": f"member {m['name']} failed mid-stream",
                             "type": "member_failed"}}
            try:
                self.wfile.write(f"data: {json.dumps(err)}\n\n".encode())
            except OSError:
                pass
            self._ledger(key, m, model, acc["prompt"], tokens, t0, 502, not acc["usage"])
            return True
        self._ledger(key, m, model, acc["prompt"], tokens, t0, 200, not acc["usage"])
        return True

    @staticmethod
    def _scan_sse(line: bytes, acc: dict, skip_blank: bool, client_wants_usage: bool):
        """Track usage/content of one SSE line; returns (drop_this_line, skip_next_blank)."""
        text = line.decode("utf-8", "replace").strip()
        if skip_blank and not text:
            return True, False
        if not text.startswith("data:"):
            return False, skip_blank
        payload = text[5:].strip()
        if payload == "[DONE]":
            acc["done"] = True
            return False, skip_blank
        if not payload.startswith("{"):
            return False, skip_blank
        try:
            chunk = json.loads(payload)
        except ValueError:
            return False, skip_blank
        drop = False
        if chunk.get("usage"):
            acc["usage"] = True
            acc["prompt"] = chunk["usage"].get("prompt_tokens", 0)
            acc["completion"] = chunk["usage"].get("completion_tokens", 0)
            drop = not client_wants_usage and not chunk.get("choices")
        for ch in chunk.get("choices") or []:
            acc["chars"] += len((ch.get("delta") or {}).get("content") or "")
        return drop, drop

    def _observe(self, s: MemberState, t_req: float) -> None:
        dt = time.monotonic() - t_req
        s.latency = dt if s.latency is None else 0.7 * s.latency + 0.3 * dt

    def _ledger(self, key, m, model, prompt, completion, t0, status, estimated) -> None:
        self.pool.db.record_usage(key["id"], m["name"], model, int(prompt or 0), int(completion or 0),
                                  int((time.monotonic() - t0) * 1000), status, estimated)


def make_server(pool: Pool, host: str, port: int) -> ThreadingHTTPServer:
    handler = type("H", (PoolHandler,), {"pool": pool})
    srv = ThreadingHTTPServer((host, port), handler)
    srv.daemon_threads = True
    return srv


def announce_pool(pool: Pool, host: str, port: int):
    pool.announcement = discover.announce("pool", pool.db.get_meta("name", "pool"), host, port, {})
