# Where the agent's time goes (2026-12-23)

Setup: Qwen3.5-9B Q4_K_M, llama-server 1.2.0-dev bundled with LM Studio, RTX 4060 laptop (8 GB), 32K context,
one slot. Profiled with Nsight Systems 2026.3.1; captures in `${agent_home}\data\bench\nsight` (not in the repo).

## The GPU

| | Reading a prompt | Writing |
|---|---:|---:|
| Speed | about 2,150 tok/s | about 42 tok/s |
| GPU busy | 96% | 96% |
| Tensor cores active | 28% | 1% |
| Main routine | `mul_mat_q`, 78% of GPU time | `mul_mat_vec_q`, 87% of GPU time |
| Memory reads in that routine | 17% | 93% |
| Limited by | computation | memory bandwidth |

- `-ub 1024` and `2048` were no faster than the default 512 and use 130-400 MiB more.
- No power or heat limit was reported (about 100 W, 2,460 MHz).
- The embedding and reranker models on the GPU at the same time do not slow the chat model down.

## Delays in the agent, fixed

1. **Closed ports.** Windows takes 2 s to report that nothing listens on a local port, and a first message ran
   into up to four of those. Local connections now give up after 300 ms (`LOCAL_CONNECT`).
2. **Follow-up questions read the previous turn again.** Qwen's template drops the empty think block from every
   turn before the newest question, so text already read changed, and the model's recurrent layers cannot go back
   to an arbitrary point. `configs/templates/qwen3.5.jinja` keeps the block when thinking is off. With thinking
   on it is the original: seeing the empty blocks, the model hardly thought any more. It is made for Qwen3.5: remove
   `server.chat_template` when the model changes.
3. **Compaction made the user wait** for a summary, 7-15 s each time. Now it is made after an answer when the
   chat passes 70% of the budget, and a new message cancels it. During a run it happens at 85% (was 75%). The
   summary is at most 200 words (was 400). The user's requests are listed by the code, because the short summaries
   left out older ones. Each compaction has a line in the trace log: `compacted` when a step waited for it,
   `compacted_idle` when not.

The same 7-message chat before and after, temperature 0, seconds from sending to the end of the answer:

| Message | Before | After |
|---|---:|---:|
| 1. First message, nothing started | 15.6-15.9 | 7.2-8.4 |
| 2. Read one file | 3.1 | 2.8 |
| 3. Follow-up | 1.2 | 0.5 |
| 4. Read two files | 7.0 | 6.9 |
| 5. Follow-up | 2.9 | 0.7 |
| 6. Read two files | 6.7 | 6.3 |
| 7. Follow-up | 2.8 | 0.9 |

With a small window, so that both versions compact (before: 20K; after: 19K):

| Message | Before | After |
|---|---:|---:|
| 6. Read two files | 11.7 (waited for a summary) | 5.9 |
| 7. Follow-up | 9.2 (waited for a summary) | 1.4 |

Evals after the change: 47/50. `sh-02` and `rag-07` had failed at random before; `code-05` then passed 5 of 5.
Both templates render all 144 recorded eval requests the same, with thinking on and off.

One run each except message 1, so read differences under a second as noise.

## Limits

- With thinking on, a follow-up still reads the previous turn again.
- A long run that fills the window by itself still waits for a summary, a shorter one.
- Details of files read before a compaction are lost unless the summary has them. In the small-window chat both
  versions got a question about such a detail wrong. The model has to read the file again.
