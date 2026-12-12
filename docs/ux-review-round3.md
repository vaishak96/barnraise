# UX review, round 3

Two passes: the fake backend (clean screenshots) and one real pass through the pool to a local Ollama with qwen3.5:4b. Ollama was shared with another job, so the latency below is noisy and was not tuned for.

Real pass: the answer "The capital of France is Paris." came back as 23 in + 8 out = 31 tokens, answered by the member machine. Thinking was off by default, so the token count is small. The round trip took 95.6 s, almost all of it model loading and queueing on the shared Ollama (31 tokens do not take that long). The screen showed "Working..." the whole time with no explanation.

| # | Finding | Rating | Status |
|---|---|---|---|
| 1 | A long first wait (cold model) looked like a hang | medium | fixed: after 8 s without a token the line adds "the first answer can take a minute while the model loads on the other machine" |
| 2 | "busy now" bar wraps inside the phone card | low | open |
| 3 | Tables on the owner Pool tab are still wide on desktop but readable | low | open |

No high findings. Stopping after round 3.
