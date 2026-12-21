import { cn } from "@/lib/utils";

/** A unified diff, one row per line, colored by + / - / context. */
export function DiffView({ diff, maxLines = 400 }: { diff: string; maxLines?: number }) {
  const lines = diff.replace(/\n$/, "").split("\n");
  const shown = lines.slice(0, maxLines);
  return (
    <pre className="max-h-96 overflow-auto rounded border border-neutral-200 bg-white font-mono text-xs leading-5 dark:border-neutral-800 dark:bg-neutral-950">
      {shown.map((l, i) => {
        const head = l.startsWith("+++") || l.startsWith("---");
        const hunk = l.startsWith("@@");
        const add = !head && l.startsWith("+");
        const del = !head && l.startsWith("-");
        return (
          <div
            key={i}
            className={cn(
              "px-2 whitespace-pre",
              add && "bg-emerald-50 text-emerald-900 dark:bg-emerald-950/50 dark:text-emerald-200",
              del && "bg-red-50 text-red-900 dark:bg-red-950/50 dark:text-red-200",
              hunk && "bg-sky-50 text-sky-800 dark:bg-sky-950/40 dark:text-sky-300",
              head && "text-neutral-500",
            )}
          >
            {l || " "}
          </div>
        );
      })}
      {lines.length > maxLines && <div className="px-2 text-neutral-500">… {lines.length - maxLines} more lines</div>}
    </pre>
  );
}
