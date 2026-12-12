"""barnraise command line."""

from __future__ import annotations

import argparse
import http.client
import json
import os
import socket
import sys
import time

from . import __version__, discover
from .agent import agent_file, notify_pool_leave, run_agent
from .dashboard import make_dashboard
from .db import DB
from .pool import Pool, announce_pool, make_server
from .util import (
    NAME_RE,
    decode_invite,
    encode_invite,
    home,
    lan_ip,
    new_secret,
    read_json_file,
    resolve_bind,
    split_url,
    write_json_file,
)

PRIVACY = ("Members can read every prompt they serve and every answer they give. "
           "Only pool with people you trust.")
DEFAULT_PORT, DEFAULT_DASH, DEFAULT_AGENT = 8740, 8741, 8742


def pool_db() -> DB:
    return DB(home() / "pool.db")


def pool_cfg() -> dict:
    cfg = read_json_file(home() / "pool.json")
    if not cfg:
        raise SystemExit("no pool here: run `barnraise init` first")
    return cfg


def control(path: str, method: str = "POST") -> dict:
    cfg = read_json_file(agent_file())
    if not cfg:
        raise SystemExit("no agent config here (run `barnraise join`)")
    host, port = split_url(cfg["advertise"])
    host = "127.0.0.1"
    c = http.client.HTTPConnection(host, port, timeout=5)
    try:
        c.request(method, path, "{}" if method == "POST" else None,
                  {"Authorization": f"Bearer {cfg['control_token']}", "Content-Type": "application/json"})
        r = c.getresponse()
        return json.loads(r.read())
    finally:
        c.close()


def pool_state() -> dict | None:
    """Live view from a running pool's dashboard API, or None when it is not running."""
    cfg = read_json_file(home() / "pool.json")
    if not cfg:
        return None
    port = cfg.get("dashboard_port", DEFAULT_DASH)
    try:
        c = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
        c.request("GET", "/api/state", headers={"Host": f"127.0.0.1:{port}"})
        return json.loads(c.getresponse().read())
    except (OSError, ValueError, http.client.HTTPException):
        return None


# ---- commands ------------------------------------------------------------
def cmd_init(a):
    p = home() / "pool.json"
    if p.exists() and not a.force:
        raise SystemExit(f"pool already initialised in {home()} (use --force to overwrite config)")
    name = a.name or socket.gethostname().split(".")[0]
    if not NAME_RE.match(name):
        raise SystemExit("name: letters, digits, . _ - (max 40)")
    write_json_file(p, {"name": name, "port": DEFAULT_PORT, "dashboard_port": DEFAULT_DASH,
                        "bind": "loopback"})
    pool_db().set_meta("name", name)
    print(f"pool {name!r} created in {home()}\n")
    print("Trust and privacy: " + PRIVACY + "\n")
    print("next:\n  barnraise keys create me          # an API key for yourself\n"
          "  barnraise serve                    # start the pool (loopback by default)\n"
          "  barnraise invite --own --url ...   # invite your other machines")


def cmd_invite(a):
    cfg, db = pool_cfg(), pool_db()
    urls = list(a.url or [])
    if not urls and not a.discover:
        host = resolve_bind(cfg.get("bind", "loopback"))
        urls = [f"http://{host}:{cfg['port']}"]
        if host.startswith("127."):
            print("note: pool is bound to loopback, so only this machine can use this invite. "
                  "Use --url http://<lan-or-tailscale-ip>:8740 (and serve --bind ...).",
                  file=sys.stderr)
    secret = db.create_invite(a.uses, a.hours, a.own)
    print(encode_invite(urls, secret, cfg["name"]))


def cmd_serve(a):
    cfg, db = pool_cfg(), pool_db()
    spec = a.bind or cfg.get("bind", "loopback")
    host, port = resolve_bind(spec), a.port or cfg["port"]
    dash = a.dashboard_port or cfg["dashboard_port"]
    if host == "0.0.0.0":
        print("WARNING: binding 0.0.0.0 exposes the endpoint on every interface. "
              "Prefer --bind lan or a Tailscale address.", file=sys.stderr)
    cfg.update(bind=spec, port=port, dashboard_port=dash)
    write_json_file(home() / "pool.json", cfg)
    pool = Pool(db, read_timeout=a.timeout)
    srv, dsrv = make_server(pool, host, port), make_dashboard(pool, dash)
    pool.start()
    if not a.no_mdns:
        announce_pool(pool, host, port)
    import threading
    threading.Thread(target=dsrv.serve_forever, daemon=True).start()
    print(f"pool {cfg['name']!r}: http://{host}:{port}/v1  dashboard: http://127.0.0.1:{dash}/")
    print(PRIVACY)
    if not db.keys_with_usage():
        print("no API keys yet: `barnraise keys create NAME`")
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        pool.stop()


