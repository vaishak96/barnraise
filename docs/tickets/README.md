# Implementation tickets

Sources: [spec 14 virtual pod](../specs/14-virtual-pod.md) (pod-*), [spec 15 points](../specs/15-points.md) (points-*), [spec 13](../specs/13-scheduler-v2.md). Terms follow [GLOSSARY.md](../../GLOSSARY.md). Points are built after the pod (founder), so every points ticket comes after pod-09 in the order below.

Sizes: S up to 1 d, M 1.5 to 2 d, L more than 2 d (none). Every ticket ships alone with `cargo test` green and no change for existing users unless it says so. Integration tests use ports 8740-8749.

| id | title | depends on | size | status |
|---|---|---|---|---|
| [pod-01](pod-01-fit-module.md) | One fit function, used by the scheduler | none | S | todo |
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
