# Job queue

Every request the pool accepts becomes a *job*. When no member can take a job right now, it
waits in an in-memory queue instead of failing with a 503.

## Jobs

`queue::Job` is an enum. Today it has one variant, `Chat { model, keep_local }`. A new kind of
work (embeddings, batch, evaluation, or later jobs that need a rented machine) is a new
variant plus an arm in `Job::model` and `Job::kind`. The queue, the fairness rule and the
expiry rule do not change.

## When a job waits

A job waits only if at least one healthy member lists the model but none can take it now
(all at their concurrency limit, quarantined, paused, busy with their owner, or outside their
schedule). A model nobody lists is still an immediate 404. A job that already failed over
once and has run out of members is an immediate 503: waiting would not help it.

## Rules

- **Per-key cap.** At most `--queue-cap` (default 64) jobs wait per API key. The next one gets
  429 with `Retry-After`.
- **Maximum wait.** `--queue-wait` seconds (default 60). After that the job gets 503 with
  `Retry-After: 5`. `--queue-wait 0` turns queueing off (the old immediate 503).
- **Fair share.** Weighted fair queuing with finish tags. Each waiting job carries a tag,
  `tag = max(v, end of the key's previous job) + 12 / weight`, where `v` is the start of the job
  served last and `weight` is the key's weight, 1 to 4 (a key has weight 1, or 4 when it spent
  points on priority or is the owner's key, see [15](15-points.md)). The job with the smallest
  tag that can be placed goes first, ties by arrival, so a priority job goes earlier even when
  every key has one waiting job. With equal weights this is round-robin by key: a key with 100
  waiting jobs cannot starve a key with 1, and a key arriving into a backlog is next in line.
  A key of weight 4 gets four turns for each turn of a key of weight 1, and a weight-1 key still
  gets 1 / (sum of weights) of the turns. Within a key, jobs go in arrival order, and a job that
  cannot be placed right now (a model nobody can serve) is skipped and loses nothing. A key that
  was idle comes back at the current `v`, so it gets no burst; when nobody waits, `v` and every
  key's history start again from zero. The weight arrives with the job; the queue never looks
  anything up. `--queue-wait` still bounds every wait.
- **Atomic placement.** When a place frees up, the dispatcher picks the job, picks the member
  with the normal routing rules, and reserves the place in one step, so two jobs never get the
  same place.
- **Cancel.** If the client disconnects while its job waits, the job leaves the queue at
  once. If a place had just been handed over, it is given back.
- **Streaming and failover** work as before: once placed, the job reads the first line from the
  member before committing, and fails over to the next member if that fails.
- **A key's `max_concurrent`** counts its waiting jobs as well as its running ones. So with
  the default of 4, at most 4 of a key's requests are outstanding. Raise it with
  `keys create --max-concurrent` for keys that should queue deeply.

## Where it is recorded

The ledger (`queue_log` table) gets one row per finished wait: key, kind, outcome (`served`,
`expired`, `cancelled`) and wait in milliseconds. No prompt text. The dashboard shows each
key's queue depth and the age of its oldest waiting job; `/api/state` has the counts for the
day.

## Not in v1

The queue is not persisted: a pool restart drops waiting jobs (their clients see a closed
connection). Weights are 1 or 4 only; the maximum wait (`--queue-wait`, 60 s by default) is the same for every key, so priority
changes who goes first, never how long anyone may wait.
