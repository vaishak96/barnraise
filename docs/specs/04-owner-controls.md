# 04 Owner controls (all enforced by the agent, not the pool)

An agent refuses (503 with a reason) any request that breaks its owner's rules, even if the pool misbehaves.

| Control | Behaviour |
|---|---|
| Idle-only | `--idle-only [SECONDS]` (default 300). macOS: `ioreg -c IOHIDSystem` field `HIDIdleTime` (nanoseconds). Other OSes: unknown idle is treated as **busy** (fail closed). In-flight requests finish; new ones are refused. |
| Schedule | `--schedule 22:00-07:00` (local time, wraps midnight). With idle-only, both must allow. |
| Max concurrent | `--max-concurrent N` (default 1). Excess gets 503 `busy`; the pool tries another member. |
| Model allowlist | `--models a,b` or `--all-models` is required at `join`. Only allowlisted, installed models are advertised or served. |
| Pause / resume | `barnraise pause`, `barnraise resume` |
| Leave instantly | `barnraise leave`: agent marks itself left (persisted), refuses everything, and tells the pool to delete the member. Works even if the pool is unreachable, because the agent itself refuses. |

Control endpoints (`/barnraise/control/*`) accept only loopback clients with a separate local control token, so neither the
pool nor a LAN peer can change the owner's rules.
