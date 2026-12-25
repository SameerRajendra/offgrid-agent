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

/** What the user sees before approving a call (tools::Preview). */
export type Preview =
  | { kind: "diff"; path: string; diff: string; new_file: boolean; added: number; removed: number }
  | { kind: "tree"; before: string; after: string; ops: string[] }
  | { kind: "command"; language: string; text: string }
  | { kind: "card"; title: string; rows: CardRow[]; body: string | null; warnings: string[] }
  | { kind: "invalid"; reason: string };

/** One labelled line of a card preview (mail, calendar, MCP actions). */
export interface CardRow {
  label: string;
  value: string;
  note: string | null;
}

export type AgentEvent =
  | { type: "run_started"; run_id: string; session_id: string }
  | { type: "step_started"; run_id: string; step: number }
  | { type: "token_delta"; run_id: string; channel: Channel; text: string }
  | { type: "tool_call_started"; run_id: string; call_id: string; tool: string; args: unknown; risk: RiskTier; needs_approval: boolean }
  | { type: "tool_call_proposed"; run_id: string; call_id: string; tool: string; args: unknown; risk: RiskTier; preview: Preview | null; untrusted_input?: boolean }
  | { type: "tool_result"; run_id: string; call_id: string; tool: string; ok: boolean; summary: string; output: string; truncated: boolean; artifact: string | null; plan_id: string | null; duration_ms: number }
  | { type: "context_compacted"; run_id: string; summarized_messages: number; tokens_before: number; tokens_after: number; summary: string; ms: number }
  | { type: "tool_results_cleared"; run_id: string; results: number; tokens_before: number; tokens_after: number }
  | { type: "step_metrics"; run_id: string; step: number; metrics: StepMetrics }
  | { type: "run_finished"; run_id: string; status: RunStatus; steps: number; total_tokens: number; error: string | null };

export interface SessionInfo {
  session_id: string;
  profile: string;
  model: string;
  backend: string;
  workspace: string;
  auto_approve_writes: boolean;
}

export interface SessionRow {
  id: string;
  title: string;
  profile: string;
  created_at: string;
  updated_at: string;
  auto_approve_writes: boolean;
  message_count: number;
}

export interface StoredToolCall {
  id: string;
  name: string;
  args: unknown;
}
export interface ChatMessage {
  role: "system" | "user" | "assistant" | "tool";
  content?: string | null;
  tool_calls?: StoredToolCall[];
  tool_call_id?: string | null;
}
export interface ToolCallRow {
  run_id: string;
  call_id: string;
  session_id: string;
  step: number;
  tool: string;
  args: unknown;
  risk: RiskTier | null;
  decision: string;
  ok: boolean;
  summary: string;
  artifact: string | null;
  plan_id: string | null;
  duration_ms: number;
  ts: string;
}

export interface PlanRow {
  id: string;
  kind: string;
  session_id: string | null;
  run_id: string | null;
  call_id: string | null;
  summary: string;
  status: string;
  created_at: string;
  undone_at: string | null;
}

export interface LoadedSession {
  info: SessionInfo;
  title: string;
  messages: ChatMessage[];
  tool_calls?: ToolCallRow[];
  plans?: PlanRow[];
}

export interface McpServerStatus {
  name: string;
  ok: boolean;
  tools: string[];
  error: string | null;
}

/** The document and calendar index behind knowledge_search. */
export interface IndexStatus {
  documents: number;
  events: number;
  /** Passages found by words only until they are embedded. */
  pending: number;
  unreadable: number;
  running: boolean;
  last_sync: string | null;
  error: string | null;
}

export interface MailStatus {
  cached: number;
  last_sync: string | null;
  error: string | null;
  summary: string | null;
}

export interface TriagedMail {
  message_id: string;
  folder_path: string;
  author: string;
  subject: string;
  date: string;
  snippet: string;
  read: boolean;
  flagged: boolean;
  rule: { verdict: "high" | "low" | ""; reason: string; important: boolean } | null;
  model: { importance: "high" | "normal" | "low"; reason: string; action_needed: boolean; deadline: string | null } | null;
  label: boolean | null;
}

export interface TriageStatus {
  running: boolean;
  pending: number;
  error: string | null;
}

export interface MailDigest {
  important: TriagedMail[];
  total: number;
  /** Not judged by the model yet. */
  unsorted: number;
  triage: TriageStatus;
}

export interface MailWeek {
  /** YYYY-MM-DD */
  monday: string;
  messages: TriagedMail[];
}

export interface Score {
  picked_right: number;
  picked_wrong: number;
  missed: number;
  precision: number | null;
  recall: number | null;
  f1: number | null;
}

export interface WeekScore {
  week: string;
  messages: number;
  labeled: number;
  important: number;
  unjudged: number;
  rules: Score;
  full: Score;
  missed: TriagedMail[];
  wrong: TriagedMail[];
}

