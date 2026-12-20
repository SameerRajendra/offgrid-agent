# local-agent

A single-user AI agent that runs fully offline on this laptop: Tauri 2 + React UI, a Rust agent core, and Qwen3.5-9B. The design is in [docs/Local AI agent system blueprint.docx](docs/Local%20AI%20agent%20system%20blueprint.docx).

**Status: M1 Skeleton is done.** The gate prompt "list the workspace and summarize the README" runs end to end in both the CLI and the desktop app.

## Layout

| Path | What it is |
|---|---|
| `crates/backends` | `Backend` trait; `LlamaServerBackend` (OpenAI-compatible SSE; LM Studio in M1); stream normalizer for thinking, answer and tool calls |
| `crates/tools` | `Tool` trait, registry (fixed order), allowed roots, `fs_list` / `fs_read` / `fs_search`, sandboxed `shell` |
| `crates/agent-core` | Loop state machine, prompt builder, approvals, JSONL traces, config |
| `crates/cli` | `agent` binary: `agent health`, `agent chat "<prompt>"`, `agent chat` (REPL) |
| `apps/desktop` | Tauri 2 app (React, Tailwind, shadcn-style components) |
| `configs/agent.toml` | Backend, sampling profiles, workspace, sandbox, data dir |
| `scripts/setup/install-toolchain.ps1` | Rust GNU toolchain + WinLibs MinGW on ${toolchains} (no Visual Studio) |
| `scripts/sandbox/setup-agent-sandbox.ps1` | Creates the `agent-sandbox` WSL distro (only ${agent_home}\workspace is mounted, at /workspace) |
| `scripts/dev.ps1` | Runs the desktop app in dev mode |

## Run

```powershell
lms server start
lms load qwen/qwen3.5-9b --gpu max -c 32768 -y
cargo run -p cli -- health
cargo run -p cli -- chat "list the workspace and summarize the README"
.\scripts\dev.ps1
```

Tests: `cargo test --workspace --exclude local-agent-desktop` (the shell tests run against `agent-sandbox` and skip themselves when it isn't installed).

Traces: one JSONL line per step in `${agent_home}\data\traces\YYYY-MM-DD.jsonl`.

## M1 notes for later phases

- LM Studio thinks even with `enable_thinking: false`; `reasoning_effort: "none"` turns it off, so no-thinking profiles send both fields.
- LM Studio reports no cached-token counts, so prefix-cache reuse can't be measured yet. Prefill time does fall across steps (about 1040 → 570 → 290 ms), which suggests reuse. Measuring it properly needs llama-server's `timings`: that's M3.
- Timings come from the client's wall clock (`timing_source: "wall"`) until the backend reports server timings.
- Linking Tauri with MinGW warns `.rsrc merge failure: multiple non-default manifests`; the app runs fine.
