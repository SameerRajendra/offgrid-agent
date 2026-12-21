import { MessageSquare, Plus, Trash2 } from "lucide-react";
import { Button } from "@/components/ui/button";
import type { SessionRow } from "@/lib/agent";
import { cn } from "@/lib/utils";

function ago(iso: string): string {
  const s = (Date.now() - new Date(iso).getTime()) / 1000;
  if (s < 60) return "just now";
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  if (s < 86400) return `${Math.floor(s / 3600)} h ago`;
  return new Date(iso).toLocaleDateString();
}

export function SessionList({
  sessions,
  current,
  busy,
  onOpen,
  onNew,
  onDelete,
}: {
  sessions: SessionRow[];
  current?: string;
  busy: boolean;
  onOpen: (id: string) => void;
  onNew: () => void;
  onDelete: (id: string) => void;
}) {
  return (
    <aside className="flex w-60 shrink-0 flex-col border-r border-neutral-200 bg-neutral-50 dark:border-neutral-800 dark:bg-neutral-900/40">
      <div className="p-2">
        <Button variant="outline" size="sm" className="w-full justify-start" onClick={onNew} disabled={busy}>
          <Plus /> New session
        </Button>
      </div>
      <nav className="flex-1 overflow-y-auto px-2 pb-2">
        {sessions.length === 0 && <div className="px-2 py-4 text-xs text-neutral-400">No saved sessions yet.</div>}
        {sessions.map((s) => (
          <div
            key={s.id}
            className={cn(
              "group flex items-start gap-1 rounded-md px-1 py-0.5 text-sm hover:bg-neutral-200/70 dark:hover:bg-neutral-800",
              s.id === current && "bg-neutral-200 dark:bg-neutral-800",
              busy && s.id !== current && "opacity-50",
            )}
          >
            <button
              type="button"
              disabled={busy && s.id !== current}
              className="flex min-w-0 flex-1 items-start gap-2 rounded px-1 py-1 text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-neutral-400 disabled:cursor-not-allowed"
              onClick={() => onOpen(s.id)}
              title={s.title}
            >
              <MessageSquare className="mt-0.5 size-3.5 shrink-0 text-neutral-400" />
              <div className="min-w-0 flex-1">
                <div className="truncate">{s.title || "Untitled"}</div>
                <div className="text-[11px] text-neutral-400">
                  {ago(s.updated_at)} · {s.message_count} msgs
                </div>
              </div>
            </button>
            <button
              type="button"
              className="invisible mt-1 rounded p-0.5 text-neutral-400 hover:text-red-600 focus-visible:visible group-hover:visible"
              title="Delete session"
              onClick={() => onDelete(s.id)}
            >
              <Trash2 className="size-3.5" />
            </button>
          </div>
        ))}
      </nav>
    </aside>
  );
}
