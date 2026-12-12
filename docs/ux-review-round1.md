# UX review, round 1

Method: Playwright walk of journeys A-F at 1280x800 and 390x844 with a fake backend (see `scratchpad/shots/ux3.js`, not in the repo). First-time non-technical user.

Clicks: A 4, B 5-6, C 2, D 2, E 3, F 6-7. No console errors, no 4xx.

| # | Finding | Rating | Status |
|---|---|---|---|
| 1 | After "Start pool" the owner lands on a long Pool page with the key form on top; the next step (invite a machine) is not visible | high | fixed: "Getting started" 3-step card; activity and machines first; key form under "Make a key for an app" |
| 2 | Ask: nothing moves while the model works; no sign of tokens growing; tokens never explained | high | fixed: "Working... N s, about K tokens so far", "thinking" note for reasoning models, one-line token explainer |
| 3 | Join: pool address field hidden until an error; the error pointed to the wrong place; arbitrary model preselected out of 25; list unbounded | high | fixed: address always visible with a hint; model list scrolls; preselect only when exactly one model; human error if none ticked |
| 4 | Member Pool after the owner removed the machine: raw "error sending request for url" over stale data | high | fixed: plain sentence with next step, stale data cleared, raw text under Details |
| 5 | Phone: "My machine" facts table clipped on the right | medium | fixed: label/value rows stack on phones |
| 6 | Welcome text says "endpoint", "API keys", "LLM" | medium | fixed: plain words |
| 7 | "1 requests" | low | fixed |
| 8 | Leaving the pool drops back to the join form without saying it worked | low | open |
