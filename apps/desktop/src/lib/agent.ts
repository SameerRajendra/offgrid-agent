// Types mirror agent-core's AgentEvent (serde tag = "type", snake_case).
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export type Channel = "answer" | "thinking";
export type RiskTier = "read" | "write" | "dangerous";
export type RunStatus = "done" | "error" | "cancelled" | "step_cap";

export interface StepMetrics {
  prompt_tokens: number;
  cached_tokens: number | null;
  prefill_ms: number;
  ttft_ms: number;
  decode_tokens: number;
  decode_ms: number;
  prefill_tps: number | null;
  decode_tps: number | null;
  timing_source: "server" | "wall";
}

export type AgentEvent =
  | { type: "run_started"; run_id: string; session_id: string }
  | { type: "step_started"; run_id: string; step: number }
  | { type: "token_delta"; run_id: string; channel: Channel; text: string }
  | { type: "tool_call_started"; run_id: string; call_id: string; tool: string; args: unknown; risk: RiskTier; needs_approval: boolean }
  | { type: "tool_call_proposed"; run_id: string; call_id: string; tool: string; args: unknown; risk: RiskTier }
  | { type: "tool_result"; run_id: string; call_id: string; tool: string; ok: boolean; summary: string; output: string; truncated: boolean; duration_ms: number }
  | { type: "step_metrics"; run_id: string; step: number; metrics: StepMetrics }
  | { type: "run_finished"; run_id: string; status: RunStatus; steps: number; total_tokens: number; error: string | null };

export interface SessionInfo {
  session_id: string;
  profile: string;
  model: string;
  backend: string;
  workspace: string;
}

export interface Status {
  configured: boolean;
  error: string | null;
  backend_url: string | null;
  backend_up: boolean;
  model: string | null;
  model_available: boolean;
  sandbox_ok: boolean;
  workspace: string | null;
  profiles: string[];
  default_profile: string | null;
}

export const api = {
  startSession: (profile?: string) => invoke<SessionInfo>("start_session", { profile }),
  sendMessage: (sessionId: string, text: string, profile?: string) => invoke<string>("send_message", { sessionId, text, profile }),
  approveTool: (callId: string, decision: "allow" | "deny") => invoke<boolean>("approve_tool", { callId, decision }),
  cancelRun: (runId: string) => invoke<boolean>("cancel_run", { runId }),
  getStatus: () => invoke<Status>("get_status"),
  onEvent: (cb: (e: AgentEvent) => void): Promise<UnlistenFn> => listen<AgentEvent>("agent-event", (e) => cb(e.payload)),
};

// ---------------------------------------------------------------- view model

export type ToolStatus = "running" | "awaiting" | "ok" | "error";

export interface ToolBlock {
  kind: "tool";
  callId: string;
  tool: string;
  args: unknown;
  risk: RiskTier;
  status: ToolStatus;
  summary?: string;
  output?: string;
  truncated?: boolean;
  durationMs?: number;
}
export interface TextBlock {
  kind: "text";
  channel: Channel;
  text: string;
}
export type Block = TextBlock | ToolBlock;

export interface RunView {
  runId: string;
  blocks: Block[];
  steps: StepMetricsRow[];
  status?: RunStatus;
  error?: string | null;
  totalTokens?: number;
}
export interface StepMetricsRow extends StepMetrics {
  step: number;
}

export type Turn = { kind: "user"; id: string; text: string } | { kind: "run"; run: RunView };

function updateRun(turns: Turn[], runId: string, f: (r: RunView) => RunView): Turn[] {
  const i = turns.findIndex((t) => t.kind === "run" && t.run.runId === runId);
  if (i < 0) return turns;
  const next = turns.slice();
  next[i] = { kind: "run", run: f((turns[i] as { kind: "run"; run: RunView }).run) };
  return next;
}

function updateTool(r: RunView, callId: string, f: (b: ToolBlock) => ToolBlock): RunView {
  return { ...r, blocks: r.blocks.map((b) => (b.kind === "tool" && b.callId === callId ? f(b) : b)) };
}

/** Folds one agent event into the conversation view. */
export function reduce(turns: Turn[], e: AgentEvent): Turn[] {
  switch (e.type) {
    case "run_started":
      if (turns.some((t) => t.kind === "run" && t.run.runId === e.run_id)) return turns;
      return [...turns, { kind: "run", run: { runId: e.run_id, blocks: [], steps: [] } }];
    case "step_started":
      return turns;
    case "token_delta":
      return updateRun(turns, e.run_id, (r) => {
        const last = r.blocks[r.blocks.length - 1];
        if (last && last.kind === "text" && last.channel === e.channel) {
          return { ...r, blocks: [...r.blocks.slice(0, -1), { ...last, text: last.text + e.text }] };
        }
        return { ...r, blocks: [...r.blocks, { kind: "text", channel: e.channel, text: e.text }] };
      });
    case "tool_call_started":
      return updateRun(turns, e.run_id, (r) => ({
        ...r,
        blocks: [...r.blocks, { kind: "tool", callId: e.call_id, tool: e.tool, args: e.args, risk: e.risk, status: e.needs_approval ? "awaiting" : "running" }],
      }));
    case "tool_call_proposed":
      return updateRun(turns, e.run_id, (r) => updateTool(r, e.call_id, (b) => ({ ...b, status: "awaiting" })));
    case "tool_result":
      return updateRun(turns, e.run_id, (r) => {
        const exists = r.blocks.some((b) => b.kind === "tool" && b.callId === e.call_id);
        const done = { status: (e.ok ? "ok" : "error") as ToolStatus, summary: e.summary, output: e.output, truncated: e.truncated, durationMs: e.duration_ms };
        if (!exists) {
          // Calls rejected before they started (unknown tool, unparseable) still get a card.
          return { ...r, blocks: [...r.blocks, { kind: "tool", callId: e.call_id, tool: e.tool || "?", args: null, risk: "read", ...done }] };
        }
        return updateTool(r, e.call_id, (b) => ({ ...b, ...done }));
      });
    case "step_metrics":
      return updateRun(turns, e.run_id, (r) => ({ ...r, steps: [...r.steps, { step: e.step, ...e.metrics }] }));
    case "run_finished":
      return updateRun(turns, e.run_id, (r) => ({
        ...r,
        status: e.status,
        error: e.error,
        totalTokens: e.total_tokens,
        blocks: r.blocks.map((b) => (b.kind === "tool" && (b.status === "running" || b.status === "awaiting") ? { ...b, status: "error" } : b)),
      }));
  }
}
