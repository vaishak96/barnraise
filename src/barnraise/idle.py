"""Owner-availability sources: user idle time (macOS HIDIdleTime) and a time-of-day schedule."""

from __future__ import annotations

import re
import subprocess
import sys
import time
from datetime import datetime
from datetime import time as dtime

_cache: tuple[float, float | None] = (0.0, None)


def idle_seconds() -> float | None:
    """Seconds since last keyboard/mouse input; None when unknown (non-macOS or ioreg fails)."""
    global _cache
    if sys.platform != "darwin":
        return None
    if time.monotonic() - _cache[0] < 2.0:
        return _cache[1]
    val: float | None = None
    try:
        out = subprocess.run(["ioreg", "-c", "IOHIDSystem"], capture_output=True, text=True,
                             timeout=3).stdout
        m = re.search(r'"HIDIdleTime"\s*=\s*(\d+)', out)
        if m:
            val = int(m.group(1)) / 1e9
    except (OSError, subprocess.SubprocessError):
        pass
    _cache = (time.monotonic(), val)
    return val


def parse_schedule(spec: str) -> tuple[dtime, dtime]:
    m = re.fullmatch(r"\s*(\d{1,2}):(\d{2})\s*-\s*(\d{1,2}):(\d{2})\s*", spec)
    if not m:
        raise ValueError("schedule must look like 22:00-07:00")
    a, b, c, d = (int(x) for x in m.groups())
    if not (a < 24 and c < 24 and b < 60 and d < 60):
        raise ValueError("schedule time out of range")
    return dtime(a, b), dtime(c, d)


def in_schedule(spec: str, now: datetime) -> bool:
    start, end = parse_schedule(spec)
    t = now.time()
    return start <= t < end if start <= end else (t >= start or t < end)
