# pod-03 Agent pull endpoint and allow_pull

Size M (2 d) | Depends on: pod-02 | Status: done

## Why
"Load it" must download a **model** onto one **machine**, and only if that **member** allows it (ADR 0001: members share spare capacity, they do not hand over control).

## Scope
- `src/agent.rs`: routes `POST|GET|DELETE /barnraise/pull` in `router()` (line ~682), authenticated like `/barnraise/info` (`authed`); `AgentCfg.allow_pull: bool` (founder Q30: serde default `false` when absent, so configs that predate the change are off; `true` written on new joins); `info()` adds `allow_pull` and `pull` status.
- `src/backend.rs`: `Backend::pull(model, on_progress)` streams Ollama `POST /api/pull` NDJSON, sums `completed/total` per digest; cancel closes the stream; refuses when the kind is not Ollama.
- `src/cli.rs` (join path ~line 727) and `src/app.rs` (~line 939) write `allow_pull: true` for new joins; `src/app.js` My machine: switch "Allow the pool to download models here".
- `tests/common/mod.rs`: fake Ollama `/api/pull` (streamed NDJSON, simulated disk size, controllable speed).

## Out of scope
The pool calling it (pod-05); suggestions; unloading or deleting models.

## Interface
```
POST /barnraise/pull {"model","bytes"} -> 202 | 409 busy | 403 not allowed | 507 disk | 422 bad name or backend
GET  /barnraise/pull -> {"model","state":"pulling|done|failed","completed","total","error"}
DELETE /barnraise/pull -> 204
```
`allow_pull` is not a hardware fact: it has no share switch and is always reported in `info`.

## Acceptance criteria
1. With `allow_pull = false` POST returns 403 and no request reaches the backend.
2. A config file without the field loads with `allow_pull = false`; a fresh join writes `true`.
3. A second POST while one pull runs returns 409; only one pull per machine.
4. Free disk below `1.1 x bytes + 1 GiB` (re-read locally) returns 507 and starts nothing.
5. A model name not matching `[A-Za-z0-9._:/-]{1,128}` returns 422; so does a non-Ollama backend.
6. GET shows `completed/total` rising and ends `done`; a backend error ends `failed` with `error`.
7. DELETE stops the pull and returns 204; partial files are left alone; a new POST then works.
8. Unauthenticated requests get the same refusal as `/barnraise/info`.

## Test plan (write first)
1. `tests/controls.rs` (new tests): refusals 403, 409, 507, 422, 401 against a real agent with fake backend.
2. Same file: happy path polls GET until `done`; DELETE mid-pull; progress monotonic.
3. `src/agent.rs` unit: config defaults (missing field = false), name validator table.
4. `tests/app.rs`: new join writes `allow_pull = true`; My machine switch flips it.

## Dependencies
pod-02 (`backend` kind, disk fact reused for the local check).

## Risks
- Default-off for old configs means existing members must opt in; owner sees "cannot load here" later (pod-06).
- Pulling uses disk and bandwidth: only on an explicit authenticated POST, never on `info` or a poll.
- Fake `/api/pull` must match R§1 behaviour (multiple digests); keep fixtures from real output.
