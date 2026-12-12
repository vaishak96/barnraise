"""Member agent: enforces the owner's rules in front of a local Ollama / llama.cpp backend."""

from __future__ import annotations

import http.client
import json
import threading
import time
from datetime import datetime
from http.server import ThreadingHTTPServer
from pathlib import Path

from . import __version__, discover
from .backend import Backend
from .idle import idle_seconds, in_schedule
from .util import ApiError, JSONHandler, home, read_json_file, same, split_url, write_json_file

CHAT = "/v1/chat/completions"


def agent_file() -> Path:
    return home() / "agent.json"


class Agent:
    """State + rules. `idle_fn` and `now_fn` are injectable so tests need no real idle source."""

    def __init__(self, cfg: dict, save=None, idle_fn=idle_seconds, now_fn=datetime.now):
        self.cfg = cfg
        self.save = save or (lambda c: None)
        self.idle_fn, self.now_fn = idle_fn, now_fn
        self.backend = Backend(cfg["backend_url"], cfg.get("backend_kind", "auto"),
                               cfg.get("backend_key"))
        self.lock = threading.Lock()
        self.in_flight = 0
        self.registered = False
        self.register_error = ""
        self._stop = threading.Event()
        self.announcement = None

    # ---- rules -------------------------------------------------------
    def evaluate(self) -> tuple[bool, str]:
        c = self.cfg
        if c.get("left"):
            return False, "left the pool"
        if c.get("paused"):
            return False, "paused by owner"
        if c.get("schedule") and not in_schedule(c["schedule"], self.now_fn()):
            return False, "outside schedule"
        if c.get("idle_only"):
            idle = self.idle_fn()
            if idle is None:
                return False, "idle time unknown (idle-only fails closed)"
            if idle < c["idle_only"]:
                return False, "owner is using this machine"
        return True, "ok"

    def allowed_models(self) -> tuple[list[str], list[str], bool]:
        installed = self.backend.models()
        if installed is None:
            return [], [], False
        allow = self.cfg.get("models", [])
        names = installed if "*" in allow else [m for m in installed if m in allow]
        return names, self.backend.loaded(names), True

    def info(self) -> dict:
        ok, reason = self.evaluate()
        models, loaded, backend_ok = self.allowed_models()
        if ok and not backend_ok:
            ok, reason = False, "backend unreachable"
        return {"name": self.cfg["name"], "version": __version__, "backend": self.backend.kind,
                "models": models, "loaded": loaded, "in_flight": self.in_flight,
                "max_concurrent": self.cfg["max_concurrent"], "accepting": ok, "reason": reason}

    def acquire(self) -> None:
        with self.lock:
            if self.in_flight >= self.cfg["max_concurrent"]:
                raise ApiError(503, "busy: member at max concurrent requests")
            self.in_flight += 1

    def release(self) -> None:
        with self.lock:
            self.in_flight -= 1

    # ---- registration with the pool ---------------------------------
    def pool_urls(self) -> list[str]:
        urls = list(self.cfg.get("pool_urls") or [])
        if not urls and discover.available():
            want = self.cfg.get("pool_name", "")
            urls = [f"http://{s['host']}:{s['port']}" for s in discover.browse("pool", 3)
                    if not want or s["name"] == want]
        return urls

    def register_once(self) -> bool:
        body = {"name": self.cfg["name"], "url": self.cfg["advertise"], "token": self.cfg["token"]}
        if self.cfg.get("invite_secret"):
            body["invite"] = self.cfg["invite_secret"]
        for url in self.pool_urls():
            try:
                host, port = split_url(url)
                c = http.client.HTTPConnection(host, port, timeout=5)
                c.request("POST", "/pool/register", json.dumps(body),
                          {"Content-Type": "application/json"})
                r = c.getresponse()
                data = r.read()
                c.close()
            except (OSError, ValueError, http.client.HTTPException):
                continue
            if r.status == 200:
                self.cfg.pop("invite_secret", None)
                self.cfg["registered"] = True
                self.save(self.cfg)
                self.registered, self.register_error = True, ""
                return True
            if r.status in (401, 403):
                self.register_error = f"pool rejected registration: {data[:120].decode(errors='replace')}"
                return False
        return False

    def register_loop(self) -> None:
        while not self._stop.is_set() and not self.cfg.get("left"):
            if self.register_once() or self.register_error:
                return
            self._stop.wait(3)

    def start_background(self) -> None:
        threading.Thread(target=self.register_loop, daemon=True).start()

    def leave(self) -> None:
        """Stop serving at once (persisted) and tell the pool, best effort."""
        self.cfg["left"] = True
        self.save(self.cfg)
        notify_pool_leave(self.cfg)

    def stop(self) -> None:
        self._stop.set()
        if self.announcement:
            self.announcement.close()


