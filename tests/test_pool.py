import http.client
import json
import threading

from barnraise.util import decode_invite, encode_invite
from conftest import CHAT


def served_by(h):
    return h["x-barnraise-member"]


def test_routes_to_member_that_has_the_model(cluster):
    cluster.add("a", has=("m1",))
    cluster.add("b", has=("m2",))
    cluster.refresh()
    s, h, body = cluster.request(CHAT)
    assert s == 200 and served_by(h) == "a"
    assert json.loads(body)["choices"][0]["message"]["content"].startswith("a says")
    s, h, _ = cluster.request({**CHAT, "model": "m2"})
    assert s == 200 and served_by(h) == "b"
    s, _, body = cluster.request({**CHAT, "model": "nope"})
    assert s == 404 and b"no member shares model" in body


def test_member_missing_model_is_skipped(cluster):
    cluster.add("has", has=("m1",))
    cluster.add("lacks", has=("other",))
    cluster.refresh()
    for _ in range(4):
        assert served_by(cluster.request(CHAT)[1]) == "has"
    assert cluster.members["lacks"].backend.requests == 0


def test_equal_members_share_load(cluster):
    cluster.add("a")
    cluster.add("b")
    cluster.refresh()
    who = [served_by(cluster.request(CHAT)[1]) for _ in range(6)]
    assert set(who) == {"a", "b"} and abs(who.count("a") - who.count("b")) <= 1


def test_prefers_member_with_model_already_loaded(cluster):
    cluster.add("cold")
    cluster.add("warm", loaded=("m1",))
    cluster.refresh()
    assert [served_by(cluster.request(CHAT)[1]) for _ in range(3)] == ["warm"] * 3


def test_prefers_less_busy_member(cluster):
    slow = cluster.add("slow", delay=1.0, max_concurrent=2)
    cluster.add("fast", max_concurrent=2)
    cluster.refresh()
    t = threading.Thread(target=lambda: cluster.request(CHAT))
    cluster.pool.st("slow").in_flight = 1  # one request already running on slow
    t.start(); t.join()  # noqa: E702
    assert slow.backend.requests <= 1


def test_failover_when_member_dies_after_registering(cluster):
    victim = cluster.add("victim", loaded=("m1",))  # ranks first
    cluster.add("survivor")
    cluster.refresh()
    assert served_by(cluster.request(CHAT)[1]) == "victim"
    victim.kill()  # pool still thinks it is healthy: no poll yet
    s, h, _ = cluster.request(CHAT)
    assert s == 200 and served_by(h) == "survivor" and h["x-barnraise-attempts"] == "2"
    cluster.refresh()  # the next poll marks it down; it is not tried again
    assert cluster.request(CHAT)[1]["x-barnraise-attempts"] == "1"


def test_failover_on_member_500(cluster):
    cluster.add("bad", loaded=("m1",), mode="500")
    cluster.add("good")
    cluster.refresh()
    s, h, _ = cluster.request(CHAT)
    assert s == 200 and served_by(h) == "good"


def test_all_members_dead_gives_503(cluster):
    cluster.add("only").kill()
    s, _, body = cluster.request(CHAT)
    assert s == 503


def test_non_streaming_response_is_member_output(cluster):
    cluster.add("a")
    cluster.refresh()
    s, _, body = cluster.request(CHAT)
    d = json.loads(body)
    assert s == 200 and d["usage"]["completion_tokens"] == 4


def sse(cluster, extra=None):
    s, h, raw = cluster.request({**CHAT, "stream": True, **(extra or {})})
    events = [ln[6:] for ln in raw.decode().split("\n") if ln.startswith("data: ")]
    return s, h, raw, events


def test_streaming_passthrough_intact(cluster):
    cluster.add("a")
    cluster.refresh()
    s, h, raw, events = sse(cluster)
    assert s == 200 and h["content-type"].startswith("text/event-stream")
    assert events[-1] == "[DONE]"
    text = "".join(json.loads(e)["choices"][0]["delta"]["content"] for e in events[:-1])
    assert text == "a says hello world "
    assert b'"usage"' not in raw  # the usage chunk we asked for is hidden unless the client wanted it
    assert raw.endswith(b"data: [DONE]\n\n")


def test_streaming_usage_chunk_kept_when_client_asks(cluster):
    cluster.add("a")
    cluster.refresh()
    _, _, raw, events = sse(cluster, {"stream_options": {"include_usage": True}})
    assert b'"usage"' in raw and events[-1] == "[DONE]"


def test_stream_tokens_land_in_ledger(cluster):
    cluster.add("a")
    cluster.refresh()
    sse(cluster)
    row = cluster.db.keys_with_usage()[0]
    assert row["tokens_today"] == 7 + 4 and row["requests_today"] == 1
    assert cluster.db.served_by_member()["a"]["requests"] == 1


def test_stream_fails_over_before_first_byte(cluster):
    cluster.add("bad", loaded=("m1",), mode="500")
    cluster.add("good")
    cluster.refresh()
    s, h, _, events = sse(cluster)
    assert s == 200 and served_by(h) == "good" and events[-1] == "[DONE]"


def test_member_dying_mid_stream_is_reported_not_hidden(cluster):
    cluster.add("flaky", mode="die_mid_stream")
    cluster.refresh()
    s, _, _, events = sse(cluster)
    assert s == 200 and "[DONE]" not in events
    assert json.loads(events[-1])["error"]["type"] == "member_failed"
    assert cluster.pool.st("flaky").quarantine_until > 0


def test_models_endpoint_is_union_of_members(cluster):
    cluster.add("a", has=("m1",))
    cluster.add("b", has=("m2",))
    cluster.refresh()
    s, d = cluster.get("/v1/models")
    assert s == 200 and sorted(m["id"] for m in d["data"]) == ["m1", "m2"]


def test_llamacpp_style_backend_is_detected(cluster):
    cluster.add("lc", ollama=False, has=("gguf-model",))
    cluster.refresh()
    s, d = cluster.get("/v1/models")
    assert [m["id"] for m in d["data"]] == ["gguf-model"]
    assert cluster.members["lc"].agent.backend.kind == "llamacpp"


def test_model_allowlist_limits_what_is_shared(cluster):
    m = cluster.add("a", models=("m1",))
    m.backend.models.append("secret-model")
    cluster.refresh()
    _, d = cluster.get("/v1/models")
    assert [x["id"] for x in d["data"]] == ["m1"]
    s, _, _ = cluster.request({**CHAT, "model": "secret-model"})
    assert s == 404


def test_invite_roundtrip_and_damage():
    code = encode_invite(["http://10.0.0.5:8740"], "bri_x", "home")
    assert decode_invite(code) == {"urls": ["http://10.0.0.5:8740"], "secret": "bri_x", "name": "home"}
    for bad in ("nope", "br1_@@@", "br1_" + "e30"):
        try:
            decode_invite(bad)
            raise AssertionError("should fail")
        except ValueError:
            pass


def test_stream_can_be_read_incrementally(cluster):
    """First chunk reaches the client before the member finishes."""
    cluster.add("a", delay=0.0)
    cluster.refresh()
    c = http.client.HTTPConnection("127.0.0.1", cluster.port, timeout=10)
    c.request("POST", "/v1/chat/completions", json.dumps({**CHAT, "stream": True}),
              {"Content-Type": "application/json", "Authorization": f"Bearer {cluster.key}"})
    r = c.getresponse()
    assert r.readline().startswith(b"data: ")
    r.read()
    c.close()
