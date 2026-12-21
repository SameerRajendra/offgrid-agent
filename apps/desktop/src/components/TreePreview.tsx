/** An organize plan: the affected folders before and after, and the steps. */
export function TreePreview({ before, after, ops }: { before: string; after: string; ops: string[] }) {
  return (
    <div className="space-y-2">
      {(before || after) && (
        <div className="grid grid-cols-2 gap-2">
          {[
            ["Before", before],
            ["After", after],
          ].map(([label, tree]) => (
            <div key={label}>
              <div className="mb-1 text-[11px] uppercase tracking-wide text-neutral-400">{label}</div>
              <pre className="max-h-72 overflow-auto rounded border border-neutral-200 bg-white p-2 font-mono text-xs leading-5 dark:border-neutral-800 dark:bg-neutral-950">{tree || "—"}</pre>
            </div>
          ))}
        </div>
      )}
      <ol className="max-h-40 list-decimal overflow-auto pl-6 font-mono text-xs leading-5 text-neutral-700 dark:text-neutral-300">
        {ops.map((o, i) => (
          <li key={i}>{o}</li>
        ))}
      </ol>
    </div>
  );
}
