# 03 Routing

Input: an OpenAI chat request with `model`. Output: the stream/body of one member, byte-for-byte.

## Candidate set
Members that are (a) registered, (b) healthy (last poll OK and not quarantined), (c) `accepting` per their own rules,
(d) listing the model (the agent reports only allowlisted installed models) and (e) below their `max_concurrent`
(pool counts its own in-flight and uses the agent-reported number, whichever is larger). Keep-local keys/requests restrict to
members flagged `own`.

## Ranking (lower is better)
`score = load_ratio * 10 + (0 if model loaded else 3) + speed_penalty`; ties broken by least recently used, so similar
members share work evenly. Order of importance: load, then a warm model, then speed.
- `load_ratio = in_flight / max_concurrent`.
- Loaded = model appears in `/api/ps` (Ollama). llama.cpp always counts as loaded.
- **Speed.** For each member the pool keeps two smoothed measurements (EWMA, weight 0.3 for the newest): time to first
  byte (streamed requests) and generation speed in tokens per second (answers of at least 8 tokens). From these it
  estimates the time for a reference 100-token answer: `ttfb + 100 / tps`. A member whose estimate is more than 50 ms
  above the best eligible member's gets `speed_penalty = min(est / best - 1, 1) * 2.5`; a member nobody has measured yet
  gets none, so new members are tried. Speed therefore only separates members whose loads are close: a busy fast member
  still loses to an idle slow one (10 points per full load against at most 2.5 for speed).

## Conversation-aware (sticky) routing
Local models keep the prompt of a conversation in a cache, so the next turn is much faster on the machine that served the
last one. The pool derives an **affinity key** per request: a hash of the model, the system prompt and the first user
message (what every later turn repeats). A client can set `X-Barnraise-Session: <id>` to choose its own key instead.
- The pool remembers key -> member after every successful answer: an LRU of 4096 keys with a 10 minute TTL.
- If the remembered member is eligible and below 50 % of its capacity (`STICKY_MAX_LOAD`), it goes first. Otherwise
  routing is normal and the mapping moves to whoever served it.
- Stickiness never overrides eligibility: a paused, busy, down, keep-local-excluded or quarantined member is skipped, and
  the failover order is unchanged.
- Only a hash is kept in memory, never prompt text.

## Failover
Try candidates in rank order. A connect error, timeout, or 5xx before any byte has been sent to the client quarantines
that member (5 s, cleared by a successful poll) and tries the next. A 4xx from a member is returned as is. If no
candidate remains: `503 {"error":"no member available for model X"}`; if no member lists the model at all: 404, except in the first 30 s after the pool starts while a machine it knows has not reconnected yet: then `503` with `Retry-After: 5` ("machines are reconnecting"), and no Pod suggestion is made from it.
**Mid-stream death** cannot be repaired invisibly: the client has partial output. The pool emits an SSE error event and
closes the stream; the member is quarantined. (v0.2 idea: replay on another member for non-stream and idempotent cases.)

## Streaming passthrough
The pool relays upstream bytes as they arrive (line by line), with no buffering beyond one line. It asks the member for
`stream_options.include_usage` so the ledger has real token counts, and removes that extra chunk if the client did not ask.
`GET /v1/models` returns the union of models of eligible members.

> Superseded for placement by [13 scheduler v2](13-scheduler-v2.md): machines are now ranked by expected time to finish rather than the score above.
