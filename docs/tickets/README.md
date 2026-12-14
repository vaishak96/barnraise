# Implementation tickets

Sources: [spec 14 virtual pod](../specs/14-virtual-pod.md) (pod-*), [spec 15 points](../specs/15-points.md) (points-*), [spec 13](../specs/13-scheduler-v2.md), [spec 16 machine tuner](../specs/16-machine-tuner.md) (tuner-*). Terms follow [GLOSSARY.md](../../GLOSSARY.md). Points are built after the pod (founder), so every points ticket comes after pod-09 in the order below.

Sizes: S up to 1 d, M 1.5 to 2 d, L more than 2 d (none). Every ticket ships alone with `cargo test` green and no change for existing users unless it says so. Integration tests use ports 8740-8749.

| id | title | depends on | size | status |
|---|---|---|---|---|
| [pod-01](pod-01-fit-module.md) | One fit function, used by the scheduler | none | S | done |
| [pod-02](pod-02-agent-facts.md) | Agent facts and per-fact share switches | pod-01 | M | done |
| [pod-03](pod-03-agent-pull.md) | Agent pull endpoint and allow_pull | pod-02 | M | done |
| [pod-04](pod-04-pod-advise.md) | Pure pod module: advise, shown, dismissed, card | pod-01 | M | done |
| [pod-05](pod-05-pod-service.md) | PodService: waits, facts, store, puller | pod-03, pod-04 | M | done |
| [pod-06](pod-06-pod-card-app.md) | Pod card and suggestion card in the app | pod-05 | M | done |
| [pod-07](pod-07-pod-e2e.md) | E2E: this Mac plus 4 simulated machines | pod-06 | S | done |
| [pod-08](pod-08-pod-simulation.md) | Simulation harness and golden file | pod-04, pod-05 | M | done |
| [pod-09](pod-09-pod-docs.md) | Docs, glossary, release note for the virtual pod | pod-07, pod-08 | S | done |
| [points-01](points-01-people-migration.md) | People table and migration | none (after pod-09) | S | done |
| [points-02](points-02-key-member-linking.md) | Link keys to members | points-01 | M | done |
| [points-03](points-03-weighted-queue.md) | Weighted queue | none (after pod-09) | S | done |
| [points-04](points-04-points-core.md) | Points core: decide, stores, lots, cap, expiry | points-01 | M | done |
| [points-05](points-05-earning-in-answer-path.md) | Earning in the answer path | points-02, points-04 | S | done |
| [points-06](points-06-points-views.md) | Member and owner views, grant, off switch | points-05 | M | done |
| [points-07](points-07-priority.md) | Priority: header, burn, refund, weights | points-03, points-05 | M | done |
| [points-08](points-08-daily-limit-purchase.md) | Daily limit purchase | points-05 | S | done |
| [points-09](points-09-points-e2e.md) | E2E: this Mac plus 4 simulated machines | points-07, points-08 | S | done |
| [points-10](points-10-points-simulation.md) | Simulation checks and golden file (points) | points-07, points-08, pod-08 | M | done |
| [points-11](points-11-points-docs.md) | Docs, spec amendments, release notes (points) | points-09, points-10 | S | done |
| [fix-01](fix-01-load-it-shares-the-model.md) | Load it makes the model servable | pod-05 | S | done |
| [fix-02](fix-02-priority-weight-under-load.md) | A weight 4 key gets 4 times the grants under load | points-07 | S | done |
| [fix-03](fix-03-owner-key-cannot-be-linked.md) | The owner key cannot be linked to a member | points-02 | S | done |
| [fix-04](fix-04-lockout-loopback-and-retry-after.md) | Lockout spares loopback, Retry-After tells the real wait | none | S | done |
| [fix-05](fix-05-metrics-gaps.md) | Metrics: points burned, revoked keys | points-07 | S | done |
| [fix-06](fix-06-suggestion-target-is-stable.md) | A shown suggestion keeps its machine | pod-04 | S | done |
| [fix-07](fix-07-second-key-for-a-person.md) | A second Create key for gives a plain message | points-06 | S | done |
| [fix-08](fix-08-refunds-in-the-audit-table.md) | Refunds are written to points_event | points-07 | S | done |
| [fix-09](fix-09-hidden-gpu-shows-no-unified-memory.md) | A hidden GPU hides unified memory as no value | pod-02 | S | done |
| [fix-10](fix-10-unused-invite-person-not-offered.md) | A member who never joined is not offered in Link to member | points-02 | S | done |
| [fix-11](fix-11-own-invite-for-a-member-refused.md) | An own invite for someone who is not the owner is refused | points-01 | S | done |
| [tuner-01](tuner-01-ps-facts.md) | Loaded model details from /api/ps | none | S | todo |
| [tuner-02](tuner-02-decide-limit.md) | Pure tune module: memory, parallel limit, mode gate | tuner-01 | M | todo |
| [tuner-03](tuner-03-decide-keepalive-unload.md) | Decide: keep-alive from request gaps, one unload when tight | tuner-02 | M | todo |
| [tuner-04](tuner-04-tuner-shell.md) | Tuner shell: tick loop, unload, keep_alive on requests | tuner-03 | M | todo |
| [tuner-05](tuner-05-effective-limit.md) | Effective parallel limit replaces max concurrent at admission | tuner-02, tuner-04 | S | todo |
| [tuner-06](tuner-06-mode-switch-ui.md) | My machine: tuner mode switch, advice cards, what the tuner did | tuner-04, tuner-05 | M | todo |
| [tuner-07](tuner-07-spare-routing.md) | Placement prefers spare capacity | tuner-05 | M | todo |
| [tuner-08](tuner-08-pool-hints.md) | Pool hints: keep hot, release cold | tuner-04, tuner-07 | M | todo |
| [tuner-09](tuner-09-owner-pool-view.md) | Owner Pool tab: tuner row per machine | tuner-06, tuner-08 | S | todo |
| [tuner-10](tuner-10-tuner-metrics.md) | Tuner metrics | tuner-04, tuner-08 | S | todo |
| [tuner-11](tuner-11-tuner-simulation.md) | Simulation: before and after numbers, golden file (tuner) | tuner-03, tuner-07, tuner-08 | M | todo |
| [tuner-12](tuner-12-tuner-e2e-real.md) | E2E on fake backends, then one real-hardware run | tuner-09, tuner-10, tuner-11 | M | todo |
| [tuner-13](tuner-13-tuner-docs.md) | Docs, glossary check, release note (tuner) | tuner-12 | S | todo |

Total: pod 13.5 d, points 13.5 d, 27 d. The fix tickets (2026-12-14, from the end-to-end simulation report) add 4.5 d; fix-10 and fix-11 (2026-12-14, founder decisions on the rest of bug 9) add 1 d.

Founder decisions applied (final): Q29 no points when requester and serving machine belong to the same person, members earn from the owner's requests; Q30 `allow_pull` ("Allow the pool to download models here") on for new joins, off for older configs; Q31 owner key weight 4, free; Q32 hidden memory is treated like hidden disk.

Tuner tickets (2026-12-14, spec 16, ADR 0003): 13 tickets, 15.5 d (S 4.5 d over 5, M 11 d over 8 incl. simulation). Built after the founder gives a separate go; no production code exists yet. Integration tests use ports 8750-8759.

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
9. Share switches map to existing fields as pod-02 proposes (memory = ram_gb, free memory = free_gb, GPU = gpu/vram_gb/unified_memory, power = on_ac/battery_pct), plus chip and free disk as new facts. Confirmed by the founder (Q33).
10. Test harness: pod-02, pod-03 and pod-07 extend `tests/common/mod.rs` (model sizes, `/api/show`, `/api/pull` on the fake backend); tests stay serialised.
