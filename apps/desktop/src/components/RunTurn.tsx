import { useState } from "react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { Brain, Check, ChevronRight, Loader2, ShieldAlert, Wrench, X } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import type { RunView, TextBlock, ToolBlock } from "@/lib/agent";
import { cn } from "@/lib/utils";

function ThinkingBlock({ block, live }: { block: TextBlock; live: boolean }) {
  const [open, setOpen] = useState(false);
  const words = block.text.trim().split(/\s+/).length;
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

function ToolCard({ block, onDecide }: { block: ToolBlock; onDecide: (callId: string, d: "allow" | "deny") => void }) {
  const [open, setOpen] = useState(false);
  const icon =
    block.status === "running" ? <Loader2 className="size-4 animate-spin text-neutral-500" /> :
    block.status === "awaiting" ? <ShieldAlert className="size-4 text-amber-600" /> :
    block.status === "ok" ? <Check className="size-4 text-emerald-600" /> :
    <X className="size-4 text-red-600" />;
  const command = block.tool === "shell" && block.args && typeof block.args === "object" ? (block.args as { command?: string }).command : undefined;
  return (
    <Card className={cn("my-2 overflow-hidden", block.status === "awaiting" && "border-amber-400 dark:border-amber-600")}>
      <Collapsible open={open} onOpenChange={setOpen}>
        <CollapsibleTrigger className="flex w-full items-center gap-2 px-3 py-2 text-left text-sm hover:bg-neutral-50 dark:hover:bg-neutral-800/50">
          {icon}
          <Wrench className="size-3.5 text-neutral-400" />
          <span className="font-mono font-medium">{block.tool}</span>
          <Badge variant={block.risk}>{block.risk}</Badge>
          <span className="min-w-0 flex-1 truncate font-mono text-xs text-neutral-500">{block.summary ?? argsPreview(block.args)}</span>
          {block.durationMs != null && <span className="text-xs tabular-nums text-neutral-400">{block.durationMs} ms</span>}
          <ChevronRight className={cn("size-4 text-neutral-400 transition-transform", open && "rotate-90")} />
        </CollapsibleTrigger>
        {block.status === "awaiting" && (
          <div className="flex flex-wrap items-center gap-2 border-t border-amber-200 bg-amber-50 px-3 py-2 text-sm dark:border-amber-900 dark:bg-amber-950/40">
            <span className="flex-1 text-amber-900 dark:text-amber-200">
              {command ? (
                <>Run in sandbox: <code className="rounded bg-amber-100 px-1 font-mono dark:bg-amber-900/60">{command}</code></>
              ) : (
                <>Allow <span className="font-mono">{block.tool}</span> with these arguments?</>
              )}
            </span>
            <Button size="sm" variant="success" onClick={() => onDecide(block.callId, "allow")}>
              <Check /> Allow
            </Button>
            <Button size="sm" variant="outline" onClick={() => onDecide(block.callId, "deny")}>
              <X /> Deny
            </Button>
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
                <div className="mb-1 text-[11px] uppercase tracking-wide text-neutral-400">Output{block.truncated ? " (truncated in context)" : ""}</div>
                <pre className="max-h-80 overflow-auto whitespace-pre-wrap rounded bg-neutral-100 p-2 font-mono text-xs dark:bg-neutral-950">{block.output}</pre>
              </div>
            )}
          </div>
        </CollapsibleContent>
      </Collapsible>
    </Card>
  );
}

export function RunTurn({ run, onDecide }: { run: RunView; onDecide: (callId: string, d: "allow" | "deny") => void }) {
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
          <ToolCard key={b.callId} block={b} onDecide={onDecide} />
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
          {run.status !== "done" && (
            <Badge variant={run.status === "cancelled" ? "write" : "dangerous"}>{run.status.replace("_", " ")}</Badge>
          )}
          <span>{run.steps.length} steps</span>
          {run.totalTokens != null && <span>{run.totalTokens.toLocaleString()} tokens</span>}
          {last?.decode_tps != null && <span>{last.decode_tps.toFixed(1)} tok/s</span>}
          {run.error && <span className="text-red-500">{run.error}</span>}
        </div>
      )}
    </div>
  );
}
