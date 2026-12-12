"""Dashboard hardening, idle/schedule parsing, discovery fallbacks, CLI."""

import http.client
import json
import subprocess
import threading
from datetime import datetime

import pytest

from barnraise import discover, idle
from barnraise.cli import main
from barnraise.dashboard import make_dashboard
from conftest import CHAT, grab_port, release_port


@pytest.fixture
def dash(cluster):
    port = grab_port()
    srv = make_dashboard(cluster.pool, port)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    yield cluster, port
    srv.shutdown()
    srv.server_close()
    release_port(port)


def req(port, method, path, body=None, headers=None):
    h = {"Host": f"127.0.0.1:{port}", **(headers or {})}
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    c.putrequest(method, path, skip_host=True, skip_accept_encoding=True)
    for k, v in h.items():
        c.putheader(k, v)
    if body is not None:
        c.putheader("Content-Length", str(len(body)))
    c.endheaders(body)
    r = c.getresponse()
    out = r.status, {k.lower(): v for k, v in r.getheaders()}, r.read()
    c.close()
    return out


def test_dashboard_page_and_state(dash):
    cluster, port = dash
    cluster.add("a")
    cluster.refresh()
    cluster.request(CHAT)
    s, h, body = req(port, "GET", "/")
    assert s == 200 and b"Members can read every prompt" in body
    assert "default-src 'none'" in h["content-security-policy"] and "connect-src 'self'" in h["content-security-policy"]
    assert b"innerHTML" not in body  # untrusted names are only ever set via textContent
    s, _, body = req(port, "GET", "/api/state")
    d = json.loads(body)
    assert d["members"][0]["name"] == "a" and d["members"][0]["served"]["requests"] == 1
    assert d["keys"][0]["tokens_today"] == 11 and "hash" not in d["keys"][0]


def test_dashboard_rejects_foreign_host_and_origin(dash):
    _, port = dash
    assert req(port, "GET", "/api/state", headers={"Host": "evil.example"})[0] == 403
    assert req(port, "GET", "/api/state", headers={"Host": f"127.0.0.1:{port}.evil.com"})[0] == 403
    assert req(port, "GET", "/api/state", headers={"Origin": "http://evil.example"})[0] == 403
    assert req(port, "GET", "/api/state", headers={"Origin": f"http://127.0.0.1:{port}"})[0] == 200


def test_dashboard_post_is_json_only_with_origin_and_cap(dash):
    cluster, port = dash
    cluster.add("a")
    ok = {"Content-Type": "application/json", "Origin": f"http://127.0.0.1:{port}"}
    body = json.dumps({"name": "a"}).encode()
    assert req(port, "POST", "/api/members/remove", body,
               {"Content-Type": "text/plain", "Origin": ok["Origin"]})[0] == 415
    assert req(port, "POST", "/api/members/remove", body, {"Content-Type": "application/json"})[0] == 403
    assert req(port, "POST", "/api/members/remove", body,
               {**ok, "Origin": "http://evil.example"})[0] == 403
    assert req(port, "POST", "/api/members/remove", b"x" * 10000, ok)[0] == 413
    assert cluster.db.member("a") is not None
    assert req(port, "POST", "/api/members/remove", body, ok)[0] == 200
    assert cluster.db.member("a") is None


def test_dashboard_binds_loopback_only(dash):
    _, port = dash
    out = subprocess.run(["lsof", "-nP", f"-iTCP:{port}", "-sTCP:LISTEN"], capture_output=True, text=True).stdout
    assert "127.0.0.1:" in out and "*:" not in out


def test_schedule_parsing():
    assert idle.in_schedule("22:00-07:00", datetime(2026, 1, 1, 23, 0))
    assert idle.in_schedule("22:00-07:00", datetime(2026, 1, 1, 3, 0))
    assert not idle.in_schedule("22:00-07:00", datetime(2026, 1, 1, 12, 0))
    assert idle.in_schedule("09:00-17:00", datetime(2026, 1, 1, 12, 0))
    assert not idle.in_schedule("09:00-17:00", datetime(2026, 1, 1, 18, 0))
    for bad in ("nonsense", "25:00-01:00", "9-17"):
        with pytest.raises(ValueError):
            idle.parse_schedule(bad)


def test_idle_seconds_parses_ioreg(monkeypatch):
    class R:
        stdout = '  | |   "HIDIdleTime" = 4200000000\n'

    monkeypatch.setattr(idle.sys, "platform", "darwin")
    monkeypatch.setattr(idle, "_cache", (0.0, None))
    monkeypatch.setattr(idle.subprocess, "run", lambda *a, **k: R())
    assert idle.idle_seconds() == pytest.approx(4.2)


def test_discovery_degrades_without_zeroconf(monkeypatch):
    monkeypatch.setattr(discover, "available", lambda: False)
    assert discover.browse("pool", 0.1) == []
    assert discover.announce("agent", "x", "192.168.1.5", 1) is None


def test_loopback_hosts_are_never_announced():
    assert discover.announce("agent", "x", "127.0.0.1", 8742) is None


def test_cli_end_to_end_state(tmp_path, monkeypatch, capsys):
    monkeypatch.setenv("BARNRAISE_HOME", str(tmp_path / "h"))
    main(["init", "--name", "testpool"])
    main(["keys", "create", "alice", "--daily-tokens", "100"])
    secret = capsys.readouterr().out.strip().splitlines()[-1]
    assert secret.startswith("br-")
    main(["keys"])
    listing = capsys.readouterr().out
    assert "alice" in listing and secret not in listing
    main(["invite", "--own", "--url", "http://10.0.0.5:8740"])
    code = capsys.readouterr().out.strip()
    assert code.startswith("br1_")
    with pytest.raises(SystemExit):  # must choose what to share
        main(["join", code, "--name", "laptop"])
    main(["join", code, "--name", "laptop", "--models", "m1", "--host", "loopback", "--port", "8749"])
    cfg = json.loads((tmp_path / "h" / "agent.json").read_text())
    assert cfg["models"] == ["m1"] and cfg["pool_urls"] == ["http://10.0.0.5:8740"]
    assert oct((tmp_path / "h" / "agent.json").stat().st_mode)[-3:] == "600"
    main(["keys", "revoke", "alice"])
    assert "revoked" in capsys.readouterr().out


def test_cli_leave_without_running_agent(tmp_path, monkeypatch, capsys):
    monkeypatch.setenv("BARNRAISE_HOME", str(tmp_path / "h"))
    main(["init", "--name", "p"])
    main(["invite", "--url", "http://127.0.0.1:9"])
    code = capsys.readouterr().out.strip().splitlines()[-1]
    main(["join", code, "--all-models", "--host", "loopback", "--port", "8749", "--name", "m"])
    main(["leave"])
    assert json.loads((tmp_path / "h" / "agent.json").read_text())["left"] is True
    with pytest.raises(SystemExit):  # an agent that left refuses to start
        from barnraise.agent import run_agent
        run_agent("127.0.0.1", 8749, mdns=False)


def test_ledger_never_stores_prompt_text(cluster):
    cluster.add("a")
    cluster.refresh()
    cluster.request({**CHAT, "messages": [{"role": "user", "content": "SECRET-PROMPT-XYZ"}]})
    blob = b"".join(p.read_bytes() for p in cluster.db.path.parent.glob("pool.db*"))
    assert b"SECRET-PROMPT-XYZ" not in blob and b"says hello" not in blob
