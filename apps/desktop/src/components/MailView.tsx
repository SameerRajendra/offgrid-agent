import { useCallback, useEffect, useState, type ReactNode } from "react";
import { ChevronLeft, ChevronRight, ExternalLink, Loader2, RefreshCw } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { api, type MailDigest, type MailWeek, type Score, type TriagedMail, type WeekScore } from "@/lib/agent";
import { cn } from "@/lib/utils";

const senderName = (author: string) => author.replace(/<[^>]*>/, "").replace(/"/g, "").trim() || author;
const keyOf = (m: TriagedMail) => `${m.folder_path}\n${m.message_id}`;
const dayName = (d: Date) => d.toLocaleDateString(undefined, { weekday: "long", month: "short", day: "numeric" });
/** YYYY-MM-DD as a local date (new Date("2026-12-14") would be UTC). */
const localDate = (s: string) => new Date(`${s}T00:00:00`);
const isoDay = (d: Date) => `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;

function byDay(items: TriagedMail[]): [string, TriagedMail[]][] {
  const days = new Map<string, TriagedMail[]>();
  for (const m of items) {
    const d = dayName(new Date(m.date));
    days.set(d, [...(days.get(d) ?? []), m]);
  }
  return [...days];
}

function Row({ m, onError, children, detail }: { m: TriagedMail; onError: (e: string) => void; children?: ReactNode; detail?: ReactNode }) {
  const open = () => api.openMail(m.folder_path, m.message_id).catch((e) => onError(String(e)));
  return (
    <div className="flex items-start gap-3 border-b border-neutral-100 py-2 last:border-0 dark:border-neutral-800/60">
      <button type="button" className="group min-w-0 flex-1 text-left" title="Open in Thunderbird" onClick={open}>
        <div className="flex items-baseline gap-2">
          <span className={cn("truncate text-sm group-hover:underline", !m.read && "font-semibold")}>{m.subject || "(no subject)"}</span>
          <ExternalLink className="size-3 shrink-0 self-center text-neutral-400 opacity-0 group-hover:opacity-100" />
        </div>
        <div className="truncate text-xs text-neutral-500">
          {new Date(m.date).toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" })} · {senderName(m.author)}
        </div>
        {detail}
      </button>
      {children}
    </div>
  );
}

function Digest({ onError }: { onError: (e: string) => void }) {
  const [days, setDays] = useState(1);
  const [digest, setDigest] = useState<MailDigest | null>(null);

  const load = useCallback(() => {
    api.mailDigest(days).then(setDigest).catch((e) => onError(String(e)));
  }, [days, onError]);

  useEffect(() => {
    load();
    let disposed = false;
    let unlisten: (() => void) | undefined;
    api.onTriageUpdated(load).then((u) => {
      if (disposed) u();
      else unlisten = u;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [load]);

  // Opening the view sorts new mail now instead of at the next hourly pass.
  useEffect(() => {
    api.runTriage().catch((e) => onError(String(e)));
  }, [onError]);

  const t = digest?.triage;
  return (
    <>
      <div className="mb-3 flex items-center gap-2">
        {[1, 3, 7].map((d) => (
          <Button key={d} size="sm" variant={days === d ? "default" : "outline"} className="h-7 text-xs" onClick={() => setDays(d)}>
            {d === 1 ? "Today" : `${d} days`}
          </Button>
        ))}
        <span className="ml-auto flex items-center gap-1.5 text-xs text-neutral-500">
          {t?.running ? (
            <>
              <Loader2 className="size-3 animate-spin" /> sorting new mail, {t.pending} to go
            </>
          ) : (
            digest && `${digest.important.length} of ${digest.total} emails`
          )}
          <Button variant="ghost" size="icon" className="size-7" title="Sort new mail now" disabled={t?.running} onClick={() => api.runTriage().catch((e) => onError(String(e)))}>
            <RefreshCw />
          </Button>
        </span>
      </div>
      {t?.error && <div className="mb-3 rounded border border-amber-300 bg-amber-50 p-2 text-xs text-amber-900 dark:border-amber-900 dark:bg-amber-950/40 dark:text-amber-200">New mail could not be sorted: {t.error}</div>}
      {digest && digest.unsorted > 0 && !t?.running && <div className="mb-3 text-xs text-neutral-500">{digest.unsorted} emails are not sorted yet and not shown here.</div>}
      {digest?.important.length === 0 && <div className="py-12 text-center text-sm text-neutral-400">{digest.total === 0 ? "No mail in this period." : "Nothing important found."}</div>}
      {byDay(digest?.important ?? []).map(([day, items]) => (
        <section key={day} className="mb-4">
          <h3 className="mb-1 text-xs font-medium text-neutral-500">{day}</h3>
          {items.map((m) => {
            // A final rule (star, tag, VIP) explains itself; otherwise the model's reason.
            const byRule = m.rule?.verdict === "high";
            const model = byRule ? null : m.model;
            return (
              <Row key={keyOf(m)} m={m} onError={onError} detail={<div className="mt-0.5 text-xs text-neutral-600 dark:text-neutral-400">{byRule ? m.rule?.reason : model?.reason}</div>}>
                <div className="flex shrink-0 gap-1 pt-0.5">
                  {model?.action_needed && <Badge variant="write">action</Badge>}
                  {model?.deadline && <Badge>{localDate(model.deadline).toLocaleDateString(undefined, { month: "short", day: "numeric" })}</Badge>}
                </div>
              </Row>
            );
          })}
        </section>
      ))}
    </>
  );
}

const pct = (v: number | null) => (v == null ? "n/a" : `${Math.round(v * 100)}%`);

function ScoreBox({ s, onError }: { s: WeekScore; onError: (e: string) => void }) {
  const line = (name: string, x: Score) => (
    <tr>
      <td className="pr-4">{name}</td>
      <td className="pr-4 text-right tabular-nums">{pct(x.recall)}</td>
      <td className="pr-4 text-right tabular-nums">{pct(x.precision)}</td>
      <td className="text-right tabular-nums">
        {x.missed} missed, {x.picked_wrong} wrong
      </td>
    </tr>
  );
  return (
    <div className="mb-4 rounded-md border border-neutral-200 p-3 text-sm dark:border-neutral-800">
      <table className="text-xs">
        <thead className="text-neutral-500">
          <tr>
            <th className="pr-4 text-left font-normal">
              {s.labeled} labeled, {s.important} important
            </th>
            <th className="pr-4 text-right font-normal" title="Of your important emails, how many it found (target 90%)">found</th>
            <th className="pr-4 text-right font-normal" title="Of the emails it picked, how many you call important (target 70%)">correct picks</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {line("Rules + model", s.full)}
          {line("Rules alone", s.rules)}
        </tbody>
      </table>
      {s.unjudged > 0 && <div className="mt-2 text-xs text-neutral-500">{s.unjudged} labeled emails are not sorted yet and not counted.</div>}
      {[
        { title: "Missed", list: s.missed },
        { title: "Wrongly picked", list: s.wrong },
      ].map(
        ({ title, list }) =>
          list.length > 0 && (
            <div key={title} className="mt-3">
              <h4 className="text-xs font-medium text-neutral-500">{title}</h4>
              {list.map((m) => (
                <Row key={keyOf(m)} m={m} onError={onError} detail={<div className="text-xs text-neutral-500">{m.rule?.verdict ? m.rule.reason : m.model?.reason}</div>} />
              ))}
            </div>
          ),
      )}
    </div>
  );
}

function LabelWeek({ onError }: { onError: (e: string) => void }) {
  // Last week by default: this one is not complete.
  const [day, setDay] = useState(() => isoDay(new Date(Date.now() - 7 * 86400_000)));
  const [week, setWeek] = useState<MailWeek | null>(null);
  const [score, setScore] = useState<WeekScore | null>(null);
  const [scoring, setScoring] = useState(false);

  useEffect(() => {
    let current = true;
    setScore(null);
    api
      .mailWeek(day)
      .then((w) => current && setWeek(w))
      .catch((e) => onError(String(e)));
    return () => {
      current = false;
    };
  }, [day, onError]);

  const label = async (items: TriagedMail[], important: boolean | null) => {
    try {
      await api.labelMail(items.map((m) => ({ folder_path: m.folder_path, message_id: m.message_id })), important);
      const keys = new Set(items.map(keyOf));
      setWeek((w) => w && { ...w, messages: w.messages.map((m) => (keys.has(keyOf(m)) ? { ...m, label: important } : m)) });
      setScore(null);
    } catch (e) {
      onError(String(e));
    }
  };

  const move = (weeks: number) => {
    if (!week) return;
    const d = localDate(week.monday);
    d.setDate(d.getDate() + 7 * weeks);
    setDay(isoDay(d));
  };

  const runScore = async () => {
    setScoring(true);
    try {
      setScore(await api.scoreWeek(day));
    } catch (e) {
      onError(String(e));
    } finally {
      setScoring(false);
    }
  };

  if (!week) return null;
  const monday = localDate(week.monday);
  const open = week.messages.filter((m) => m.label == null);
  const labeled = week.messages.length - open.length;
  return (
    <>
      <div className="mb-3 flex flex-wrap items-center gap-2">
        <Button variant="outline" size="icon" className="size-7" title="Previous week" onClick={() => move(-1)}>
          <ChevronLeft />
        </Button>
        <span className="text-sm">Week of {monday.toLocaleDateString(undefined, { month: "short", day: "numeric", year: "numeric" })}</span>
        <Button variant="outline" size="icon" className="size-7" title="Next week" disabled={monday.getTime() + 7 * 86400_000 > Date.now()} onClick={() => move(1)}>
          <ChevronRight />
        </Button>
        <span className="text-xs text-neutral-500">
          {labeled} of {week.messages.length} labeled
        </span>
        <span className="ml-auto flex gap-2">
          <Button variant="outline" size="sm" className="h-7 text-xs" disabled={open.length === 0 || labeled === 0} title="After you marked the important ones" onClick={() => label(open, false)}>
            Rest: not important
          </Button>
          <Button size="sm" className="h-7 text-xs" disabled={labeled === 0 || scoring} title="Compare your labels with what the agent picked" onClick={runScore}>
            {scoring && <Loader2 className="animate-spin" />} {scoring ? "Scoring…" : "Score"}
          </Button>
        </span>
      </div>
      <p className="mb-3 text-xs text-neutral-500">Mark the emails you would not want to miss. The agent's own picks stay hidden until you press Score, so they don't influence you.</p>
      {score && <ScoreBox s={score} onError={onError} />}
      {week.messages.length === 0 && <div className="py-12 text-center text-sm text-neutral-400">No synced mail in this week.</div>}
      {byDay(week.messages).map(([d, items]) => (
        <section key={d} className="mb-4">
          <h3 className="mb-1 text-xs font-medium text-neutral-500">{d}</h3>
          {items.map((m) => (
            <Row key={keyOf(m)} m={m} onError={onError}>
              <div className="flex shrink-0 gap-1">
                <Button size="sm" variant={m.label === true ? "default" : "outline"} aria-pressed={m.label === true} className="h-7 text-xs" onClick={() => label([m], m.label === true ? null : true)}>
                  Important
                </Button>
                <Button size="sm" variant={m.label === false ? "default" : "outline"} aria-pressed={m.label === false} className="h-7 text-xs" onClick={() => label([m], m.label === false ? null : false)}>
                  Not
                </Button>
              </div>
            </Row>
          ))}
        </section>
      ))}
    </>
  );
}

export function MailView() {
  const [tab, setTab] = useState<"digest" | "label">("digest");
  const [error, setError] = useState<string | null>(null);
  return (
    <main className="flex-1 overflow-y-auto">
      <div className="mx-auto max-w-3xl px-4 py-4">
        <div className="mb-4 flex gap-4 border-b border-neutral-200 text-sm dark:border-neutral-800">
          {(["digest", "label"] as const).map((t) => (
            <button
              key={t}
              type="button"
              className={cn("-mb-px border-b-2 px-1 pb-2", tab === t ? "border-neutral-900 font-medium dark:border-neutral-100" : "border-transparent text-neutral-500")}
              onClick={() => {
                setTab(t);
                setError(null);
              }}
            >
              {t === "digest" ? "Important" : "Label a week"}
            </button>
          ))}
        </div>
        {error && <div className="mb-3 text-sm text-red-600">{error}</div>}
        {tab === "digest" ? <Digest onError={setError} /> : <LabelWeek onError={setError} />}
      </div>
    </main>
  );
}
