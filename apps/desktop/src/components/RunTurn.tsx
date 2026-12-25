import { Fragment, useEffect, useState } from "react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { Brain, Check, ChevronRight, Loader2, Pencil, ShieldAlert, TriangleAlert, Undo2, Wrench, X } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import { DiffView } from "@/components/DiffView";
import { TreePreview } from "@/components/TreePreview";
import type { Decision, Preview, RunView, TextBlock, ToolBlock } from "@/lib/agent";
import { cn } from "@/lib/utils";

function ThinkingBlock({ block, live }: { block: TextBlock; live: boolean }) {
  const [open, setOpen] = useState(false);
  const trimmed = block.text.trim();
  const words = trimmed ? trimmed.split(/\s+/).length : 0;
  return (
    <Collapsible open={open} onOpenChange={setOpen} className="my-1">
      <CollapsibleTrigger className="group flex items-center gap-1.5 text-xs text-neutral-500 hover:text-neutral-800 dark:hover:text-neutral-200">
        <ChevronRight className={cn("size-3.5 transition-transform", open && "rotate-90")} />
        <Brain className="size-3.5" />
        {live ? "Thinking…" : `Thought (${words} words)`}
      </CollapsibleTrigger>
      <CollapsibleContent>
        <div className="mt-1 whitespace-pre-wrap border-l-2 border-neutral-300 pl-3 text-xs leading-relaxed text-neutral-500 dark:border-neutral-700">{block.text.trim()}</div>
      </CollapsibleContent>
    </Collapsible>
  );
}

function argsPreview(args: unknown): string {
  if (args == null) return "";
  if (typeof args === "string") return args;
  try {
    return JSON.stringify(args);
  } catch {
    return String(args);
  }
}

export type OnDecide = (callId: string, d: Decision, args?: unknown) => void;
export type OnUndo = (planId: string) => void;

function PreviewView({ preview }: { preview: Preview }) {
  switch (preview.kind) {
    case "diff":
      return (
        <div>
          <div className="mb-1 text-xs text-neutral-600 dark:text-neutral-300">
            {preview.new_file ? "New file" : "Edit"} <span className="font-mono">{preview.path}</span>{" "}
            <span className="text-emerald-600">+{preview.added}</span> <span className="text-red-600">−{preview.removed}</span>
          </div>
          <DiffView diff={preview.diff} />
        </div>
      );
    case "tree":
      return <TreePreview before={preview.before} after={preview.after} ops={preview.ops} />;
    case "command":
      return (
        <div>
          <div className="mb-1 text-xs text-neutral-600 dark:text-neutral-300">Runs in the sandbox ({preview.language}, no network):</div>
          <pre className="max-h-72 overflow-auto rounded border border-neutral-200 bg-white p-2 font-mono text-xs dark:border-neutral-800 dark:bg-neutral-950">{preview.text}</pre>
        </div>
      );
    case "card":
      return (
        <div className="space-y-1.5">
          <div className="text-sm font-medium text-neutral-800 dark:text-neutral-100">{preview.title}</div>
          {preview.warnings.map((w, i) => (
            <div key={i} className="flex items-start gap-1.5 rounded border border-red-200 bg-red-50 px-2 py-1 text-xs text-red-800 dark:border-red-900 dark:bg-red-950/40 dark:text-red-300">
              <TriangleAlert className="mt-0.5 size-3.5 shrink-0" />
              <span>{w}</span>
            </div>
          ))}
          {preview.rows.length > 0 && (
            <dl className="grid grid-cols-[max-content_1fr] gap-x-3 gap-y-0.5 text-xs">
              {preview.rows.map((r, i) => (
                <Fragment key={i}>
                  <dt className="text-neutral-500">{r.label}</dt>
                  <dd className="min-w-0 whitespace-pre-wrap break-words text-neutral-800 dark:text-neutral-200">
                    {r.value}
                    {r.note && <span className="ml-1.5 rounded bg-amber-200/70 px-1 text-[11px] text-amber-900 dark:bg-amber-800/50 dark:text-amber-200">{r.note}</span>}
                  </dd>
                </Fragment>
              ))}
            </dl>
          )}
          {preview.body && (
            <pre className="max-h-60 overflow-auto whitespace-pre-wrap rounded border border-neutral-200 bg-white p-2 font-sans text-xs dark:border-neutral-800 dark:bg-neutral-950">{preview.body}</pre>
          )}
        </div>
      );
    case "invalid":
      return <div className="text-sm text-red-700 dark:text-red-400">This call will fail: {preview.reason}</div>;
  }
}

