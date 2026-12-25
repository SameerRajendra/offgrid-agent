import { useCallback, useEffect, useRef, useState } from "react";
import { Brain, FolderOpen, Mail, RefreshCw, Scissors, Send, Square } from "lucide-react";
import { Button } from "@/components/ui/button";
import { FoldersPanel } from "@/components/FoldersPanel";
import { MailView } from "@/components/MailView";
import { RunTurn } from "@/components/RunTurn";
import { SessionList } from "@/components/SessionList";
import { api, historyToTurns, markDecided, markUndo, reduce, type AllowedRootEntry, type Decision, type SessionInfo, type SessionRow, type Status, type StepMetricsRow, type Turn } from "@/lib/agent";
import { cn } from "@/lib/utils";

function Dot({ ok, label, title }: { ok: boolean; label: string; title?: string }) {
  return (
    <span className="flex items-center gap-1.5" title={title}>
      <span className={cn("size-2 rounded-full", ok ? "bg-emerald-500" : "bg-red-500")} />
      {label}
    </span>
  );
}

function MetricsStrip({ m }: { m?: StepMetricsRow }) {
  if (!m) return null;
  const cached = m.cached_tokens != null && m.prompt_tokens > 0 ? ` · cache ${Math.round((100 * m.cached_tokens) / m.prompt_tokens)}%` : "";
  return (
    <span className="tabular-nums" title={`timings from ${m.timing_source}`}>
      step {m.step} · {m.prompt_tokens.toLocaleString()} ctx tok{cached} · ttft {Math.round(m.ttft_ms)} ms · {m.decode_tps != null ? `${m.decode_tps.toFixed(1)} tok/s` : "—"}
    </span>
  );
}

function CompactedDivider({ t }: { t: Extract<Turn, { kind: "compacted" }> }) {
  return (
    <details className="group my-4">
      <summary className="flex cursor-pointer list-none items-center gap-2 text-[11px] text-neutral-400">
        <span className="h-px flex-1 bg-neutral-200 dark:bg-neutral-800" />
        <Scissors className="size-3" />
        {t.cleared ? `Old tool results removed (${t.summarized}, ~${t.before.toLocaleString()} → ~${t.after.toLocaleString()} tokens)` : t.summarized > 0 ? `Earlier context summarized (${t.summarized} messages, ~${t.before.toLocaleString()} → ~${t.after.toLocaleString()} tokens)` : "Earlier context summarized"}
        <span className="h-px flex-1 bg-neutral-200 dark:bg-neutral-800" />
      </summary>
      <div className="mt-2 whitespace-pre-wrap rounded border border-neutral-200 p-2 text-xs text-neutral-500 dark:border-neutral-800">{t.summary}</div>
    </details>
  );
}

