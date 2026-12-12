"""Auth on every hop, quotas, keep-local, owner controls, leaving."""

import http.client
import json
import threading
from datetime import datetime

from conftest import CHAT


def raw(host_port, method, path, body=None, headers=None):
    c = http.client.HTTPConnection("127.0.0.1", host_port, timeout=10)
    c.request(method, path, json.dumps(body) if body is not None else None,
              {"Content-Type": "application/json", **(headers or {})})
    r = c.getresponse()
    data = r.read()
    c.close()
    return r.status, data


def test_pool_requires_a_valid_key_on_every_route(cluster):
    cluster.add("a")
    cluster.refresh()
    assert raw(cluster.port, "GET", "/v1/models")[0] == 401
    assert raw(cluster.port, "POST", "/v1/chat/completions", CHAT)[0] == 401
    bad = {"Authorization": "Bearer br-wrong"}
    assert raw(cluster.port, "GET", "/v1/models", headers=bad)[0] == 401
    assert raw(cluster.port, "POST", "/v1/chat/completions", CHAT, bad)[0] == 401
    assert cluster.members["a"].backend.requests == 0


def test_agent_requires_its_token(cluster):
    m = cluster.add("a")
    assert raw(m.port, "GET", "/barnraise/info")[0] == 401
    assert raw(m.port, "POST", "/v1/chat/completions", CHAT)[0] == 401
    wrong = {"Authorization": "Bearer nope"}
    assert raw(m.port, "POST", "/v1/chat/completions", CHAT, wrong)[0] == 401
    good = {"Authorization": f"Bearer {m.agent.cfg['token']}"}
    assert raw(m.port, "GET", "/barnraise/info", headers=good)[0] == 200
    assert m.backend.requests == 0


def test_control_endpoints_need_the_local_control_token(cluster):
    m = cluster.add("a")
    pool_side = {"Authorization": f"Bearer {m.agent.cfg['token']}"}  # the pool's token must not work
    assert raw(m.port, "POST", "/barnraise/control/leave", {}, pool_side)[0] == 401
    ctl = {"Authorization": f"Bearer {m.agent.cfg['control_token']}"}
    assert raw(m.port, "POST", "/barnraise/control/pause", {}, ctl)[0] == 200
    assert m.agent.cfg["paused"] is True


def test_registration_needs_a_valid_single_use_invite(cluster):
    body = {"name": "x", "url": "http://127.0.0.1:1", "token": "t" * 30}
    assert raw(cluster.port, "POST", "/pool/register", body)[0] == 403
    assert raw(cluster.port, "POST", "/pool/register", {**body, "invite": "bri_forged"})[0] == 403
    inv = cluster.db.create_invite(1, 1, False)
    assert raw(cluster.port, "POST", "/pool/register", {**body, "invite": inv})[0] == 200
    again = {**body, "name": "y"}
    assert raw(cluster.port, "POST", "/pool/register", {**again, "invite": inv})[0] == 403


def test_expired_invite_rejected(cluster):
    inv = cluster.db.create_invite(1, -1, False)
    body = {"name": "x", "url": "http://127.0.0.1:1", "token": "t" * 30, "invite": inv}
    assert raw(cluster.port, "POST", "/pool/register", body)[0] == 403


def test_name_cannot_be_hijacked_without_its_token(cluster):
    cluster.add("a")
    inv = cluster.db.create_invite(1, 1, False)
    body = {"name": "a", "url": "http://127.0.0.1:2", "token": "z" * 30, "invite": inv}
    assert raw(cluster.port, "POST", "/pool/register", body)[0] == 403


def test_leave_needs_the_members_token(cluster):
    m = cluster.add("a")
    assert raw(cluster.port, "POST", "/pool/leave", {"name": "a"})[0] == 401
    bad = {"Authorization": "Bearer wrong"}
    assert raw(cluster.port, "POST", "/pool/leave", {"name": "a"}, bad)[0] == 401
    assert cluster.db.member("a") is not None
    good = {"Authorization": f"Bearer {m.agent.cfg['token']}"}
    assert raw(cluster.port, "POST", "/pool/leave", {"name": "a"}, good)[0] == 200


def test_request_quota_enforced(cluster):
    cluster.add("a")
    cluster.refresh()
    k = cluster.db.create_key("limited", daily_requests=2)
    assert [cluster.request(CHAT, k)[0] for _ in range(3)] == [200, 200, 429]


def test_token_quota_enforced(cluster):
    cluster.add("a")
    cluster.refresh()
    k = cluster.db.create_key("small", daily_tokens=15)  # each request spends 7 + 4 = 11
    assert [cluster.request(CHAT, k)[0] for _ in range(3)] == [200, 200, 429]


def test_revoked_key_stops_working(cluster):
    cluster.add("a")
    cluster.refresh()
    k = cluster.db.create_key("temp")
    assert cluster.request(CHAT, k)[0] == 200
    cluster.db.revoke_key("temp")
    assert cluster.request(CHAT, k)[0] == 401


def test_per_key_concurrency_cap(cluster):
    cluster.add("a", delay=0.6, max_concurrent=4)
    cluster.refresh()
    k = cluster.db.create_key("greedy", max_concurrent=1)
    out = []
    ts = [threading.Thread(target=lambda: out.append(cluster.request(CHAT, k)[0])) for _ in range(2)]
    for t in ts:
        t.start()
    for t in ts:
        t.join()
    assert sorted(out) == [200, 429]


def test_keys_are_stored_hashed(cluster):
    secret = cluster.db.create_key("secretive")
    blob = b"".join(p.read_bytes() for p in cluster.db.path.parent.glob("pool.db*"))
    assert secret.encode() not in blob
    assert oct(cluster.db.path.stat().st_mode)[-3:] == "600"


