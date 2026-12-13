# pod-06 Pod card and suggestion card in the app

Size M (2 d) | Depends on: pod-05 | Status: todo

## Why
The **owner** sees the **virtual pod** as one computer in the **Pod card** and answers each **placement suggestion** with "Load it" or "Not now".

## Scope
- `src/app.rs`: `GET /api/state` gains `pod` (address, machines, memory totals and "N machines hide memory", models, queue depth, suggestions, loading) built from `Pool::pod().view()`; actions `pod-load {id}`, `pod-hide {id}` and `pod-stop {machine}` in `dispatch` (~line 640) with the existing CSRF, Origin and JSON rules.
- `src/pool.rs` `overview_for` (~line 900): Pod card without suggestions for members.
- `src/app.js`: Pod card as first block of the Pool tab; suggestion card with `Load it`, `Not now`, progress and Stop; text "Load X on Y? Requests for it waited N s in the last 10 minutes. Download S GB. Needs about G GB free." Stop calls the agent DELETE through `pod-stop`.
- `src/app.css`: styles only. `src/metrics.rs`: `barnraise_pod_suggestions_total{outcome="shown|loaded|hidden"}`.

## Out of scope
Suggestions on member screens; automatic loading; any change to suggestion rules.

## Interface
```
POST /api/do/pod-load {id} -> {"ok":true} | error text from LoadError
POST /api/do/pod-hide {id} -> {"ok":true}
POST /api/do/pod-stop {machine} -> {"ok":true}
GET  /api/state -> pool.pod = {address, machines, total_mem_gb, free_mem_gb, models:[{name,machines,loaded}], queue_depth, suggestions:[..], loading:[{machine,model,pct}]}
```

## Acceptance criteria
1. A pool with no waits shows the Pod card and no suggestion; nothing else on the Pool tab moves.
2. `pod-load` on an unknown id returns the "stale card" message, not a 500.
3. `pod-load`, `pod-hide` and `pod-stop` reject a missing CSRF token or foreign Origin like other actions.
4. A machine with `allow_pull` off appears in the card but never in a suggestion; the card says which machines cannot load here.
5. Hidden memory or disk shows "needs about X GB" text; memory totals add only machines that share them.
6. While pulling, the card shows percent and a Stop button; Stop ends the pull.
7. Member `/pool/overview` contains the card and no suggestions.
8. Metrics counters increase once per shown, loaded, hidden event.

## Test plan (write first)
1. `tests/app.rs`: owner `/api/state` has `pod` with machines and totals (2 fake machines); no suggestion at rest.
2. `tests/app.rs`: CSRF/Origin refusals for the three new actions (copy the pattern of existing action tests).
3. `tests/app.rs`: `pod-load` with a stale id returns the stale message.
4. `tests/metrics.rs`: counter names and labels present.
5. `src/app.rs` unit: `pod` JSON builder, memory totals with one machine hiding memory.
6. Text is asserted on the JSON `text` field the builder returns, not by scraping JS.

## Dependencies
pod-05.

## Risks
- Existing app tests assert the `/api/state` shape in places; adding a key must not break them.
- `app.js` is one file with hand-built DOM: keep the new block in one function.
- Copy must use glossary terms ("pool", "machine", "member"); "pod" appears only as "Pod card".
