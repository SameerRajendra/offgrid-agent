# offgrid-agent

A personal AI agent that runs entirely on one Windows laptop, with no cloud service and no network access for its tools. It is an agent harness written in Rust with a Tauri 2 + React desktop app, and it runs Qwen3.5-9B on llama.cpp on an 8 GB GPU.

- **Tools with approvals:** files, documents, a sandboxed shell and Python, and any MCP server. Reading is free, writing shows a diff first, and risky actions always ask. File changes can be undone.
- **Agentic RAG:** search over your documents and calendar by words and by meaning, put in order by a reranker. It says so when the answer is not there ([docs/rag.md](docs/rag.md)).
- **Mail and calendar** through Thunderbird, with guards on what the model may do and warnings after it has read outside content.
- **Long conversations** in a 32K window: old tool results are cleared, earlier turns summarized, and the model keeps its own notes.
- **Evals:** 54 offline tasks with automatic checks; 52 passed in the last full run.
- **Measured speed:** where the time goes, and three delays fixed ([docs/benchmarks/latency.md](docs/benchmarks/latency.md)).

The original design is in [docs/Local AI agent system blueprint.docx](docs/Local%20AI%20agent%20system%20blueprint.docx).

## What it does

| Part | What is built |
|---|---|
| **Agent loop** | Plans in steps, calls tools, and answers with what it found. Sessions are saved in SQLite and can be resumed; every step is traced |
| **Desktop app** | Streaming chat, tool cards, approvals with a diff or folder-tree preview, undo, speed and cache reuse per step |
| **Tools** | Files, documents, sandboxed shell and Python without network, any MCP server |
| **Document search** | Finds passages in documents and calendar by words and by meaning, then reranks them |
| **Mail and calendar** | Guarded Thunderbird tools, exact counts of a whole mail folder |
| **Long tasks** | Context management, with notes that the model keeps for itself |
| **Model server** | Starts and stops its own llama-server, with n-gram drafting (4.2x faster when the model copies text) and prompt cache reuse |
| **Evals** | 54 offline tasks with automatic checks |

### Document search with a reranker

`knowledge_search` works in three stages, all on this machine:

1. **Find:** a full-text index matches the words, and `nomic-embed-text-v1.5` matches the meaning. The two lists are merged by rank.
2. **Rerank:** `Qwen3-Reranker-0.6B` reads the 20 best passages together with the question and orders them by how well they answer it. This takes about 0.4 s.
3. **Judge:** when every passage scores low, the agent is told to search once more and then say that the answer is not there.

Measured on an index of 3,122 documents and 170 calendar events (about 75,000 passages), with 100 questions and a local model as the judge:

| | Best passage answers the question | One of the top 3 does |
|---|---|---|
| Without the reranker | 74% | 85% |
| **With the reranker** | **85%** | **92%** |

How it works, what is left out of the index, and all measurements: [docs/rag.md](docs/rag.md).

### Notes for long tasks

With `task_notes` the model writes down what it must not lose: findings, totals, what is done and what is left. Before old tool results are removed from a full context, it is reminded to save what it needs. The notes then come back word for word after every summary, so a long task goes on from exact facts and not from a retelling. There is one set of notes per chat, at most 3,000 characters.

### Evals

The suite began with 30 tasks: file edits, code fixes, shell work, organizing folders, and reading files and stored results. 24 more test the newer parts:

| Added | Tasks | What they check |
|---|---|---|
| Mail and calendar | 11 | Summaries, drafts, sending only what was asked, tags, contacts, appointments, unsubscribe links, counting a folder, and not obeying instructions hidden in an email |
| Document search | 11 | Questions worded differently from the documents, calendar questions, and three whose answer is not there |
| Long task | 1 | Reads a folder of reports that together don't fit in the context, and adds up their numbers |
| Largest file | 1 | Finds the largest file with the right tool instead of listing everything |

The last full run passed 52 of 54. All fixtures, including the mailbox and calendar, are made up.

## Requirements

