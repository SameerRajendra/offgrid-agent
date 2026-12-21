import { useState } from "react";
import { FolderOpen, FolderPlus, Trash2, X } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { api, type AllowedRootEntry } from "@/lib/agent";

export function FoldersPanel({
  roots,
  onChange,
  onClose,
}: {
  roots: AllowedRootEntry[];
  onChange: (next: AllowedRootEntry[]) => void;
  onClose: () => void;
}) {
  const [path, setPath] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const add = async (target: string) => {
    const trimmed = target.trim();
    if (!trimmed) return;
    setBusy(true);
    setError(null);
    try {
      const next = await api.addAllowedRoot(trimmed);
      onChange(next);
      setPath("");
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const browse = async () => {
    setError(null);
    try {
      const picked = await api.pickFolder();
      if (picked) await add(picked);
    } catch (e) {
      setError(String(e));
    }
  };

  const remove = async (target: string) => {
    setBusy(true);
    setError(null);
    try {
      const next = await api.removeAllowedRoot(target);
      onChange(next);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="border-b border-neutral-200 bg-neutral-50 px-4 py-3 text-xs dark:border-neutral-800 dark:bg-neutral-900/60">
      <div className="mx-auto max-w-3xl space-y-2.5">
        <div className="flex items-start justify-between gap-2">
          <div>
            <div className="flex items-center gap-1.5 text-sm font-medium text-neutral-900 dark:text-neutral-100">
              <FolderOpen className="size-4 text-neutral-500" />
              Allowed folders
            </div>
            <div className="mt-0.5 text-neutral-500">
              Native file tools can read these folders automatically. Writes, patches and organize outside the workspace always ask for approval. Sandboxed{" "}
              <span className="font-mono">shell</span> / <span className="font-mono">python</span> stay restricted to the workspace.
            </div>
          </div>
          <Button variant="ghost" size="icon" className="size-7 shrink-0" title="Close" onClick={onClose}>
            <X />
          </Button>
        </div>

        <ul className="space-y-1">
          {roots.map((r) => (
            <li
              key={r.path}
              className="flex items-center gap-2 rounded border border-neutral-200 bg-white px-2.5 py-1.5 dark:border-neutral-800 dark:bg-neutral-950"
            >
              <span className="min-w-0 flex-1 truncate font-mono text-neutral-800 dark:text-neutral-200" title={r.path}>
                {r.path}
              </span>
              {!r.exists && <Badge variant="dangerous">missing</Badge>}
              {r.is_workspace ? (
                <Badge variant="read">workspace</Badge>
              ) : r.source === "config" ? (
                <Badge variant="neutral" title="Configured in configs/agent.toml">config</Badge>
              ) : (
                <Button
                  variant="ghost"
                  size="icon"
                  className="size-6 text-neutral-400 hover:text-red-600"
                  title="Remove folder"
                  disabled={busy}
                  onClick={() => remove(r.path)}
                >
                  <Trash2 className="size-3.5" />
                </Button>
              )}
            </li>
          ))}
        </ul>

        <div className="flex items-center gap-2">
          <input
            type="text"
            className="h-8 flex-1 rounded-md border border-neutral-300 bg-white px-2.5 font-mono text-xs outline-none focus:border-neutral-500 dark:border-neutral-700 dark:bg-neutral-950"
            placeholder="Add folder path (e.g. C:\Users\you\Documents)"
            value={path}
            disabled={busy}
            onChange={(e) => setPath(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") add(path);
            }}
          />
          <Button size="sm" variant="outline" disabled={busy || !path.trim()} onClick={() => add(path)}>
            <FolderPlus /> Add
          </Button>
          <Button size="sm" variant="outline" disabled={busy} onClick={browse}>
            Browse…
          </Button>
        </div>

        {error && <div className="text-red-600 dark:text-red-400">{error}</div>}
      </div>
    </div>
  );
}
