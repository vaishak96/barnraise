"""LAN discovery over mDNS (optional `zeroconf`). Announcements carry no secrets."""

from __future__ import annotations

import socket
import time

AGENT_TYPE = "_barnraise._tcp.local."
POOL_TYPE = "_barnraise-pool._tcp.local."


def available() -> bool:
    try:
        import zeroconf  # noqa: F401
    except ImportError:
        return False
    return True


class Announcement:
    def __init__(self, zc, info):
        self.zc, self.info = zc, info

    def close(self) -> None:
        try:
            self.zc.unregister_service(self.info)
        finally:
            self.zc.close()


def announce(kind: str, name: str, host: str, port: int, props: dict | None = None):
    """Announce a service on the LAN. Returns a handle or None (no zeroconf, or loopback host)."""
    if not available() or host.startswith("127."):
        return None
    from zeroconf import ServiceInfo, Zeroconf

    stype = AGENT_TYPE if kind == "agent" else POOL_TYPE
    info = ServiceInfo(stype, f"{name}.{stype}", addresses=[socket.inet_aton(host)], port=port,
                       properties={k: str(v) for k, v in (props or {}).items()})
    zc = Zeroconf()
    zc.register_service(info)
    return Announcement(zc, info)


def browse(kind: str, seconds: float = 3.0) -> list[dict]:
    """List services of this kind visible on the LAN right now."""
    if not available():
        return []
    from zeroconf import ServiceBrowser, Zeroconf

    stype = AGENT_TYPE if kind == "agent" else POOL_TYPE
    found: dict[str, dict] = {}
    zc = Zeroconf()

    class L:
        def add_service(self, z, t, n):
            i = z.get_service_info(t, n, timeout=1500)
            if i and i.parsed_addresses():
                props = {k.decode(): (v or b"").decode() for k, v in i.properties.items()}
                found[n] = {"name": n.split(".")[0], "host": i.parsed_addresses()[0],
                            "port": i.port, "props": props}

        def update_service(self, *a):
            pass

        def remove_service(self, z, t, n):
            found.pop(n, None)

    try:
        ServiceBrowser(zc, stype, L())
        time.sleep(seconds)
    finally:
        zc.close()
    return list(found.values())