def cmd_join(a):
    inv = decode_invite(a.code)
    if not (a.models or a.all_models):
        raise SystemExit("choose what to share: --models a,b  or  --all-models")
    name = a.name or socket.gethostname().split(".")[0]
    if not NAME_RE.match(name):
        raise SystemExit("name: letters, digits, . _ - (max 40)")
    host = resolve_bind(a.host, "127.0.0.1")
    port = a.port
    path = agent_file()
    if path.exists() and not a.force:
        raise SystemExit(f"{path} exists (this machine already joined); `barnraise leave` first or --force")
    cfg = {"name": name, "backend_url": a.backend, "backend_kind": a.kind,
           "models": ["*"] if a.all_models else [m.strip() for m in a.models.split(",") if m.strip()],
           "max_concurrent": a.max_concurrent, "idle_only": a.idle_only or 0,
           "schedule": a.schedule, "token": new_secret("bra_"), "control_token": new_secret("brc_"),
           "advertise": a.advertise or f"http://{host}:{port}", "pool_urls": inv["urls"],
           "pool_name": inv["name"], "invite_secret": inv["secret"], "host": host, "port": port}
    if a.schedule:
        from .idle import parse_schedule
        try:
            parse_schedule(a.schedule)
        except ValueError as e:
            raise SystemExit(str(e)) from e
    write_json_file(path, cfg)
    print(f"joined config written for {name!r} (pool {inv['name'] or '?'}).")
    print(f"start sharing with: barnraise agent   (binds {host}:{port})")
    print("Reminder: the pool can read every prompt this machine serves.")


def cmd_agent(a):
    cfg = read_json_file(agent_file()) or {}
    host = resolve_bind(a.host, cfg.get("host", "127.0.0.1")) if a.host else cfg.get("host", "127.0.0.1")
    run_agent(host, a.port or cfg.get("port", DEFAULT_AGENT), mdns=not a.no_mdns)


def fmt_member(m: dict) -> str:
    state = "accepting" if m["accepting"] else ("refusing: " if m["healthy"] else "DOWN: ") + str(m["reason"])
    return (f"  {m['name']:<16} {state:<34} load {m['in_flight']}/{m['max_concurrent']}  "
            f"{'own ' if m['own'] else '    '}{', '.join(m['models'][:4])}")


def cmd_status(a):
    shown = False
    cfg = read_json_file(home() / "pool.json")
    if cfg:
        st = pool_state()
        print(f"pool {cfg['name']!r}: " + ("running" if st else "not running"))
        members = st["members"] if st else [
            {"name": m["name"], "own": m["own"], "healthy": False, "accepting": False,
             "reason": "pool not running", "in_flight": 0, "max_concurrent": 0, "models": []}
            for m in pool_db().members()]
        for m in members:
            print(fmt_member(m))
        shown = True
    ac = read_json_file(agent_file())
    if ac:
        try:
            s = control("/barnraise/control/status", "GET")
            print(f"agent {ac['name']!r}: running, accepting={s['accepting']} ({s['reason']}), "
                  f"in flight {s['in_flight']}/{s['max_concurrent']}, registered={s['registered']}")
        except (OSError, ValueError, http.client.HTTPException):
            print(f"agent {ac['name']!r}: not running" + ("  (LEFT)" if ac.get("left") else ""))
        shown = True
    if not shown:
        print("nothing here yet. `barnraise init` (pool) or `barnraise join CODE` (member)")


def cmd_members(a):
    db = pool_db()
    if a.action == "remove":
        print("removed" if db.remove_member(a.name) else "no such member")
        return
    st = pool_state()
    if st:
        for m in st["members"]:
            print(fmt_member(m))
    else:
        for m in db.members():
            print(f"  {m['name']:<16} {m['url']}  {'own' if m['own'] else ''}  (pool not running)")


def cmd_leave(a):
    cfg = read_json_file(agent_file())
    if not cfg:
        raise SystemExit("this machine has not joined a pool")
    cfg["left"] = True
    write_json_file(agent_file(), cfg)
    try:
        control("/barnraise/control/leave")
    except (OSError, ValueError, http.client.HTTPException):
        notify_pool_leave(cfg)  # agent not running: tell the pool ourselves
    print("left the pool: this machine no longer serves any request.")


def cmd_pause(a):
    s = control(f"/barnraise/control/{a.cmd}")
    print(f"{a.cmd}d" if a.cmd == "pause" else "resumed", "-", s.get("reason"))


def cmd_keys(a):
    db = pool_db()
    if a.action == "create":
        if not a.name or not NAME_RE.match(a.name):
            raise SystemExit("give a key name: keys create NAME")
        secret = db.create_key(a.name, a.daily_tokens, a.daily_requests, a.max_concurrent, a.keep_local)
        print(secret)
        print("shown once; only its hash is stored.", file=sys.stderr)
    elif a.action == "revoke":
        print("revoked" if db.revoke_key(a.name or "") else "no such active key")
    else:
        print(f"{'id':<4}{'name':<16}{'tokens today':>13}{'req today':>10}  quota (tok/req)  flags")
        for k in db.keys_with_usage():
            flags = ("revoked " if k["revoked"] else "") + ("keep-local" if k["keep_local"] else "")
            print(f"{k['id']:<4}{k['name']:<16}{k['tokens_today']:>13}{k['requests_today']:>10}  "
                  f"{k['daily_tokens'] or '-'}/{k['daily_requests'] or '-'}  {flags}")


