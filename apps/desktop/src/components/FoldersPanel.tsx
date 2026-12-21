import { useState } from "react";
import { FolderOpen, FolderPlus, Trash2, X } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { api, type AllowedRootEntry } from "@/lib/agent";

export function FoldersPanel({
  roots,
  allowAllFolders,
  mountWindowsDrives,
  onChange,
  onClose,
}: {
  roots: AllowedRootEntry[];
  allowAllFolders?: boolean;
  mountWindowsDrives?: boolean;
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

  const setMount = async (target: string, mode: "off" | "ro" | "rw") => {
    setBusy(true);
    setError(null);
    try {
      const next = await api.setSandboxMount(target, mode);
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
              {allowAllFolders ? (
                <>
                  All local folders are accessible to native file tools (<span className="font-mono">allow_all_folders = true</span> in{" "}
                  <span className="font-mono">configs/agent.toml</span>). Reads run automatically; writes, patches, organize and trash outside the workspace
                  always ask for approval.
                  {mountWindowsDrives && (
                    <>
                      {" "}
                      Windows drives are also mounted under <span className="font-mono">/mnt/&lt;drive&gt;</span> in WSL{" "}
                      <span className="font-mono">shell</span> / <span className="font-mono">python</span> (interop off, approval always required).
                    </>
                  )}
                </>
              ) : (
                <>
                  Native file tools read these automatically; edits outside the workspace always ask. Optionally mount selected folders into the WSL sandbox (
                  <span className="font-mono">/mounts/…</span>) so <span className="font-mono">shell</span> / <span className="font-mono">python</span> can
                  access them (read-only is safest).
                </>
              )}
            </div>
          </div>
          <Button variant="ghost" size="icon" className="size-7 shrink-0" title="Close" onClick={onClose}>
            <X />
          </Button>
        </div>

        <ul className="space-y-1">
          {roots.map((r) => {
            const mode: "off" | "ro" | "rw" = !r.sandbox_mount ? "off" : r.sandbox_readonly ? "ro" : "rw";
            return (
              <li
                key={r.path}
                className="flex flex-wrap items-center gap-2 rounded border border-neutral-200 bg-white px-2.5 py-1.5 dark:border-neutral-800 dark:bg-neutral-950"
              >
                <div className="min-w-0 flex-1">
                  <div className="truncate font-mono text-neutral-800 dark:text-neutral-200" title={r.path}>
                    {r.path}
                  </div>
                  {r.sandbox_mount && (
                    <div className="font-mono text-[11px] text-neutral-400">
                      WSL: {r.sandbox_mount} ({r.is_workspace ? "read-write" : r.sandbox_readonly ? "read-only" : "read-write"})
                    </div>
                  )}
                </div>
                {!r.exists && <Badge variant="dangerous">missing</Badge>}
                {r.is_workspace ? (
                  <Badge variant="read">workspace</Badge>
                ) : (
                  <>
                    <select
                      className="h-6 rounded border border-neutral-300 bg-white px-1.5 text-[11px] outline-none dark:border-neutral-700 dark:bg-neutral-900"
                      title="Expose this folder to sandboxed shell/python tools (changes restart the WSL distro)"
                      value={mode}
                      disabled={busy || !r.exists}
                      onChange={(e) => setMount(r.path, e.target.value as "off" | "ro" | "rw")}
                    >
                      <option value="off">WSL: off</option>
                      <option value="ro">WSL: read-only</option>
                      <option value="rw">WSL: read-write</option>
                    </select>
                    {r.source === "config" ? (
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
                  </>
                )}
              </li>
            );
          })}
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
