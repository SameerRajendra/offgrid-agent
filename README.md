# offgrid-agent

A personal AI agent that runs entirely on one Windows laptop, with no cloud service and no network access for its tools. It is an agent harness written in Rust with a Tauri 2 + React desktop app, and it runs Qwen3.5-9B on llama.cpp on an 8 GB GPU.

- **Tools with approvals:** files, documents, a sandboxed shell and Python, and any MCP server. Reading is free, writing shows a diff first, and risky actions always ask. File changes can be undone.
- **Agentic RAG:** search over your documents and calendar by words and by meaning, put in order by a reranker. It says so when the answer is not there ([docs/rag.md](docs/rag.md)).
- **Mail and calendar** through Thunderbird, with guards on what the model may do and warnings after it has read outside content.
- **Long conversations** in a 32K window: old tool results are cleared, earlier turns summarized, and the model keeps its own notes.
- **Evals:** 54 offline tasks. The last full run passed 52 of them.
- **Measured speed:** where the time goes, and three delays fixed ([docs/benchmarks/latency.md](docs/benchmarks/latency.md)).

The original design is in [docs/Local AI agent system blueprint.docx](docs/Local%20AI%20agent%20system%20blueprint.docx).

## Layout

| Path | What it is |
|---|---|
| `crates/backends` | `Backend` trait; `LlamaServerBackend` (OpenAI-compatible SSE); `ManagedServer`, which starts, reuses and restarts the agent's own llama-server; stream normalizer for thinking, answer and tool calls |
| `crates/tools` | `Tool` trait, registry (fixed order), allowed roots, the built-in tools (below), undo journal, MCP client |
| `crates/agent-core` | Loop state machine, prompt builder, approvals, context manager (compaction), JSONL traces, config |
| `crates/store` | SQLite (`<data>/agent.db`: sessions, messages, runs, steps, tool calls, undo journal, eval runs) and the artifact store (`<data>/artifacts`) |
| `crates/rag` | Index of your documents and calendar (`<data>/rag.db`) and `knowledge_search`: [docs/rag.md](docs/rag.md) |
| `crates/evals` | Headless eval runner: tasks in `evals/tasks`, fixtures in `evals/fixtures`, Markdown report |
| `crates/mcp-testserver` | Small stdio MCP server (a notes store) for testing the MCP client and tier mapping |
| `crates/cli` | `agent` binary (commands below) |
| `apps/desktop` | Tauri 2 app (React, Tailwind, shadcn-style components): sessions, diff and folder-tree previews, undo |
| `configs/agent.toml` | Backend, sampling profiles, workspace, sandbox, data dir |
| `configs/mcp.toml`, `configs/mcp-tiers.toml` | MCP servers started at launch, and approval-tier overrides per MCP tool |
| `configs/local.toml` | This computer's values: folders, model files, your mail rules. Not in Git; `local.example.toml` is the template |
| `configs/prompts/system.md` | System prompt template |
| `evals/` | Eval tasks and fixtures; `make_fixtures.py` regenerates the fixtures deterministically |
| `docs/benchmarks/` | Eval reports kept as baselines |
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

`task_notes` is the model's own notes file, one per chat in `<data>/notes`, at most 3,000 characters. It is reminded to use it before results go, and the notes follow every summary word for word. When one step asks for more than the window can hold, the rest of its reads wait for the next step.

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
cargo run -p cli -- mail score --week 2026-12-07 --report docs/benchmarks/m2b-triage.md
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

## M1 notes for later phases

- LM Studio thinks even with `enable_thinking: false`; `reasoning_effort: "none"` turns it off, so no-thinking profiles send both fields.
- LM Studio reports no cached-token counts, so prefix-cache reuse can't be measured yet. Prefill time does fall across steps (about 1040 → 570 → 290 ms), which suggests reuse. Measuring it properly needs llama-server's `timings`: that's M3.
- Timings come from the client's wall clock (`timing_source: "wall"`) until the backend reports server timings.
- Linking Tauri with MinGW warns `.rsrc merge failure: multiple non-default manifests`; the app runs fine.

## Model server notes

- N-gram drafting is on: [docs/benchmarks/m3-speculative-decoding.md](docs/benchmarks/m3-speculative-decoding.md). Replay other settings with `evals/bench/spec_replay.py`.
- Updating LM Studio can change the llama-server build, because the newest one is used. Set `server.exe` to pin one.
- Live test (GPU, app closed): `cargo test -p agent-core --test managed_server -- --ignored`

## M2 notes for later phases

- LM Studio has no tokenize endpoint, so context fill is estimated from the chars-per-token ratio measured on the previous request (`usage.prompt_tokens`). llama-server's `/tokenize` can make it exact in M3.
- The eval baseline is saturated (30/30 in one attempt at temperature 0.7, all approvals allowed). It needs harder tasks, `--repeat` runs for variance, and negative tasks (denials, prompt injection in fixtures, paths outside the workspace) to keep catching regressions.
- `shell` and `python` changes are not journaled, so they can't be undone like the file tools.