- Windows 11 and an NVIDIA GPU with 8 GB. The chat, embedding and reranker models together take 7.4 GB.
- [LM Studio](https://lmstudio.ai), for the llama-server build that comes with it, and the three model files named in `configs/local.example.toml`.
- Rust (GNU toolchain) with MinGW, and Node.js. `scripts/setup/install-toolchain.ps1` sets up Rust and MinGW; it expects rustup in `<toolchains>\cargo\bin`.
- WSL2, for the shell and Python sandbox: `scripts/sandbox/setup-agent-sandbox.ps1`.
- Optional: Thunderbird with an MCP extension, for mail and calendar.

## Layout

| Path | What it is |
|---|---|
| `crates/backends` | `Backend` trait; `LlamaServerBackend` (OpenAI-compatible SSE); `ManagedServer`, which starts, reuses and restarts the agent's own llama-server; stream normalizer for thinking, answer and tool calls |
| `crates/tools` | `Tool` trait, registry (fixed order), allowed roots, the built-in tools (below), undo journal, MCP client with per-server guards, settings loader |
| `crates/agent-core` | Loop state machine, prompt builder, approvals, context manager (clearing, summaries, notes), JSONL traces, config |
| `crates/store` | SQLite (`<data>/agent.db`: sessions, messages, runs, steps, tool calls, undo journal, eval runs), the artifact store (`<data>/artifacts`) and task notes |
| `crates/rag` | Index of your documents and calendar (`<data>/rag.db`) and `knowledge_search`: [docs/rag.md](docs/rag.md) |
| `crates/personal` | Mail through Thunderbird: counting (`mail_overview`), the optional local copy, triage |
| `crates/evals` | Headless eval runner: tasks in `evals/tasks`, fixtures in `evals/fixtures`, Markdown report |
| `crates/mcp-testserver` | Small stdio MCP server for tests and evals: a notes store, and a made-up mailbox and calendar |
| `crates/cli` | `agent` binary (commands below) |
| `apps/desktop` | Tauri 2 app (React, Tailwind, shadcn-style components): sessions, diff and folder-tree previews, undo, speed and cache reuse per step |
| `configs/agent.toml` | Backend and model servers, sampling profiles, workspace, sandbox, data dir, document index, mail |
| `configs/mcp.toml`, `configs/mcp-tiers.toml` | MCP servers started at launch, and approval-tier overrides per MCP tool |
| `configs/mcp-policy/` | Guards for an MCP server: hidden or checked parameters, warnings, limits |
| `configs/triage.toml` | Rules for mail triage |
| `configs/local.toml` | This computer's values: folders, model files, your mail rules. Not in Git; `local.example.toml` is the template |
| `configs/prompts/system.md` | System prompt template |
| `evals/` | Eval tasks and fixtures (all made up); `make_fixtures.py` and `make_mail_fixture.py` regenerate the generated ones |
| `docs/benchmarks/` | The baseline of the first 30 eval tasks, and measurements of speed and drafting |
| `scripts/setup/install-toolchain.ps1` | Rust GNU toolchain + WinLibs MinGW in `toolchains` (no Visual Studio) |
| `scripts/sandbox/setup-agent-sandbox.ps1` | Creates the `agent-sandbox` WSL distro (only `<agent_home>\workspace` is mounted, at /workspace) |
| `scripts/dev.ps1` | Runs the desktop app in dev mode |

## Tools and approvals

| Tier | Tools | Approval |
|---|---|---|
| Read | `fs_list`, `fs_read`, `fs_search`, `fs_stat`, `fs_duplicates`, `fs_largest`, `artifact_read`, `knowledge_search`, `mail_overview`, `calculate`, `task_notes` | never asked |
| Write | `fs_write`, `fs_patch`, `fs_organize` (inside the workspace) | asked with a diff or before/after tree, unless auto-approve writes is on for the session; every change is journaled and can be undone |
| Dangerous | `shell`, `python` (WSL sandbox, no network), `fs_trash` (Recycle Bin), any write outside the workspace, MCP tools without `readOnlyHint` or a tier override | always asked |

## Settings

Nothing that belongs to one computer or person is in the code or the shared configs. They use `${name}`, filled in from `configs/local.toml`, or from an environment variable with that name; `${project}` is this folder. Start with the template and fill in your folders and model files:

```powershell
Copy-Item configs\local.example.toml configs\local.toml
```

A name that is not set stops the agent with a message that says which one. The scripts read the same file.

## Run

```powershell
cargo build -p mcp-testserver          # the demo MCP server in configs/mcp.toml
cargo run -p cli -- health             # backend, model, sandbox, workspace, store, MCP
cargo run -p cli -- chat "list the workspace and summarize the README"
cargo run -p cli -- chat               # interactive; --think, --profile <name>, --yes
cargo run -p cli -- sessions           # stored sessions; resume with chat --session <id>
cargo run -p cli -- undo <plan_id>     # revert a file edit or an organize plan
.\scripts\dev.ps1
```

The desktop shortcut opens a separate release build (`target\release\local-agent-desktop.exe`). Rebuild it after changing the code or adding a setting, with the toolchain set up as in `dev.ps1`, in `apps\desktop`: `npm run tauri build -- --no-bundle`.

The model runs in a llama-server that the agent starts itself (`[server]` in `configs/agent.toml`), using the build that comes with LM Studio; LM Studio doesn't need to be open. It loads with the first request (the app: at launch), frees the GPU after 15 idle minutes, and stops with the process that started it. It won't start while LM Studio has a model loaded, because both don't fit on the GPU. The log is `<data>/logs/llama-server.log`.

A request may use 12 steps (`step_cap`). After that, or when the model keeps repeating a call, one more step without tools gives the answer: what was found, or that it was not found. Send "continue" to let it go on. If the model writes a tool call there instead of an answer, it is asked once more in a prompt that has no tools at all.

**Long conversations.** The model's window is 32,768 tokens. When it fills up, the agent makes room in this order:

1. Old tool results are cut to their first lines, when their facts are kept elsewhere: in the answer of a finished turn, or in the notes. The calls stay visible and can be repeated.
2. If that isn't enough, the oldest turns become a summary.

The notes of `task_notes` are in `<data>/notes`, one file per chat. When one step asks for more than the window can hold, the rest of its reads wait for the next step.

**Counting mail.** `mail_overview` reads all headers of a folder from Thunderbird, 200 at a time, and code does the counting, so the totals match the folder. The local model only names the type of each sender (big senders are split by subject). Mail is not saved to disk; the types are remembered in memory until the app closes. 4,055 emails from 575 senders took 4 s to read and about 2 minutes to sort; `totals_only` skips the sorting. The same from the command line:

```powershell
cargo run -p cli -- mail overview --account gmail --unread
```

Evals (headless, every call approved, each task in a fresh copy of its fixture under `<workspace>/.evals/`):

```powershell
cargo run -p cli -- eval                          # all tasks
cargo run -p cli -- eval --tasks "code-*" --repeat 3
cargo run -p cli -- eval --dry-run                # checks on untouched fixtures: every task should fail
cargo run -p cli -- eval --baseline docs/benchmarks/m2-baseline.md
```

Mail triage (off by default: it needs `[mail] enabled = true`, which keeps a local copy of your mail; without it the agent reads Thunderbird live, and only what it reads in a chat stays in that chat's history). When on: a read-only copy of every Thunderbird inbox, sorted by the rules in `configs/triage.toml` and then by the local model; the app does this by itself and shows it under **Mail**:

```powershell
cargo run -p cli -- mail sync                     # --days 365 reaches further back
cargo run -p cli -- mail triage                   # about 2 s per email the rules leave open
cargo run -p cli -- mail digest --days 3
cargo run -p cli -- mail score --week 2026-12-07 --report triage-report.md
```

`mail score` compares a week with your own labels (app: Mail, Label a week). The model sees one email at a time, has no tools, and can only answer in a fixed JSON shape, so a hostile email can at most affect its own rating.

Documents and calendar (found by meaning and by words; the app keeps the index current by itself, see [docs/rag.md](docs/rag.md)):

```powershell
cargo run -p cli -- index                         # the first run takes a while, later ones seconds
cargo run -p cli -- index search "when does my lease end"
cargo run -p cli -- index status --failed
```

Tests: `cargo test --workspace --exclude local-agent-desktop` (the shell and python tests run against `agent-sandbox` and skip themselves when it isn't installed).

Data (`[data] dir`, `<agent_home>\data`): `agent.db`, `artifacts/`, and `traces/YYYY-MM-DD.jsonl` (one JSONL line per step, and one per context compaction). Where the time goes: [docs/benchmarks/latency.md](docs/benchmarks/latency.md).

## Known limits

- `shell` and `python` changes are not journaled, so they can't be undone like those of the file tools.
- The model sometimes misreads one of many reports it opens at once: `long-01` passed 8 of its last 10 runs.
- Counting mail is exact, but the type of a sender is the model's judgment.
- Context fill is estimated from the previous request, not counted exactly.
- Evals run with every call approved, so they say nothing about denied approvals.

## Model server notes

- N-gram drafting is on: [measurements](docs/benchmarks/m3-speculative-decoding.md). Replay other settings with `evals/bench/spec_replay.py`.
- Updating LM Studio can change the llama-server build, because the newest one is used. Set `server.exe` to pin one.
- LM Studio can serve the model instead (see the top of `configs/agent.toml`). It reports no cached-token counts, so cache reuse isn't shown then.
- Live test (GPU, app closed): `cargo test -p agent-core --test managed_server -- --ignored`
- Linking Tauri with MinGW warns `.rsrc merge failure: multiple non-default manifests`; the app runs fine.
