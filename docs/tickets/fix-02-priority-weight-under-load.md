# fix-02 A weight 4 key gets 4 times the grants under load

Size M (1.5 d) | Depends on: points-07 | Status: done

## Why
Source: simulation report, bug 2. Spec 15: a backlogged key of weight 4 gets four times the grants of a key of weight 1. In a closed loop over the real pool (4 keys, 9 places) the weight 4 keys got 1.5 to 2.2 times as many answers. The queue unit tests use a static backlog and pass; the pool path was not tested under load. Diagnose first with a deterministic test, and if 4 times is not what the spec promises, fix the docs instead.

## Scope
- A test at the pool seam in `tests/queue.rs`: two keys of weight 4 and two of weight 1, all backlogged (20 clients each sending the next request when the last answer ends), 3 machines with 3 places each; count answers after a warm-up and before the stop.
- The fix goes where the test points. Nothing about the weights themselves changes.

## Out of scope
Changing the weights, the tag formula, the points burn, or the 60 s maximum wait. Fairness between keys of equal weight.

## Acceptance criteria
1. In the test above the answers of the weight 4 keys are between 3.2 and 4.8 times those of the weight 1 keys; the test fails on the code before the fix.
2. The order in which the queue grants places depends only on the tags, never on which job is looked at when a place frees up.
3. A job of another model that can be placed is still served when the head job cannot be.
4. Spec 15 states that the 4 times holds while both keys are backlogged.

## Test plan (write first)
The closed-loop test above (red first, with the count it saw), plus a unit test in `src/queue.rs` for criterion 2 and 3.

## Risks
- Closed-loop clients finish after the stop while the queue drains with no new arrivals; those answers must not be counted or the ratio drifts to 1.
- The test takes about 10 s; it is serialised like the other pool tests.
