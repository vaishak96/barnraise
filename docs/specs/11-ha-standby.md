# Warm standby pool

One pool is a single point of failure: if the machine running it stops, nobody can use the
pooled models. A **standby** pool is a second `barnraise serve` that keeps a copy of the
primary's state and takes over when the primary is lost.

## Setting it up

```
standby$ barnraise --home ~/.barnraise-standby init --name team-b
standby$ barnraise --home ~/.barnraise-standby serve --bind lan \
             --standby-of https://primary:8740 --pin <primary fingerprint>
         # prints the standby's own certificate fingerprint
primary$ barnraise standby approve <standby fingerprint> --url https://standby:8740
```

The standby has its own certificate and its own key material. The primary only lets a
standby copy its state if that certificate's fingerprint was approved on the primary, and the
standby only talks to a primary whose fingerprint it was given with `--pin`. Both sides use
the same mutual TLS 1.3 as every other hop.

## What is replicated

Every `--sync-every` seconds (default 5) the standby fetches from the primary:

- members, with their pinned certificate fingerprints and tokens (so members need not
  register again);
- API keys as **hashes** (never the secrets), their quotas, and whether they are revoked
  (revoking a key on the primary revokes it on the standby at the next sync);
- the ledger rows added since the last sync (counts and timings, never prompt text).

Not replicated: invites (create them on the primary), the queue (in memory, per pool) and
shard state. The sync is a full copy of the small tables plus a ledger tail, not a stream.

## What members and clients know

An invite created while a standby is approved carries **both** pools: addresses and
fingerprints. The member pins both certificates. It keeps its tunnel to the primary. It also
probes the primary every few seconds. If the primary has been unreachable for
`failover_after` seconds (15 by default), it opens its tunnel to the standby instead. When
the probe reaches the primary again, it drops the standby tunnel and goes back. Existing
members learn about a standby from a fresh invite (`barnraise rotate-cert --agent --invite
CODE`).

Clients (anything calling the OpenAI-compatible API) should be given both base URLs and try
the second if the first does not answer: `https://primary:8740/v1`, then
`https://standby:8740/v1`. The standby answers `503` with `Retry-After` while the primary is
believed to be up, so a client that tries it too early just retries.

## When the standby serves

A standby is **passive** by default: it syncs and refuses client work. It becomes **active**
only when both of these hold:

1. it has failed to reach the primary for `--takeover-after` seconds (default 15), and
2. a majority (more than half) of the pool's members report that they cannot reach the primary
   either.

Members that are offline do not report, so they count against the majority. The rule is
deliberately conservative. It goes passive again as soon as the standby reaches the primary.

## What this does not protect against

- **A network partition that cuts the standby off from the primary but leaves members able to
  reach it** keeps the standby passive. That is the point: two pools never serve the same
  members.
- **A partition that isolates the primary from everybody** (members and standby) while some
  clients can still reach it: the primary has no members and fails requests, and the standby
  serves. Both pools may then accept requests from different clients for a while.
- **The ledger is not merged back.** Rows the standby writes while active stay on the
  standby (they use a separate id range so they never collide), so per-key daily quotas can be
  spent twice during a failover, once on each pool.
- **Keys and members created on the primary since the last sync are lost** if the primary dies
  within one sync interval.
- This is warm standby with a manual-grade safety rule, not consensus. There is no automatic
  promotion of a standby to a new primary: after a permanent loss, point `--standby-of` of a
  new standby at the survivor, or re-init.
