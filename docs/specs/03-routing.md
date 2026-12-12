# 03 Routing

Input: an OpenAI chat request with `model`. Output: the stream/body of one member, byte-for-byte.

## Candidate set
Members that are (a) registered, (b) healthy (last poll OK and not quarantined), (c) `accepting` per their own rules,
(d) listing the model (the agent reports only allowlisted installed models) and (e) below their `max_concurrent`
(pool counts its own in-flight and uses the agent-reported number, whichever is larger). Keep-local keys/requests restrict to
members flagged `own`.

## Ranking (lower is better)
`score = load_ratio * 10 + (0 if model loaded else 3) + (2 if clearly slow else 0)`; ties broken by least recently used,
so similar members share work evenly. "Clearly slow" = smoothed latency above 2x the best eligible member's plus 50 ms,
so timing noise never pins all traffic on one machine.
- `load_ratio = in_flight / max_concurrent`.
- Loaded = model appears in `/api/ps` (Ollama). llama.cpp always counts as loaded.
- Latency is an exponentially smoothed time to first byte (streaming) or total time (non-streaming).

## Failover
Try candidates in rank order. A connect error, timeout, or 5xx before any byte has been sent to the client quarantines
that member (5 s, cleared by a successful poll) and tries the next. A 4xx from a member is returned as is. If no
candidate remains: `503 {"error":"no member available for model X"}`; if no member lists the model at all: 404.
**Mid-stream death** cannot be repaired invisibly: the client has partial output. The pool emits an SSE error event and
closes the stream; the member is quarantined. (v0.2 idea: replay on another member for non-stream and idempotent cases.)

## Streaming passthrough
The pool relays upstream bytes as they arrive (line by line), with no buffering beyond one line. It asks the member for
`stream_options.include_usage` so the ledger has real token counts, and removes that extra chunk if the client did not ask.
`GET /v1/models` returns the union of models of eligible members.
