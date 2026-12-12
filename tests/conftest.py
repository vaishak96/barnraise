"""Test harness: fake Ollama-like backends, real agents and a real pool on ports 8740-8749."""

from __future__ import annotations

import http.client
import json
import socket
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from barnraise.agent import Agent
from barnraise.agent import make_server as make_agent_server
from barnraise.db import DB
from barnraise.pool import Pool
from barnraise.pool import make_server as make_pool_server
from barnraise.util import new_secret

PORTS = list(range(8740, 8750))
_used: set[int] = set()
_lock = threading.Lock()


def grab_port() -> int:
    with _lock:
        for p in PORTS:
            if p in _used:
                continue
            s = socket.socket()
            s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            try:
                s.bind(("127.0.0.1", p))
            except OSError:
                continue
            finally:
                s.close()
            _used.add(p)
            return p
    raise RuntimeError("no free port in 8740-8749")


def release_port(p: int) -> None:
    with _lock:
        _used.discard(p)


class FakeBackend:
    """Ollama-like: /api/tags, /api/ps, /v1/chat/completions (stream + non-stream)."""

    def __init__(self, label: str, models=("m1",), loaded=(), delay=0.0, mode="ok", ollama=True):
        self.label, self.models, self.loaded = label, list(models), list(loaded)
        self.delay, self.mode, self.ollama = delay, mode, ollama
        self.requests = 0
        self.port = grab_port()
        fb = self

        class H(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.0"

            def log_message(self, *a):
                pass

            def j(self, status, obj):
                b = json.dumps(obj).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(b)))
                self.end_headers()
                self.wfile.write(b)

            def do_GET(self):  # noqa: N802
                if fb.ollama and self.path == "/api/tags":
                    return self.j(200, {"models": [{"name": m} for m in fb.models]})
                if fb.ollama and self.path == "/api/ps":
                    return self.j(200, {"models": [{"name": m} for m in fb.loaded]})
                if self.path == "/v1/models":
                    return self.j(200, {"data": [{"id": m} for m in fb.models]})
                self.j(404, {})

            def do_POST(self):  # noqa: N802
                req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                fb.requests += 1
                time.sleep(fb.delay)
                if fb.mode == "500":
                    return self.j(500, {"error": "boom"})
                words = f"{fb.label} says hello world".split()
                if not req.get("stream"):
                    return self.j(200, {"choices": [{"message": {"role": "assistant",
                                                                 "content": " ".join(words)}}],
                                        "usage": {"prompt_tokens": 7, "completion_tokens": len(words)}})
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                for i, w in enumerate(words):
                    c = {"choices": [{"delta": {"content": w + " "}}]}
                    self.wfile.write(f"data: {json.dumps(c)}\n\n".encode())
                    self.wfile.flush()
                    if fb.mode == "die_mid_stream" and i == 1:
                        return  # connection closes without [DONE]
                if (req.get("stream_options") or {}).get("include_usage"):
                    u = {"choices": [], "usage": {"prompt_tokens": 7, "completion_tokens": len(words)}}
                    self.wfile.write(f"data: {json.dumps(u)}\n\n".encode())
                self.wfile.write(b"data: [DONE]\n\n")

        self.srv = ThreadingHTTPServer(("127.0.0.1", self.port), H)
        self.srv.daemon_threads = True
        threading.Thread(target=self.srv.serve_forever, daemon=True).start()

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def close(self) -> None:
        self.srv.shutdown()
        self.srv.server_close()
        release_port(self.port)


class Member:
    def __init__(self, agent: Agent, srv, port: int, backend: FakeBackend | None):
        self.agent, self.srv, self.port, self.backend = agent, srv, port, backend
        self.name = agent.cfg["name"]

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def kill(self) -> None:
        """Simulate the machine dying: close the agent's listening socket."""
        self.srv.shutdown()
        self.srv.server_close()
        release_port(self.port)
        self.port = 0


class Cluster:
    def __init__(self, tmp_path):
        self.db = DB(tmp_path / "pool.db")
        self.db.set_meta("name", "testpool")
        self.pool = Pool(self.db, read_timeout=5, poll_every=60)
        self.port = grab_port()
        self.srv = make_pool_server(self.pool, "127.0.0.1", self.port)
        threading.Thread(target=self.srv.serve_forever, daemon=True).start()
        self.members: dict[str, Member] = {}
        self.key = self.db.create_key("tester")

    def add(self, name, own=False, backend: FakeBackend | None = None, models=("*",), has=("m1",), max_concurrent=2,
            idle_fn=lambda: 9999.0, now_fn=None, idle_only=0, schedule=None, register=True, **bk) -> Member:
        backend = backend or FakeBackend(name, models=has, **bk)
        cfg = {"name": name, "backend_url": backend.url, "backend_kind": "auto", "models": list(models),
               "max_concurrent": max_concurrent, "idle_only": idle_only, "schedule": schedule,
               "token": new_secret("bra_"), "control_token": new_secret("brc_"),
               "pool_urls": [f"http://127.0.0.1:{self.port}"]}
        port = grab_port()
        cfg["advertise"] = f"http://127.0.0.1:{port}"
        kw = {"idle_fn": idle_fn}
        if now_fn:
            kw["now_fn"] = now_fn
        agent = Agent(cfg, **kw)
        srv = make_agent_server(agent, "127.0.0.1", port)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        m = Member(agent, srv, port, backend)
        self.members[name] = m
        if register:
            cfg["invite_secret"] = self.db.create_invite(1, 1, own)
            assert agent.register_once()
        return m

    def refresh(self) -> None:
        self.pool.poll_all()

    def request(self, body: dict, key: str | None = None, headers: dict | None = None):
        """POST /v1/chat/completions; returns (status, headers, raw bytes)."""
        c = http.client.HTTPConnection("127.0.0.1", self.port, timeout=15)
        h = {"Content-Type": "application/json", "Authorization": f"Bearer {key or self.key}"}
        h.update(headers or {})
        c.request("POST", "/v1/chat/completions", json.dumps(body), h)
        r = c.getresponse()
        data = r.read()
        out = (r.status, {k.lower(): v for k, v in r.getheaders()}, data)
        c.close()
        return out

    def get(self, path: str, key: str | None = None, headers=None):
        c = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        h = dict(headers or {})
        if key is not False:
            h["Authorization"] = f"Bearer {key or self.key}"
        c.request("GET", path, headers=h)
        r = c.getresponse()
        return r.status, json.loads(r.read() or b"{}")

    def close(self) -> None:
        self.pool.stop()
        self.srv.shutdown()
        self.srv.server_close()
        release_port(self.port)
        for m in self.members.values():
            if m.port:
                m.kill()
            if m.backend:
                m.backend.close()


@pytest.fixture
def cluster(tmp_path):
    c = Cluster(tmp_path)
    yield c
    c.close()


CHAT = {"model": "m1", "messages": [{"role": "user", "content": "hi"}]}