export default function App() {
  const [status, setStatus] = useState<Status | null>(null);
  const [session, setSession] = useState<SessionInfo | null>(null);
  const [sessions, setSessions] = useState<SessionRow[]>([]);
  const [turns, setTurns] = useState<Turn[]>([]);
  const [activeRun, setActiveRun] = useState<string | null>(null);
  const [input, setInput] = useState("");
  const [thinking, setThinking] = useState(false);
  const [foldersOpen, setFoldersOpen] = useState(false);
  const [mailOpen, setMailOpen] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const bottom = useRef<HTMLDivElement>(null);
  const finished = useRef(new Set<string>());

  const refreshStatus = useCallback(() => {
    api.getStatus().then(setStatus).catch((e) => setError(String(e)));
  }, []);

  const refreshSessions = useCallback(() => {
    api.listSessions().then(setSessions).catch(() => {});
  }, []);

  const openSession = useCallback(async (id: string) => {
    try {
      const s = await api.loadSession(id);
      setSession(s.info);
      setTurns(historyToTurns(s.messages, s.tool_calls, s.plans));
      setActiveRun(null);
      setError(null);
    } catch (e) {
      setError(String(e));
    }
  }, []);

  const deleteSession = async (id: string) => {
    if (!window.confirm("Delete this session and its messages? Files the agent changed are not affected.")) return;
    try {
      await api.deleteSession(id);
      if (session?.session_id === id) await newSession();
      refreshSessions();
    } catch (e) {
      setError(String(e));
    }
  };

  const newSession = useCallback(async () => {
    try {
      setSession(await api.startSession());
      setTurns([]);
      setActiveRun(null);
      setError(null);
    } catch (e) {
      setError(String(e));
    }
  }, []);

  useEffect(() => {
    refreshStatus();
    refreshSessions();
    newSession();
  }, [refreshStatus, refreshSessions, newSession]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    api.onEvent((e) => {
      setTurns((t) => reduce(t, e));
      if (e.type === "run_finished") {
        finished.current.add(e.run_id);
        setActiveRun((r) => (r === e.run_id ? null : r));
        refreshSessions();
      }
    }).then((u) => {
      if (disposed) u();
      else unlisten = u;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [refreshSessions]);

  const updateRoots = (next: AllowedRootEntry[]) => {
    setStatus((s) => (s ? { ...s, allowed_roots: next } : s));
  };

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    api.onStatusUpdated(refreshStatus).then((u) => {
      if (disposed) u();
      else {
        unlisten = u;
        refreshStatus();
      }
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [refreshStatus]);

  useEffect(() => {
    bottom.current?.scrollIntoView({ block: "end" });
  }, [turns]);

  const send = async () => {
    const text = input.trim();
    if (!text || !session || activeRun) return;
    setInput("");
    setError(null);
    setTurns((t) => [...t, { kind: "user", id: crypto.randomUUID(), text }]);
    try {
      const profile = thinking && hasThinkProfile ? "think" : (status?.default_profile ?? session.profile);
      const runId = await api.sendMessage(session.session_id, text, profile);
      if (!finished.current.has(runId)) setActiveRun(runId);
    } catch (e) {
      setError(String(e));
    }
  };

  const stop = () => {
    if (activeRun) api.cancelRun(activeRun);
  };

  const decide = (callId: string, d: Decision, args?: unknown) => {
    // No event says that an approved call started, and it may run for minutes.
    setTurns((t) => markDecided(t, callId, "awaiting", "running", args));
    api
      .approveTool(callId, d, args)
      .then((waiting) => {
        if (!waiting) setError("This call was no longer waiting for an answer, so nothing was run.");
      })
      .catch((e) => {
        setTurns((t) => markDecided(t, callId, "running", "awaiting"));
        setError(String(e));
      });
  };

  const undo = (planId: string) => {
    api
      .undoPlan(planId)
      .then((message) => setTurns((t) => markUndo(t, planId, { ok: true, message })))
      .catch((e) => setTurns((t) => markUndo(t, planId, { ok: false, message: String(e) })));
  };

  const toggleAutoApprove = async (on: boolean) => {
    if (!session) return;
    try {
      await api.setAutoApprove(session.session_id, on);
      setSession({ ...session, auto_approve_writes: on });
    } catch (e) {
      setError(String(e));
    }
  };

  const lastRun = [...turns].reverse().find((t) => t.kind === "run");
  const lastMetrics = lastRun?.kind === "run" ? lastRun.run.steps[lastRun.run.steps.length - 1] : undefined;
  const awaiting = turns.some((t) => t.kind === "run" && t.run.blocks.some((b) => b.kind === "tool" && b.status === "awaiting"));
  const hasThinkProfile = status?.profiles.includes("think") ?? false;

  return (
    <div className="flex h-full">
      <SessionList sessions={sessions} current={session?.session_id} busy={!!activeRun} onOpen={(id) => { setMailOpen(false); openSession(id); }} onNew={() => { setMailOpen(false); newSession(); }} onDelete={deleteSession} />
      <div className="flex min-w-0 flex-1 flex-col">
      <header className="flex items-center gap-4 border-b border-neutral-200 px-4 py-2 text-xs text-neutral-500 dark:border-neutral-800">
        <span className="text-sm font-semibold text-neutral-900 dark:text-neutral-100">Offgrid Agent</span>
        {status && (
          <>
            {status.server?.state === "starting" ? (
              <span className="text-neutral-400">{status.model}: loading…</span>
            ) : (
              <Dot
                ok={status.backend_up && status.model_available}
                label={status.model ?? "no model"}
                title={(status.server?.state === "failed" ? status.server.message : status.error) ?? status.backend_url ?? ""}
              />
            )}
            <Dot ok={status.sandbox_ok} label="sandbox" />
            {status.loaded_context != null && status.context_tokens != null && status.loaded_context < status.context_tokens && (
              <Dot
                ok={false}
                label={`context ${Math.round(status.loaded_context / 1024)}K of ${Math.round(status.context_tokens / 1024)}K`}
                title={status.server ? `The running llama-server was started with ${status.loaded_context} tokens of context; the agent is set up for ${status.context_tokens}. Close it and restart the app.` : `LM Studio loaded the model with ${status.loaded_context} tokens of context; the agent is set up for ${status.context_tokens}. Long chats will be compacted often. Reload it in LM Studio with context length ${status.context_tokens}, or run: lms unload ${status.model} && lms load ${status.model} --context-length ${status.context_tokens}`}
              />
            )}
            {status.mcp_connecting && <span className="text-neutral-400">mcp: connecting…</span>}
            {status.mail && (
              <Dot
                ok={!status.mail.error}
                label={`mail: ${status.mail.cached.toLocaleString()} cached`}
                title={[status.mail.summary, status.mail.last_sync && `last sync ${new Date(status.mail.last_sync).toLocaleString()}`, status.mail.error && `error: ${status.mail.error}`].filter(Boolean).join("\n")}
              />
            )}
            {status.index && (
              <Dot
                ok={!status.index.error}
                label={`index: ${status.index.documents.toLocaleString()} documents${status.index.running ? "…" : ""}`}
                title={[
                  `${status.index.events.toLocaleString()} calendar events`,
                  status.index.pending > 0 && `${status.index.pending.toLocaleString()} passages found by words only for now`,
                  status.index.unreadable > 0 && `${status.index.unreadable} documents could not be read (agent index status --failed)`,
                  status.index.last_sync && `last update ${new Date(status.index.last_sync).toLocaleString()}`,
                  status.index.error && `error: ${status.index.error}`,
                ].filter(Boolean).join("\n")}
              />
            )}
            {status.mcp.map((m) => (
              <Dot key={m.name} ok={m.ok} label={m.ok || m.tools.length === 0 ? `mcp: ${m.name}` : `${m.name}: offline`} title={m.ok ? `${m.tools.length} tools` : (m.error ?? "")} />
            ))}
          </>
        )}
        <span className="ml-auto" />
        <MetricsStrip m={lastMetrics} />
        {status?.mail && (
          <Button variant={mailOpen ? "default" : "ghost"} size="sm" className="h-7 gap-1 px-2 text-xs" title="Important mail, and labeling" onClick={() => setMailOpen((v) => !v)}>
            <Mail className="size-3.5" />
            Mail
          </Button>
        )}
        {status?.configured && (
          <Button
            variant={foldersOpen ? "default" : "ghost"}
            size="sm"
            className="h-7 gap-1 px-2 text-xs"
            title="Manage folders the agent's native file tools can access"
            onClick={() => setFoldersOpen((v) => !v)}
          >
            <FolderOpen className="size-3.5" />
            {status.allow_all_folders
              ? "All folders"
              : `${status.allowed_roots?.length ?? 1} folder${(status.allowed_roots?.length ?? 1) === 1 ? "" : "s"}`}
          </Button>
        )}
        <Button variant="ghost" size="icon" className="size-7" title="Refresh status" onClick={refreshStatus}>
          <RefreshCw />
        </Button>
        {session && (
          <label className="flex cursor-pointer select-none items-center gap-1.5" title="Run file edits and organize plans in this session without asking. Shell, python, trash and other dangerous calls still ask.">
            <input type="checkbox" checked={session.auto_approve_writes} onChange={(e) => toggleAutoApprove(e.target.checked)} />
            auto-approve edits
          </label>
        )}
      </header>
      {foldersOpen && status?.configured && (
        <FoldersPanel
          roots={status.allowed_roots ?? []}
          allowAllFolders={status.allow_all_folders}
          mountWindowsDrives={status.mount_windows_drives}
          onChange={updateRoots}
          onClose={() => setFoldersOpen(false)}
        />
      )}

      {mailOpen && awaiting && (
        <button type="button" className="border-b border-amber-300 bg-amber-50 px-4 py-2 text-left text-sm text-amber-900 dark:border-amber-900 dark:bg-amber-950/40 dark:text-amber-200" onClick={() => setMailOpen(false)}>
          The chat is waiting for your approval. Show it
        </button>
      )}
      {mailOpen && <MailView />}
      {/* Hidden, not removed: a running task keeps streaming into it. */}
      <main className={cn("flex-1 overflow-y-auto", mailOpen && "hidden")}>
        <div className="mx-auto max-w-3xl px-4 py-4">
          {status && !status.configured && (
            <div className="rounded-md border border-red-300 bg-red-50 p-3 text-sm text-red-800 dark:border-red-900 dark:bg-red-950/40 dark:text-red-300">{status.error}</div>
          )}
          {turns.length === 0 && status?.configured && (
            <div className="mt-24 text-center text-neutral-400">
              <div className="text-lg text-neutral-600 dark:text-neutral-300">What should I look at?</div>
              <div className="mt-1 text-sm">Workspace: {session?.workspace}</div>
              <button
                className="mt-4 rounded-full border border-neutral-300 px-3 py-1 text-sm hover:bg-neutral-100 dark:border-neutral-700 dark:hover:bg-neutral-800"
                onClick={() => setInput("list the workspace and summarize the README")}
              >
                list the workspace and summarize the README
              </button>
            </div>
          )}
          {turns.map((t) =>
            t.kind === "compacted" ? (
              <CompactedDivider key={t.id} t={t} />
            ) : t.kind === "user" ? (
              <div key={t.id} className="my-3 flex justify-end">
                <div className="max-w-[85%] whitespace-pre-wrap rounded-2xl bg-neutral-200 px-4 py-2 text-[15px] dark:bg-neutral-800">{t.text}</div>
              </div>
            ) : (
              <RunTurn key={t.run.runId} run={t.run} onDecide={decide} onUndo={undo} />
            ),
          )}
          {error && <div className="my-2 text-sm text-red-600">{error}</div>}
          <div ref={bottom} />
        </div>
      </main>

      <footer className={cn("border-t border-neutral-200 p-3 dark:border-neutral-800", mailOpen && "hidden")}>
        <div className="mx-auto flex max-w-3xl items-end gap-2">
          <textarea
            className="max-h-48 min-h-10 flex-1 resize-none rounded-lg border border-neutral-300 bg-white px-3 py-2 text-[15px] outline-none focus:border-neutral-500 dark:border-neutral-700 dark:bg-neutral-900"
            rows={1}
            placeholder={activeRun ? "Running…" : "Ask the agent… (Enter to send, Shift+Enter for a new line)"}
            value={input}
            disabled={!session}
            onChange={(e) => setInput(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !e.shiftKey) {
                e.preventDefault();
                send();
              }
            }}
          />
          {hasThinkProfile && (
            <Button
              variant={thinking ? "default" : "outline"}
              size="icon"
              title={thinking ? "Thinking on (profile: think)" : "Thinking off (profile: fast)"}
              onClick={() => setThinking((v) => !v)}
            >
              <Brain />
            </Button>
          )}
          {activeRun ? (
            <Button variant="destructive" onClick={stop}>
              <Square /> Stop
            </Button>
          ) : (
            <Button onClick={send} disabled={!input.trim() || !session}>
              <Send /> Send
            </Button>
          )}
        </div>
      </footer>
      </div>
    </div>
  );
}