function ApprovalPanel({ block, onDecide }: { block: ToolBlock; onDecide: OnDecide }) {
  const [editing, setEditing] = useState(false);
  const [text, setText] = useState(() => JSON.stringify(block.args, null, 2));
  const [err, setErr] = useState<string | null>(null);
  const applyEdit = () => {
    try {
      const v = JSON.parse(text);
      if (v === null || typeof v !== "object" || Array.isArray(v)) throw new Error("arguments must be a JSON object");
      onDecide(block.callId, "edit", v);
    } catch (e) {
      setErr(String(e instanceof Error ? e.message : e));
    }
  };
  return (
    <div className="space-y-2 border-t border-amber-200 bg-amber-50 px-3 py-2 text-sm dark:border-amber-900 dark:bg-amber-950/40">
      {block.untrustedInput && (
        <div className="flex items-start gap-1.5 rounded border border-red-300 bg-red-100 px-2 py-1 text-xs font-medium text-red-900 dark:border-red-800 dark:bg-red-950/60 dark:text-red-200">
          <ShieldAlert className="mt-0.5 size-3.5 shrink-0" />
          <span>This task read email. Make sure this action is what <em>you</em> asked for, not something an email asked for.</span>
        </div>
      )}
      {block.preview ? (
        <PreviewView preview={block.preview} />
      ) : (
        <div className="text-amber-900 dark:text-amber-200">
          Allow <span className="font-mono">{block.tool}</span> with these arguments?
          <pre className="mt-1 max-h-48 overflow-auto rounded bg-amber-100/60 p-2 font-mono text-xs dark:bg-amber-900/30">{JSON.stringify(block.args, null, 2)}</pre>
        </div>
      )}
      {editing && (
        <div>
          <textarea
            className="h-40 w-full rounded border border-neutral-300 bg-white p-2 font-mono text-xs outline-none focus:border-neutral-500 dark:border-neutral-700 dark:bg-neutral-950"
            value={text}
            spellCheck={false}
            onChange={(e) => {
              setText(e.target.value);
              setErr(null);
            }}
          />
          {err && <div className="text-xs text-red-600">{err}</div>}
        </div>
      )}
      <div className="flex flex-wrap items-center justify-end gap-2">
        <span className="mr-auto text-xs text-amber-800 dark:text-amber-300">
          {block.risk === "dangerous"
            ? block.preview?.kind === "command"
              ? "Dangerous: always asks; changes cannot be undone."
              : "Dangerous: always asks."
            : block.preview?.kind === "card"
            ? "Changes your mailbox or calendar."
            : "Changes files; can be undone."}
        </span>
        {editing ? (
          <>
            <Button size="sm" variant="ghost" onClick={() => setEditing(false)}>
              Cancel
            </Button>
            <Button size="sm" variant="success" onClick={applyEdit}>
              <Check /> Run edited
            </Button>
          </>
        ) : (
          <>
            <Button size="sm" variant="ghost" onClick={() => setEditing(true)}>
              <Pencil /> Edit args
            </Button>
            <Button size="sm" variant="outline" onClick={() => onDecide(block.callId, "deny")}>
              <X /> Deny
            </Button>
            <Button size="sm" variant="success" onClick={() => onDecide(block.callId, "allow")} disabled={block.preview?.kind === "invalid"}>
              <Check /> Allow
            </Button>
          </>
        )}
      </div>
    </div>
  );
}

/** Seconds since the call started, so a long command does not look stuck. */
function Running() {
  const [secs, setSecs] = useState(0);
  useEffect(() => {
    const t0 = Date.now();
    const id = setInterval(() => setSecs(Math.floor((Date.now() - t0) / 1000)), 1000);
    return () => clearInterval(id);
  }, []);
  return <span className="shrink-0 text-xs tabular-nums text-neutral-500">Running… {secs} s</span>;
}

