"""Small shared helpers: tokens, hashing, invites, JSON HTTP handler base, LAN address."""

from __future__ import annotations

import base64
import hashlib
import hmac
import json
import os
import re
import secrets
import socket
import stat
import tempfile
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler
from pathlib import Path
from urllib.parse import urlsplit

MAX_BODY = 8 * 1024 * 1024
NAME_RE = re.compile(r"^[A-Za-z0-9._-]{1,40}$")


def home() -> Path:
    p = Path(os.environ.get("BARNRAISE_HOME") or Path.home() / ".barnraise")
    p.mkdir(parents=True, exist_ok=True)
    os.chmod(p, 0o700)
    return p


def new_secret(prefix: str) -> str:
    return prefix + secrets.token_urlsafe(32)


def sha(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()


def same(a: str, b: str) -> bool:
    return hmac.compare_digest(a.encode(), b.encode())


def read_json_file(path: Path, default=None):
    try:
        return json.loads(path.read_text())
    except FileNotFoundError:
        return default


def write_json_file(path: Path, data) -> None:
    """Atomic write, mode 600 (files hold tokens)."""
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=path.name)
    with os.fdopen(fd, "w") as f:
        json.dump(data, f, indent=2)
    os.chmod(tmp, stat.S_IRUSR | stat.S_IWUSR)
    os.replace(tmp, path)


def encode_invite(urls: list[str], secret: str, pool_name: str) -> str:
    raw = json.dumps({"u": urls, "s": secret, "n": pool_name}, separators=(",", ":"))
    return "br1_" + base64.urlsafe_b64encode(raw.encode()).decode().rstrip("=")


def decode_invite(code: str) -> dict:
    code = code.strip()
    if not code.startswith("br1_"):
        raise ValueError("not a barnraise invite (expected br1_...)")
    body = code[4:]
    try:
        data = json.loads(base64.urlsafe_b64decode(body + "=" * (-len(body) % 4)))
        if not isinstance(data["s"], str) or not isinstance(data["u"], list):
            raise ValueError
    except Exception as e:  # noqa: BLE001
        raise ValueError("invite code is damaged") from e
    return {"urls": [str(u) for u in data["u"]], "secret": data["s"], "name": str(data.get("n", ""))}


def lan_ip() -> str | None:
    """Address of the primary LAN interface (UDP connect sends no packets)."""
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        s.connect(("10.255.255.255", 9))
        ip = s.getsockname()[0]
        return None if ip.startswith("127.") else ip
    except OSError:
        return None
    finally:
        s.close()


def resolve_bind(spec: str, default: str = "127.0.0.1") -> str:
    """'lan' -> LAN interface address, 'loopback' -> 127.0.0.1, else the literal address."""
    if spec == "lan":
        return lan_ip() or default
    if spec in ("loopback", "local"):
        return "127.0.0.1"
    return spec


def split_url(url: str) -> tuple[str, int]:
    u = urlsplit(url)
    if u.scheme not in ("http", "https") or not u.hostname:
        raise ValueError(f"bad url: {url!r}")
    return u.hostname, u.port or (443 if u.scheme == "https" else 80)


class ApiError(Exception):
    def __init__(self, status: int, message: str):
        super().__init__(message)
        self.status, self.message = status, message


class JSONHandler(BaseHTTPRequestHandler):
    """Base handler: JSON replies, bearer parsing, capped JSON bodies, quiet logs."""

    server_version = "barnraise"
    protocol_version = "HTTP/1.0"  # close-delimited bodies keep streaming simple

    def log_message(self, fmt, *args):  # noqa: D401
        pass

    def send_json(self, status: int, obj, extra: dict | None = None) -> None:
        body = json.dumps(obj).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        for k, v in (extra or {}).items():
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(body)

    def bearer(self) -> str:
        h = self.headers.get("Authorization", "")
        return h[7:].strip() if h.lower().startswith("bearer ") else ""

    def read_body(self, cap: int = MAX_BODY) -> bytes:
        try:
            n = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            raise ApiError(400, "bad Content-Length") from None
        if n < 0 or n > cap:
            raise ApiError(413, f"body over {cap} bytes")
        return self.rfile.read(n)

    def read_json(self, cap: int = MAX_BODY) -> dict:
        ctype = self.headers.get("Content-Type", "").split(";")[0].strip().lower()
        if ctype != "application/json":
            raise ApiError(415, "Content-Type must be application/json")
        try:
            data = json.loads(self.read_body(cap) or b"{}")
        except ValueError:
            raise ApiError(400, "invalid JSON") from None
        if not isinstance(data, dict):
            raise ApiError(400, "JSON object expected")
        return data

    def handle_errors(self, fn) -> None:
        try:
            fn()
        except ApiError as e:
            self.send_json(e.status, {"error": {"message": e.message}})
        except (BrokenPipeError, ConnectionResetError):
            pass
        except Exception as e:  # noqa: BLE001 - never kill the server thread
            try:
                self.send_json(HTTPStatus.INTERNAL_SERVER_ERROR, {"error": {"message": str(e)[:200]}})
            except OSError:
                pass
