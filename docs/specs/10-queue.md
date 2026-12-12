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
- **Fair share.** Keys take turns, one job per key per turn, starting after the key served
  last. A key with 100 waiting jobs cannot starve a key with 1. Within a key, the oldest job
  that can be placed goes first (a job for a model nobody can serve right now does not block
  the jobs behind it). With unit job cost this is round-robin, which is deficit round-robin
  with equal weights.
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
connection). Weights per key (a paying key getting two turns) are an obvious extension.
