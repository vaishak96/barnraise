# UX review, round 2

Same walk as round 1, now with a slow fake backend (1.6 s first token) so the waiting states can be seen. Clicks: A 4, B 4 (one pasted link instead of code plus address), C 2, D 2, E 3, F 7. No console errors, no 4xx.

| # | Finding | Rating | Status |
|---|---|---|---|
| 1 | Phone: Machines, Keys and Models tables are cut off on the right, so columns such as "reply time" and the Revoke/Remove buttons are out of sight | high | fixed: on phones each row becomes a labelled card |
| 2 | Ask progress ("Answering... 3 s, about 4 tokens so far") sat below the input, far from the answer | medium | fixed: shown inside the answer bubble |
| 3 | A friend needs the address as well as the code; the address was a small grey line at the bottom of the Invite tab | medium | fixed: "Copy link with address" is the main action and the Join box accepts the link; address shown in bold |
| 4 | After joining, nothing says it worked; after leaving, the page just changes | medium | fixed: "You are in..." and "You left..." notes |
| 5 | Placeholder on Invite named a real-looking model | low | fixed |
| 6 | "busy now" bar wraps onto two lines inside the phone card | low | open |