export interface AllowedRootEntry {
  path: string;
  source: "config" | "user";
  is_workspace: boolean;
  exists: boolean;
  sandbox_mount?: string | null;
  sandbox_readonly?: boolean;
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
  mcp: McpServerStatus[];
  mcp_connecting?: boolean;
  /** Background mail sync; null until it first runs. */
  mail?: MailStatus | null;
  /** Null when the index is off. */
  index?: IndexStatus | null;
  loaded_context?: number | null;
  context_tokens?: number;
  /** The llama-server the app runs itself; null with LM Studio. */
  server?: { state: "stopped" | "starting" | "ready" } | { state: "failed"; message: string } | null;
  allowed_roots?: AllowedRootEntry[];
  allow_all_folders?: boolean;
  mount_windows_drives?: boolean;
}

export const api = {
  startSession: (profile?: string) => invoke<SessionInfo>("start_session", { profile }),
  sendMessage: (sessionId: string, text: string, profile?: string) => invoke<string>("send_message", { sessionId, text, profile }),
  approveTool: (callId: string, decision: Decision, args?: unknown) => invoke<boolean>("approve_tool", { callId, decision, args }),
  listSessions: (limit = 100) => invoke<SessionRow[]>("list_sessions", { limit }),
  loadSession: (sessionId: string) => invoke<LoadedSession>("load_session", { sessionId }),
  deleteSession: (sessionId: string) => invoke<boolean>("delete_session", { sessionId }),
  setAutoApprove: (sessionId: string, on: boolean) => invoke<void>("set_auto_approve", { sessionId, on }),
  undoPlan: (planId: string) => invoke<string>("undo_plan", { planId }),
  cancelRun: (runId: string) => invoke<boolean>("cancel_run", { runId }),
  getStatus: () => invoke<Status>("get_status"),
  listAllowedRoots: () => invoke<AllowedRootEntry[]>("list_allowed_roots"),
  addAllowedRoot: (path: string) => invoke<AllowedRootEntry[]>("add_allowed_root", { path }),
  removeAllowedRoot: (path: string) => invoke<AllowedRootEntry[]>("remove_allowed_root", { path }),
  setSandboxMount: (path: string, mode: "off" | "ro" | "rw") => invoke<AllowedRootEntry[]>("set_sandbox_mount", { path, mode }),
  pickFolder: () => invoke<string | null>("pick_folder"),
  mailDigest: (days: number) => invoke<MailDigest>("mail_digest", { days }),
  runTriage: () => invoke<void>("run_triage"),
  mailWeek: (day: string) => invoke<MailWeek>("mail_week", { day }),
  labelMail: (items: { folder_path: string; message_id: string }[], important: boolean | null) => invoke<void>("label_mail", { items, important }),
  scoreWeek: (day: string) => invoke<WeekScore>("score_week", { day }),
  openMail: (folderPath: string, messageId: string) => invoke<void>("open_mail", { folderPath, messageId }),
  onTriageUpdated: (cb: () => void): Promise<UnlistenFn> => listen("triage-updated", () => cb()),
  onEvent: (cb: (e: AgentEvent) => void): Promise<UnlistenFn> => listen<AgentEvent>("agent-event", (e) => cb(e.payload)),
  onStatusUpdated: (cb: () => void): Promise<UnlistenFn> => listen("status-updated", () => cb()),
};

export type Decision = "allow" | "deny" | "edit";

// ---------------------------------------------------------------- view model

export type ToolStatus = "running" | "awaiting" | "ok" | "error";