def test_keep_local_key_routes_only_to_own_machines(cluster):
    cluster.add("friend", loaded=("m1",))  # would win on ranking
    cluster.add("mine", own=True)
    cluster.refresh()
    k = cluster.db.create_key("private", keep_local=True)
    for _ in range(4):
        s, h, _ = cluster.request(CHAT, k)
        assert s == 200 and h["x-barnraise-member"] == "mine"
    assert cluster.members["friend"].backend.requests == 0


def test_keep_local_header_and_no_fallback(cluster):
    cluster.add("friend")
    cluster.refresh()
    s, _, body = cluster.request(CHAT, headers={"X-Barnraise-Keep-Local": "1"})
    assert s == 404 and b"your own machines" in body
    assert cluster.members["friend"].backend.requests == 0
    assert cluster.request(CHAT)[0] == 200  # without the flag the friend serves it


def test_keep_local_hides_other_members_models(cluster):
    cluster.add("friend", has=("fm",))
    cluster.add("mine", own=True, has=("mm",))
    cluster.refresh()
    _, d = cluster.get("/v1/models", headers={"X-Barnraise-Keep-Local": "1"})
    assert [m["id"] for m in d["data"]] == ["mm"]


def test_idle_only_is_respected(cluster):
    idle = {"v": 10.0}
    m = cluster.add("a", idle_only=300, idle_fn=lambda: idle["v"])
    cluster.refresh()
    assert cluster.request(CHAT)[0] == 503  # owner is at the keyboard
    direct = {"Authorization": f"Bearer {m.agent.cfg['token']}"}
    s, data = raw(m.port, "POST", "/v1/chat/completions", CHAT, direct)
    assert s == 503 and b"owner is using" in data  # the agent itself refuses, not just the pool
    assert m.backend.requests == 0
    idle["v"] = 900.0
    cluster.refresh()
    assert cluster.request(CHAT)[0] == 200


def test_idle_only_fails_closed_when_idle_unknown(cluster):
    cluster.add("a", idle_only=300, idle_fn=lambda: None)
    cluster.refresh()
    assert cluster.request(CHAT)[0] == 503


def test_schedule_is_respected(cluster):
    clock = {"t": datetime(2026, 1, 1, 14, 0)}
    cluster.add("a", schedule="22:00-07:00", now_fn=lambda: clock["t"])
    cluster.refresh()
    assert cluster.request(CHAT)[0] == 503
    clock["t"] = datetime(2026, 1, 1, 23, 30)
    cluster.refresh()
    assert cluster.request(CHAT)[0] == 200
    clock["t"] = datetime(2026, 1, 2, 6, 59)
    cluster.refresh()
    assert cluster.request(CHAT)[0] == 200


def test_agent_max_concurrent_enforced(cluster):
    m = cluster.add("a", delay=0.8, max_concurrent=1)
    direct = {"Authorization": f"Bearer {m.agent.cfg['token']}"}
    out = []
    ts = [threading.Thread(target=lambda: out.append(
        raw(m.port, "POST", "/v1/chat/completions", CHAT, direct)[0])) for _ in range(2)]
    for t in ts:
        t.start()
        threading.Event().wait(0.2)
    for t in ts:
        t.join()
    assert sorted(out) == [200, 503]


def test_busy_member_overflows_to_another(cluster):
    cluster.add("a", delay=0.8, max_concurrent=1)
    cluster.add("b", delay=0.8, max_concurrent=1)
    cluster.refresh()
    out = []
    ts = [threading.Thread(target=lambda: out.append(cluster.request(CHAT))) for _ in range(2)]
    for t in ts:
        t.start()
        threading.Event().wait(0.2)
    for t in ts:
        t.join()
    assert [o[0] for o in out] == [200, 200]
    assert {o[1]["x-barnraise-member"] for o in out} == {"a", "b"}


def test_pause_and_resume(cluster):
    m = cluster.add("a")
    cluster.refresh()
    ctl = {"Authorization": f"Bearer {m.agent.cfg['control_token']}"}
    raw(m.port, "POST", "/barnraise/control/pause", {}, ctl)
    cluster.refresh()
    assert cluster.request(CHAT)[0] == 503
    raw(m.port, "POST", "/barnraise/control/resume", {}, ctl)
    cluster.refresh()
    assert cluster.request(CHAT)[0] == 200


def test_leaving_removes_member_at_once(cluster):
    a = cluster.add("a", loaded=("m1",))
    cluster.add("b")
    cluster.refresh()
    assert cluster.request(CHAT)[1]["x-barnraise-member"] == "a"
    a.agent.leave()  # no poll in between: removal must be immediate
    assert cluster.db.member("a") is None
    for _ in range(3):
        assert cluster.request(CHAT)[1]["x-barnraise-member"] == "b"
    # and the agent refuses by itself even when called directly
    direct = {"Authorization": f"Bearer {a.agent.cfg['token']}"}
    s, data = raw(a.port, "POST", "/v1/chat/completions", CHAT, direct)
    assert s == 503 and b"left the pool" in data


def test_leave_works_when_pool_is_unreachable(cluster):
    m = cluster.add("a")
    m.agent.cfg["pool_urls"] = ["http://127.0.0.1:9"]
    m.agent.leave()
    assert m.agent.evaluate() == (False, "left the pool")


def test_pool_side_removal_is_immediate(cluster):
    cluster.add("a")
    cluster.refresh()
    cluster.db.remove_member("a")
    assert cluster.request(CHAT)[0] == 404


def test_oversized_request_rejected(cluster):
    cluster.add("a")
    s, _ = raw(cluster.port, "POST", "/v1/chat/completions", None,
               {"Authorization": f"Bearer {cluster.key}", "Content-Length": str(50 * 1024 * 1024)})
    assert s == 413