def cmd_discover(a):
    if not discover.available():
        raise SystemExit("mDNS needs zeroconf: pip install 'barnraise[mdns]'")
    for kind in ("pool", "agent"):
        for s in discover.browse(kind, a.seconds):
            print(f"{kind:<6} {s['name']:<16} {s['host']}:{s['port']}")
    print(f"(this machine's LAN address: {lan_ip() or 'none'})")


def build() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(prog="barnraise", description=__doc__)
    p.add_argument("--version", action="version", version=__version__)
    p.add_argument("--home", help="state directory (default ~/.barnraise or $BARNRAISE_HOME)")
    sub = p.add_subparsers(dest="cmd", required=True)

    s = sub.add_parser("init", help="create a pool on this machine")
    s.add_argument("--name"); s.add_argument("--force", action="store_true"); s.set_defaults(fn=cmd_init)

    s = sub.add_parser("invite", help="print an invite code for a member")
    s.add_argument("--own", action="store_true", help="the joiner is one of your own machines (keep-local target)")
    s.add_argument("--uses", type=int, default=1); s.add_argument("--hours", type=float, default=24)
    s.add_argument("--url", action="append", help="pool URL the member should use (repeatable)")
    s.add_argument("--discover", action="store_true", help="no URL in the code; find the pool by mDNS")
    s.set_defaults(fn=cmd_invite)

    s = sub.add_parser("serve", help="run the pool endpoint + dashboard")
    s.add_argument("--bind", help="loopback (default), lan, or an address such as a Tailscale IP")
    s.add_argument("--port", type=int); s.add_argument("--dashboard-port", type=int)
    s.add_argument("--timeout", type=float, default=600, help="seconds a member may stay silent")
    s.add_argument("--no-mdns", action="store_true"); s.set_defaults(fn=cmd_serve)

    s = sub.add_parser("join", help="join a pool with an invite code (then run `agent`)")
    s.add_argument("code"); s.add_argument("--name")
    s.add_argument("--models", help="comma list of models to share")
    s.add_argument("--all-models", action="store_true")
    s.add_argument("--backend", default="http://127.0.0.1:11434")
    s.add_argument("--kind", default="auto", choices=["auto", "ollama", "llamacpp"])
    s.add_argument("--max-concurrent", type=int, default=1)
    s.add_argument("--idle-only", nargs="?", type=int, const=300, help="only share after N idle seconds (default 300)")
    s.add_argument("--schedule", help="share only in this local window, e.g. 22:00-07:00")
    s.add_argument("--host", default="lan", help="agent bind: lan (default), loopback, or an address")
    s.add_argument("--port", type=int, default=DEFAULT_AGENT)
    s.add_argument("--advertise", help="URL the pool should use to reach this agent")
    s.add_argument("--force", action="store_true"); s.set_defaults(fn=cmd_join)

    s = sub.add_parser("agent", help="run the member agent")
    s.add_argument("--host"); s.add_argument("--port", type=int); s.add_argument("--no-mdns", action="store_true")
    s.set_defaults(fn=cmd_agent)

    sub.add_parser("status", help="pool and agent state").set_defaults(fn=cmd_status)
    s = sub.add_parser("members", help="list members, or `members remove NAME`")
    s.add_argument("action", nargs="?", choices=["list", "remove"], default="list"); s.add_argument("name", nargs="?")
    s.set_defaults(fn=cmd_members)
    sub.add_parser("leave", help="stop serving at once and leave the pool").set_defaults(fn=cmd_leave)
    for c, h in (("pause", "stop accepting requests until resumed"), ("resume", "accept requests again")):
        sub.add_parser(c, help=h).set_defaults(fn=cmd_pause)

    s = sub.add_parser("keys", help="API keys: list | create NAME | revoke NAME")
    s.add_argument("action", nargs="?", choices=["list", "create", "revoke"], default="list")
    s.add_argument("name", nargs="?")
    s.add_argument("--daily-tokens", type=int, default=0); s.add_argument("--daily-requests", type=int, default=0)
    s.add_argument("--max-concurrent", type=int, default=4); s.add_argument("--keep-local", action="store_true")
    s.set_defaults(fn=cmd_keys)

    s = sub.add_parser("discover", help="list barnraise pools/agents visible on the LAN (mDNS)")
    s.add_argument("--seconds", type=float, default=3); s.set_defaults(fn=cmd_discover)
    return p


def main(argv: list[str] | None = None) -> None:
    args = build().parse_args(argv)
    if args.home:
        os.environ["BARNRAISE_HOME"] = args.home
    try:
        args.fn(args)
    except (ValueError, BrokenPipeError) as e:
        raise SystemExit(f"error: {e}") from e
    except KeyboardInterrupt:
        time.sleep(0)


if __name__ == "__main__":
    main()
