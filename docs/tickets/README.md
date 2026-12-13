# Implementation tickets

Sources: [spec 14 virtual pod](../specs/14-virtual-pod.md) (pod-*), [spec 15 points](../specs/15-points.md) (points-*), [spec 13](../specs/13-scheduler-v2.md). Terms follow [GLOSSARY.md](../../GLOSSARY.md). Points are built after the pod (founder), so every points ticket comes after pod-09 in the order below.

Sizes: S up to 1 d, M 1.5 to 2 d, L more than 2 d (none). Every ticket ships alone with `cargo test` green and no change for existing users unless it says so. Integration tests use ports 8740-8749.

| id | title | depends on | size | status |
|---|---|---|---|---|
| [pod-01](pod-01-fit-module.md) | One fit function, used by the scheduler | none | S | done |
| [pod-02](pod-02-agent-facts.md) | Agent facts and per-fact share switches | pod-01 | M | todo |
| [pod-03](pod-03-agent-pull.md) | Agent pull endpoint and allow_pull | pod-02 | M | todo |
| [pod-04](pod-04-pod-advise.md) | Pure pod module: advise, shown, dismissed, card | pod-01 | M | todo |
| [pod-05](pod-05-pod-service.md) | PodService: waits, facts, store, puller | pod-03, pod-04 | M | todo |
| [pod-06](pod-06-pod-card-app.md) | Pod card and suggestion card in the app | pod-05 | M | todo |
| [pod-07](pod-07-pod-e2e.md) | E2E: this Mac plus 4 simulated machines | pod-06 | S | todo |
| [pod-08](pod-08-pod-simulation.md) | Simulation harness and golden file | pod-04, pod-05 | M | todo |
| [pod-09](pod-09-pod-docs.md) | Docs, glossary, release note for the virtual pod | pod-07, pod-08 | S | todo |
| [points-01](points-01-people-migration.md) | People table and migration | none (after pod-09) | S | todo |
| [points-02](points-02-key-member-linking.md) | Link keys to members | points-01 | M | todo |
| [points-03](points-03-weighted-queue.md) | Weighted queue | none (after pod-09) | S | todo |
| [points-04](points-04-points-core.md) | Points core: decide, stores, lots, cap, expiry | points-01 | M | todo |
| [points-05](points-05-earning-in-answer-path.md) | Earning in the answer path | points-02, points-04 | S | todo |
| [points-06](points-06-points-views.md) | Member and owner views, grant, off switch | points-05 | M | todo |
| [points-07](points-07-priority.md) | Priority: header, burn, refund, weights | points-03, points-05 | M | todo |
| [points-08](points-08-daily-limit-purchase.md) | Daily limit purchase | points-05 | S | todo |
| [points-09](points-09-points-e2e.md) | E2E: this Mac plus 4 simulated machines | points-07, points-08 | S | todo |
| [points-10](points-10-points-simulation.md) | Simulation checks and golden file (points) | points-07, points-08, pod-08 | M | todo |
| [points-11](points-11-points-docs.md) | Docs, spec amendments, release notes (points) | points-09, points-10 | S | todo |

Total: pod 13.5 d, points 13.5 d, 27 d.

Founder decisions applied (final): Q29 no points when requester and serving machine belong to the same person, members earn from the owner's requests; Q30 `allow_pull` ("Allow the pool to download models here") on for new joins, off for older configs; Q31 owner key weight 4, free; Q32 hidden memory is treated like hidden disk.

## Resolved before build (2026-12-13)

These answer the inconsistencies flagged while writing the tickets. Where a ticket or spec says otherwise, this list wins.

1. Time: pure modules take `now` in the code's existing unit, `f64` seconds since the Unix epoch (`now_ts`). No new `Ts` type. The queue keeps `Instant` internally; the simulation passes seconds.
2. KV fallback (founder, pod-01): without a model shape, KV is the integer constant `KV_BYTES_PER_TOKEN = 131072` bytes (0.125 MiB). This replaces the old `KV_GIB_PER_TOKEN = 0.000_125` GiB; specs that say "0.125 MB" mean this value.
3. Warm models: `fit::fits` takes one `free` value; callers pass total memory for an already-loaded model and free memory otherwise.
4. Glossary terms Pod card, Placement suggestion and Guest key are already defined; specs 14 and 15 no longer list them as proposals (fixed in pod-09 and points-11).
5. `Db::record_usage` returns the new usage id (points-05).
6. Queue: only a `weight` parameter is added to the existing `push(key, job, now, cap)`.
7. `members` table keeps its name for now (it holds machines); a rename is a later ticket.
8. NoMachine trigger: pod-05 must check where `listed` is set relative to `fits` before relying on the 404 path, with a test.
9. Share switches map to existing fields as pod-02 proposes (memory = ram_gb, free memory = free_gb, GPU = gpu/vram_gb/unified_memory, power = on_ac/battery_pct), plus chip and free disk as new facts. Pending founder confirmation at gate 2.
10. Test harness: pod-02, pod-03 and pod-07 extend `tests/common/mod.rs` (model sizes, `/api/show`, `/api/pull` on the fake backend); tests stay serialised.
