# N-gram speculative decoding on the agent's own traffic (2026-12-21)

**Result:** `--spec-type ngram-simple --spec-draft-n-max 64` generates 4.2x faster when the model copies
text from its prompt, and about 7-14% faster on ordinary tasks (close to noise). Evals: 40/40.

Setup: Qwen3.5-9B Q4_K_M, llama-server 1.2.0-dev (b4db4eb, bundled with LM Studio), RTX 4060 laptop,
32K context, one slot, temperature 0, fresh server per trace. The GPU was power-limited (about 45 W) for
at least part of the runs, so read the ratios, not the absolute speeds.

Traces, recorded with agent-serving-bench's `record/proxy.py`:
- **tasks**: every 4th eval task, 36 requests, about 3,900 output tokens
- **copy**: 2 requests from a real session that copied a 200-line listing into a script, 4,353 output tokens.
  Private mail: kept in `${agent_home}\data\bench`, not in the repo.

| Config | tasks tok/s | copy tok/s | copy decode s | accepted (tasks / copy) | same output as base (tasks / copy) |
|---|---:|---:|---:|---|---|
| base (first run) | 34.1 | 34.6 | 125.9 | - | - |
| **ngram-simple, 64** | **36.4** | **144.3** | **30.2** | 25% / 74% | 34/36, 2/2 |
| ngram-simple, n=8 m=16 | 34.8 | 117.3 | 37.1 | 34% / 82% | 30/36, 1/2 |
| ngram-mod | 35.9 | 72.8 | 59.8 | 90% / 98% | 35/36, 2/2 |
| ngram-map-k, 64 | 32.0 | 149.4 | 29.1 | 33% / 79% | 34/36, 2/2 |
| base (last run) | 32.0 | 32.7 | 133.0 | - | 36/36, 2/2 |

- The baseline drifted 6% between its two runs, so differences of that size on `tasks` mean little.
- Drafting is not byte-exact here: the baseline repeats itself 36/36, ngram-simple differs on 2 of 36.
- Eval suite at the agent's normal settings: 40/40 with ngram-simple (30 + 10 in three runs, because the first
  hit a time limit), 40/40 without. One attempt per task.
- Prompt-cache reuse works across steps with this hybrid model: later steps process only the new tokens.

Rerun: `python evals/bench/spec_replay.py --configs base,simple,base2 --traces <trace.jsonl> --out results.json`