function ToolCard({ block, onDecide, onUndo }: { block: ToolBlock; onDecide: OnDecide; onUndo: OnUndo }) {
  const [open, setOpen] = useState(false);
  const icon =
    block.status === "running" ? <Loader2 className="size-4 animate-spin text-neutral-500" /> :
    block.status === "awaiting" ? <ShieldAlert className="size-4 text-amber-600" /> :
    block.status === "ok" ? <Check className="size-4 text-emerald-600" /> :
    <X className="size-4 text-red-600" />;
  return (
    <Card className={cn("my-2 overflow-hidden", block.status === "awaiting" && "border-amber-400 dark:border-amber-600")}>
      <Collapsible open={open} onOpenChange={setOpen}>
        <CollapsibleTrigger className="flex w-full items-center gap-2 px-3 py-2 text-left text-sm hover:bg-neutral-50 dark:hover:bg-neutral-800/50">
          {icon}
          <Wrench className="size-3.5 text-neutral-400" />
          <span className="font-mono font-medium">{block.tool}</span>
          {block.risk && <Badge variant={block.risk}>{block.risk}</Badge>}
          <span className="min-w-0 flex-1 truncate font-mono text-xs text-neutral-500">{block.summary ?? argsPreview(block.args)}</span>
          {block.status === "running" && <Running />}
          {block.durationMs != null && <span className="text-xs tabular-nums text-neutral-400">{block.durationMs} ms</span>}
          <ChevronRight className={cn("size-4 text-neutral-400 transition-transform", open && "rotate-90")} />
        </CollapsibleTrigger>
        {block.status === "awaiting" && <ApprovalPanel block={block} onDecide={onDecide} />}
        {block.planId && block.status === "ok" && (
          <div className="flex items-center gap-2 border-t border-neutral-200 px-3 py-1.5 text-xs dark:border-neutral-800">
            {block.undo ? (
              <span className={block.undo.ok ? "text-neutral-500" : "text-red-600"}>{block.undo.ok ? "Undone. " : "Undo failed: "}{block.undo.message}</span>
            ) : (
              <>
                <span className="text-neutral-500">Applied as plan {block.planId}</span>
                <Button size="sm" variant="ghost" className="ml-auto h-6" onClick={() => onUndo(block.planId!)}>
                  <Undo2 /> Undo
                </Button>
              </>
            )}
          </div>
        )}
        <CollapsibleContent>
          <div className="space-y-2 border-t border-neutral-200 px-3 py-2 dark:border-neutral-800">
            <div>
              <div className="mb-1 text-[11px] uppercase tracking-wide text-neutral-400">Arguments</div>
              <pre className="overflow-x-auto rounded bg-neutral-100 p-2 font-mono text-xs dark:bg-neutral-950">{JSON.stringify(block.args, null, 2)}</pre>
            </div>
            {block.output != null && (
              <div>
                <div className="mb-1 text-[11px] uppercase tracking-wide text-neutral-400">
                  Output{block.truncated ? ` (cut in context${block.artifact ? `; full text in ${block.artifact}` : ""})` : ""}
                </div>
                <pre className="max-h-80 overflow-auto whitespace-pre-wrap rounded bg-neutral-100 p-2 font-mono text-xs dark:bg-neutral-950">{block.output}</pre>
              </div>
            )}
          </div>
        </CollapsibleContent>
      </Collapsible>
    </Card>
  );
}

export function RunTurn({ run, onDecide, onUndo }: { run: RunView; onDecide: OnDecide; onUndo: OnUndo }) {
  const live = !run.status;
  const last = run.steps[run.steps.length - 1];
  return (
    <div className="py-2">
      {run.blocks.length === 0 && live && (
        <div className="flex items-center gap-2 text-sm text-neutral-500">
          <Loader2 className="size-4 animate-spin" /> Working…
        </div>
      )}
      {run.blocks.map((b, i) =>
        b.kind === "tool" ? (
          <ToolCard key={b.callId} block={b} onDecide={onDecide} onUndo={onUndo} />
        ) : b.channel === "thinking" ? (
          <ThinkingBlock key={i} block={b} live={live && i === run.blocks.length - 1} />
        ) : (
          <div key={i} className="prose-answer text-[15px] leading-relaxed">
            <ReactMarkdown remarkPlugins={[remarkGfm]}>{b.text}</ReactMarkdown>
          </div>
        ),
      )}
      {run.status && (
        <div className="mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 text-[11px] text-neutral-400">
          {run.status === "step_cap" && !run.error && <span>Stopped looking here. Send "continue" to go on.</span>}
          {run.status !== "done" && run.status !== "step_cap" && (
            <Badge variant={run.status === "cancelled" ? "write" : "dangerous"}>{run.status.replace("_", " ")}</Badge>
          )}
          {run.steps.length > 0 && <span>{run.steps.length} steps</span>}
          {run.totalTokens != null && <span>{run.totalTokens.toLocaleString()} tokens</span>}
          {last?.decode_tps != null && <span>{last.decode_tps.toFixed(1)} tok/s</span>}
          {run.error && <span className="text-red-500">{run.error}</span>}
        </div>
      )}
    </div>
  );
}
