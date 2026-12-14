# tuner-10 Tuner metrics

Size S (1 d) | Depends on: tuner-04, tuner-08 | Status: done

## Why
Show what the tuner did and whether it hurt (reloads).

## Scope
- Counters and gauges in spec 16 Metrics, registered like the existing ones in `metrics.rs`; reload detection: a model unloaded by the tuner is requested again within 10 min.

## Out of scope
Dashboards.

## Interface
Prometheus names in spec 16.

## Acceptance criteria
1. Each action kind increments once with the mode label.
2. `barnraise_tuner_reloads_total` increases only for tuner unloads.
3. Gauges disappear for machines that left.

## Test plan (write first)
`tests/metrics.rs`: `tuner_actions_counted`, `reload_counted`, `gauge_removed_on_leave`.

## Dependencies
tuner-04, tuner-08. Spec: [16 machine tuner](../specs/16-machine-tuner.md).

## Risks
- Label cardinality: machine names only, no model in the gauge labels.
