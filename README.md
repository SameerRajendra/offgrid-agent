# local-agent

A single-user AI agent that runs fully offline on this laptop: Tauri 2 + React UI, a Rust agent core, and Qwen3.5-9B. The design is in [docs/Local AI agent system blueprint.docx](docs/Local%20AI%20agent%20system%20blueprint.docx).

**Status: M2 is done.** On top of the M1 skeleton: undoable file edits and folder organizing, document reading (PDF, Word, PowerPoint, Excel), a SQLite store with resumable sessions, context compaction, MCP tools and an offline eval suite. Baseline: 30/30 eval tasks pass ([docs/benchmarks/m2-baseline.md](docs/benchmarks/m2-baseline.md)).

## Layout

| Path | What it is |
|---|---|
| `crates/backends` | `Backend` trait; `LlamaServerBackend` (OpenAI-compatible SSE); `ManagedServer`, which starts, reuses and restarts the agent's own llama-server; stream normalizer for thinking, answer and tool calls |
| `crates/tools` | `Tool` trait, registry (fixed order), allowed roots, the built-in tools (below), undo journal, MCP client |
| `crates/agent-core` | Loop state machine, prompt builder, approvals, context manager (compaction), JSONL traces, config |
| `crates/store` | SQLite (`<data>/agent.db`: sessions, messages, runs, steps, tool calls, undo journal, eval runs) and the artifact store (`<data>/artifacts`) |
| `crates/evals` | Headless eval runner: tasks in `evals/tasks`, fixtures in `evals/fixtures`, Markdown report |
| `crates/mcp-testserver` | Small stdio MCP server (a notes store) for testing the MCP client and tier mapping |
| `crates/cli` | `agent` binary (commands below) |
| `apps/desktop` | Tauri 2 app (React, Tailwind, shadcn-style components): sessions, diff and folder-tree previews, undo |
| `configs/agent.toml` | Backend, sampling profiles, workspace, sandbox, data dir |
| `configs/mcp.toml`, `configs/mcp-tiers.toml` | MCP servers started at launch, and approval-tier overrides per MCP tool |
| `configs/prompts/system.md` | System prompt template |
| `evals/` | Eval tasks and fixtures; `make_fixtures.py` regenerates the fixtures deterministically |
| `docs/benchmarks/` | Eval reports kept as baselines |
| `scripts/setup/install-toolchain.ps1` | Rust GNU toolchain + WinLibs MinGW on ${toolchains} (no Visual Studio) |
| `scripts/sandbox/setup-agent-sandbox.ps1` | Creates the `agent-sandbox` WSL distro (only ${agent_home}\workspace is mounted, at /workspace) |
| `scripts/dev.ps1` | Runs the desktop app in dev mode |

## Tools and approvals

| Tier | Tools | Approval |
|---|---|---|
| Read | `fs_list`, `fs_read`, `fs_search`, `fs_stat`, `artifact_read` | never asked |
| Write | `fs_write`, `fs_patch`, `fs_organize` (inside the workspace) | asked with a diff or before/after tree, unless auto-approve writes is on for the session; every change is journaled and can be undone |
| Dangerous | `shell`, `python` (WSL sandbox, no network), `fs_trash` (Recycle Bin), any write outside the workspace, MCP tools without `readOnlyHint` or a tier override | always asked |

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

The model runs in a llama-server that the agent starts itself (`[server]` in `configs/agent.toml`), using the build that comes with LM Studio; LM Studio doesn't need to be open. It loads with the first request (the app: at launch), frees the GPU after 15 idle minutes, and stops with the process that started it. It won't start while LM Studio has a model loaded, because both don't fit on the GPU. The log is `<data>/logs/llama-server.log`.

Evals (headless, every call approved, each task in a fresh copy of its fixture under `<workspace>/.evals/`):

```powershell
cargo run -p cli -- eval                          # all tasks
cargo run -p cli -- eval --tasks "code-*" --repeat 3
cargo run -p cli -- eval --dry-run                # checks on untouched fixtures: every task should fail
cargo run -p cli -- eval --baseline docs/benchmarks/m2-baseline.md
```

Tests: `cargo test --workspace --exclude local-agent-desktop` (the shell and python tests run against `agent-sandbox` and skip themselves when it isn't installed).

Data (`[data] dir`, default `${agent_home}\data`): `agent.db`, `artifacts/`, and `traces/YYYY-MM-DD.jsonl` (one JSONL line per step).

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