def notify_pool_leave(cfg: dict) -> bool:
    for url in cfg.get("pool_urls") or []:
        try:
            host, port = split_url(url)
            c = http.client.HTTPConnection(host, port, timeout=3)
            c.request("POST", "/pool/leave", json.dumps({"name": cfg["name"]}),
                      {"Content-Type": "application/json", "Authorization": f"Bearer {cfg['token']}"})
            r = c.getresponse()
            r.read()
            c.close()
            if r.status == 200:
                return True
        except (OSError, ValueError, http.client.HTTPException):
            continue
    return False


class AgentHandler(JSONHandler):
    agent: Agent

    def authed(self) -> bool:
        return same(self.bearer(), self.agent.cfg["token"])

    def do_GET(self):  # noqa: N802
        self.handle_errors(self._get)

    def do_POST(self):  # noqa: N802
        self.handle_errors(self._post)

    def _control_guard(self) -> None:
        if self.client_address[0] not in ("127.0.0.1", "::1"):
            raise ApiError(403, "control endpoints are loopback only")
        if not same(self.bearer(), self.agent.cfg["control_token"]):
            raise ApiError(401, "bad control token")

    def _get(self):
        if self.path == "/barnraise/info":
            if not self.authed():
                raise ApiError(401, "agent token required")
            return self.send_json(200, self.agent.info())
        if self.path == "/barnraise/control/status":
            self._control_guard()
            return self.send_json(200, {**self.agent.info(), "registered": self.agent.registered,
                                        "register_error": self.agent.register_error})
        raise ApiError(404, "not found")

    def _post(self):
        a = self.agent
        if self.path.startswith("/barnraise/control/"):
            self._control_guard()
            self.read_json(4096)
            act = self.path.rsplit("/", 1)[1]
            if act == "leave":
                a.leave()
            elif act in ("pause", "resume"):
                a.cfg["paused"] = act == "pause"
                a.save(a.cfg)
            else:
                raise ApiError(404, "unknown action")
            return self.send_json(200, {"ok": True, **a.info()})
        if self.path != CHAT:
            raise ApiError(404, "not found")
        if not self.authed():
            raise ApiError(401, "agent token required")
        body = self.read_body()
        try:
            req = json.loads(body)
            model = req["model"]
        except (ValueError, KeyError, TypeError):
            raise ApiError(400, "JSON body with a model is required") from None
        ok, reason = a.evaluate()
        if not ok:
            raise ApiError(503, f"not accepting: {reason}")
        models, _, _ = a.allowed_models()
        if model not in models:
            raise ApiError(404, f"model {model!r} is not shared by this member")
        a.acquire()
        self.released = False
        try:
            self._proxy(body)
        finally:
            if not self.released:
                a.release()

    def _proxy(self, body: bytes) -> None:
        b = self.agent.backend
        c = b.connect(timeout=self.agent.cfg.get("timeout", 600))
        try:
            try:
                c.request("POST", CHAT, body, b.headers())
                r = c.getresponse()
            except (OSError, http.client.HTTPException) as e:
                raise ApiError(502, f"backend error: {e}") from e
            self.send_response(r.status)
            self.send_header("Content-Type", r.getheader("Content-Type", "application/json"))
            if r.getheader("Content-Length"):
                self.send_header("Content-Length", r.getheader("Content-Length"))
            self.end_headers()
            chunk = r.read1(8192)
            while chunk:
                nxt = r.read1(8192)
                if not nxt:
                    self.agent.release()  # free the slot before the last bytes reach the pool
                    self.released = True
                self.wfile.write(chunk)
                chunk = nxt
        except (OSError, http.client.HTTPException):
            pass  # backend or client went away mid-body; closing the socket signals truncation
        finally:
            c.close()


def make_server(agent: Agent, host: str, port: int) -> ThreadingHTTPServer:
    handler = type("H", (AgentHandler,), {"agent": agent})
    srv = ThreadingHTTPServer((host, port), handler)
    srv.daemon_threads = True
    return srv


def run_agent(host: str, port: int, mdns: bool = True) -> None:
    cfg = read_json_file(agent_file())
    if not cfg:
        raise SystemExit("no agent config: run `barnraise join <invite>` first")
    if cfg.get("left"):
        raise SystemExit("this machine has left the pool; run `barnraise join` with a new invite")
    agent = Agent(cfg, save=lambda c: write_json_file(agent_file(), c))
    srv = make_server(agent, host, port)
    agent.start_background()
    if mdns:
        agent.announcement = discover.announce("agent", cfg["name"], host, port, {"v": __version__})
    shares = "all installed models" if "*" in cfg["models"] else ", ".join(cfg["models"])
    print(f"agent {cfg['name']!r} on http://{host}:{port}  backend {cfg['backend_url']}")
    print(f"sharing: {shares}; max concurrent {cfg['max_concurrent']}; "
          f"idle-only {cfg.get('idle_only') or 'off'}; schedule {cfg.get('schedule') or 'off'}")
    print("Reminder: the pool can read every prompt this machine serves.")
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        agent.stop()
        time.sleep(0)
