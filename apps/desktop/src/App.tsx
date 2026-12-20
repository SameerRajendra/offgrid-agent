import { useCallback, useEffect, useRef, useState } from "react";
import { Brain, Plus, RefreshCw, Send, Square } from "lucide-react";
import { Button } from "@/components/ui/button";
import { RunTurn } from "@/components/RunTurn";
import { api, reduce, type SessionInfo, type Status, type StepMetricsRow, type Turn } from "@/lib/agent";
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

export default function App() {
  const [status, setStatus] = useState<Status | null>(null);
  const [session, setSession] = useState<SessionInfo | null>(null);
  const [turns, setTurns] = useState<Turn[]>([]);
  const [activeRun, setActiveRun] = useState<string | null>(null);
  const [input, setInput] = useState("");
  const [thinking, setThinking] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const bottom = useRef<HTMLDivElement>(null);
  const finished = useRef(new Set<string>());

  const refreshStatus = useCallback(() => {
    api.getStatus().then(setStatus).catch((e) => setError(String(e)));
  }, []);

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
    newSession();
  }, [refreshStatus, newSession]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    api.onEvent((e) => {
      setTurns((t) => reduce(t, e));
      if (e.type === "run_finished") {
        finished.current.add(e.run_id);
        setActiveRun((r) => (r === e.run_id ? null : r));
      }
    }).then((u) => {
      if (disposed) u();
      else unlisten = u;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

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
      const runId = await api.sendMessage(session.session_id, text, thinking ? "think" : "fast");
      if (!finished.current.has(runId)) setActiveRun(runId);
    } catch (e) {
      setError(String(e));
    }
  };

  const stop = () => {
    if (activeRun) api.cancelRun(activeRun);
  };

  const decide = (callId: string, d: "allow" | "deny") => {
    api.approveTool(callId, d).catch((e) => setError(String(e)));
  };

  const lastRun = [...turns].reverse().find((t) => t.kind === "run");
  const lastMetrics = lastRun?.kind === "run" ? lastRun.run.steps[lastRun.run.steps.length - 1] : undefined;
  const hasThinkProfile = status?.profiles.includes("think") ?? false;

  return (
    <div className="flex h-full flex-col">
      <header className="flex items-center gap-4 border-b border-neutral-200 px-4 py-2 text-xs text-neutral-500 dark:border-neutral-800">
        <span className="text-sm font-semibold text-neutral-900 dark:text-neutral-100">Local Agent</span>
        {status && (
          <>
            <Dot ok={status.backend_up && status.model_available} label={status.model ?? "no model"} title={status.error ?? status.backend_url ?? ""} />
            <Dot ok={status.sandbox_ok} label="sandbox" />
          </>
        )}
        <span className="ml-auto" />
        <MetricsStrip m={lastMetrics} />
        <Button variant="ghost" size="icon" className="size-7" title="Refresh status" onClick={refreshStatus}>
          <RefreshCw />
        </Button>
        <Button variant="outline" size="sm" onClick={newSession} disabled={!!activeRun}>
          <Plus /> New session
        </Button>
      </header>

      <main className="flex-1 overflow-y-auto">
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
            t.kind === "user" ? (
              <div key={t.id} className="my-3 flex justify-end">
                <div className="max-w-[85%] whitespace-pre-wrap rounded-2xl bg-neutral-200 px-4 py-2 text-[15px] dark:bg-neutral-800">{t.text}</div>
              </div>
            ) : (
              <RunTurn key={t.run.runId} run={t.run} onDecide={decide} />
            ),
          )}
          {error && <div className="my-2 text-sm text-red-600">{error}</div>}
          <div ref={bottom} />
        </div>
      </main>

      <footer className="border-t border-neutral-200 p-3 dark:border-neutral-800">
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
  );
}