export interface ToolBlock {
  kind: "tool";
  callId: string;
  tool: string;
  args: unknown;
  risk: RiskTier | null; // null when unknown (loaded from history)
  status: ToolStatus;
  summary?: string;
  output?: string;
  truncated?: boolean;
  durationMs?: number;
  preview?: Preview | null;
  /** The run read email (or other outside content) before this Dangerous call. */
  untrustedInput?: boolean;
  artifact?: string | null;
  planId?: string | null;
  /** Set after Undo: what was reverted, or why it could not be. */
  undo?: { ok: boolean; message: string };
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

export type Turn =
  | { kind: "user"; id: string; text: string }
  | { kind: "run"; run: RunView }
  | { kind: "compacted"; id: string; summarized: number; before: number; after: number; summary: string; cleared?: boolean };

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
        blocks: [...r.blocks, { kind: "tool", callId: e.call_id, tool: e.tool, args: e.args, risk: e.risk, status: "running" }],
      }));
    case "tool_call_proposed":
      return updateRun(turns, e.run_id, (r) => updateTool(r, e.call_id, (b) => ({ ...b, status: "awaiting", preview: e.preview, untrustedInput: e.untrusted_input ?? false })));
    case "tool_results_cleared":
    case "context_compacted": {
      // The divider goes before the run that triggered it.
      const i = turns.findIndex((t) => t.kind === "run" && t.run.runId === e.run_id);
      const cleared = e.type === "tool_results_cleared";
      const divider: Turn = {
        kind: "compacted",
        id: `${e.run_id}-c${turns.length}`,
        summarized: cleared ? e.results : e.summarized_messages,
        before: e.tokens_before,
        after: e.tokens_after,
        summary: cleared ? "Long results of earlier tool calls were removed to make room. The questions, answers, tool calls and notes stay, and the agent can call a tool again when it needs a result." : e.summary,
        cleared,
      };
      if (i < 0) return [...turns, divider];
      return [...turns.slice(0, i), divider, ...turns.slice(i)];
    }
    case "tool_result":
      return updateRun(turns, e.run_id, (r) => {
        const exists = r.blocks.some((b) => b.kind === "tool" && b.callId === e.call_id);
        const done = {
          status: (e.ok ? "ok" : "error") as ToolStatus,
          summary: e.summary,
          output: e.output,
          truncated: e.truncated,
          durationMs: e.duration_ms,
          artifact: e.artifact,
          planId: e.plan_id,
        };
        if (!exists) {
          // Calls rejected before they started (unknown tool, unparseable) still get a card.
          return { ...r, blocks: [...r.blocks, { kind: "tool", callId: e.call_id, tool: e.tool || "?", args: null, risk: null, ...done }] };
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

/** Moves a call's card between waiting for the user and running (only from `from`, so a result that came first stays). */
export function markDecided(turns: Turn[], callId: string, from: ToolStatus, to: ToolStatus, args?: unknown): Turn[] {
  return turns.map((t) =>
    t.kind === "run" ? { kind: "run", run: updateTool(t.run, callId, (b) => (b.status === from ? { ...b, status: to, args: args ?? b.args } : b)) } : t,
  );
}

/** Marks a tool card's plan as undone (or the undo as failed). */
export function markUndo(turns: Turn[], planId: string, undo: { ok: boolean; message: string }): Turn[] {
  return turns.map((t) =>
    t.kind !== "run" ? t : { ...t, run: { ...t.run, blocks: t.run.blocks.map((b) => (b.kind === "tool" && b.planId === planId ? { ...b, undo } : b)) } },
  );
}

const SUMMARY_RE = /^<conversation_summary>([\s\S]*?)<\/conversation_summary>\s*([\s\S]*)$/;
const WRAP_RE = /^<tool_output\b([^>]*)>\n?([\s\S]*?)\n?<\/tool_output>$/;

/** Rebuilds the conversation view from a stored session's messages and metadata. */
export function historyToTurns(messages: ChatMessage[], toolCalls: ToolCallRow[] = [], plans: PlanRow[] = []): Turn[] {
  const byCallId = new Map<string, ToolCallRow[]>();
  for (const tc of toolCalls) {
    const q = byCallId.get(tc.call_id);
    if (q) q.push(tc);
    else byCallId.set(tc.call_id, [tc]);
  }
  const planById = new Map<string, PlanRow>();
  for (const p of plans) planById.set(p.id, p);

  const turns: Turn[] = [];
  let run: RunView | null = null;
  const flush = () => {
    if (run) turns.push({ kind: "run", run: { ...run, status: "done" } });
    run = null;
  };
  messages.forEach((m, i) => {
    if (m.role === "system") return;
    if (m.role === "user") {
      flush();
      const text = m.content ?? "";
      const sm = SUMMARY_RE.exec(text.trim());
      if (sm) {
        turns.push({ kind: "compacted", id: `h${i}c`, summarized: 0, before: 0, after: 0, summary: sm[1].trim() });
        if (sm[2].trim()) turns.push({ kind: "user", id: `h${i}`, text: sm[2].trim() });
      } else {
        turns.push({ kind: "user", id: `h${i}`, text });
      }
      return;
    }
    if (!run) run = { runId: `h${i}`, blocks: [], steps: [] };
    const r: RunView = run;
    if (m.role === "assistant") {
      if (m.content?.trim()) r.blocks.push({ kind: "text", channel: "answer", text: m.content });
      for (const c of m.tool_calls ?? []) {
        const meta = byCallId.get(c.id)?.shift();
        const plan = meta?.plan_id ? planById.get(meta.plan_id) : undefined;
        r.blocks.push({
          kind: "tool",
          callId: c.id,
          tool: c.name,
          args: meta ? meta.args : c.args,
          risk: meta?.risk ?? null,
          status: meta ? (meta.ok ? "ok" : "error") : "ok",
          summary: meta?.summary,
          durationMs: meta?.duration_ms,
          artifact: meta?.artifact ?? null,
          truncated: meta ? meta.artifact != null : false,
          planId: meta?.plan_id ?? null,
          undo: plan?.status === "undone" ? { ok: true, message: plan.summary } : undefined,
        });
      }
    } else if (m.role === "tool") {
      const w = WRAP_RE.exec((m.content ?? "").trim());
      const ok = w ? !/ok="false"/.test(w[1]) : true;
      const output = w ? w[2] : (m.content ?? "");
      const b = [...r.blocks].reverse().find((x): x is ToolBlock => x.kind === "tool" && x.callId === m.tool_call_id);
      if (b) {
        if (b.summary === undefined) {
          b.status = ok ? "ok" : "error";
          b.summary = output.split("\n").find((l) => l.trim())?.slice(0, 120);
        }
        b.output = output;
      }
    }
  });
  flush();
  return turns;
}
