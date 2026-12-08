import {
  AlertTriangle,
  CheckCircle2,
  ChevronDown,
  CircleDot,
  FileText,
  Info,
  OctagonPause,
  Radio,
} from "lucide-react";
import { useEffect, useState } from "react";
import type { Condition, Mode } from "../model";
import type { WorkspaceState } from "../types";
import { clock, numeric, sessionKey, sessions } from "../data";
import { ageLabel } from "../operational";
import {
  CONDITION_TEXT,
  CONNECTION_LABELS,
  MODE_TEXT,
  SHELL,
  plain,
} from "../labels";
import { cn } from "../ui/cn";
import { Chip } from "../ui/primitives";
import type { Tone } from "../ui/primitives";

export function ConditionChip({ condition }: { condition: Condition }) {
  const map: Record<Condition["kind"], { tone: Tone; icon: typeof Info }> = {
    nominal: { tone: "gain", icon: CheckCircle2 },
    starting: { tone: "neutral", icon: Info },
    halted: { tone: "loss", icon: OctagonPause },
    research: { tone: "neutral", icon: Info },
    closed: { tone: "neutral", icon: Info },
    reducing: { tone: "warn", icon: AlertTriangle },
    degraded: { tone: "warn", icon: AlertTriangle },
    stalled: { tone: "warn", icon: AlertTriangle },
  };
  const { tone, icon } = map[condition.kind];
  const text =
    condition.kind === "halted"
      ? condition.stopped
        ? CONDITION_TEXT.stopped.chip
        : CONDITION_TEXT.halted.chip
      : CONDITION_TEXT[condition.kind].chip;
  return (
    <Chip tone={tone} icon={icon}>
      {text}
    </Chip>
  );
}

/** Paper is quiet; live carries the one ochre chip in the top bar. */
export function ModeChip({ mode }: { mode: Mode }) {
  if (mode.kind === "paper")
    return (
      <Chip icon={FileText} title={MODE_TEXT.paperHint}>
        {MODE_TEXT.paper}
      </Chip>
    );
  if (mode.kind === "live")
    return (
      <span
        data-mode="live"
        title={MODE_TEXT.liveHint(mode.orderBroker, mode.account)}
        className="inline-flex h-6 shrink-0 items-center gap-1.5 rounded-chip border border-live/60 bg-live-band px-2 text-caption font-semibold tracking-[0.04em] text-live uppercase"
      >
        <Radio aria-hidden className="size-3.5" />
        {MODE_TEXT.live}
      </span>
    );
  return (
    <Chip tone="warn" icon={AlertTriangle} title={MODE_TEXT.unknownHint}>
      {MODE_TEXT.unknown}
    </Chip>
  );
}

export function StreamStatus({
  connection,
}: {
  connection: WorkspaceState["connection"];
}) {
  const live = connection === "live";
  return (
    <span
      className="inline-flex items-center gap-1.5 text-dense text-text-2"
      title={SHELL.stream}
    >
      <span
        aria-hidden
        className={cn(
          "size-1.5 rounded-full",
          live
            ? "breathe bg-gain"
            : connection === "polling"
              ? "bg-warn"
              : "bg-text-4",
        )}
      />
      {CONNECTION_LABELS[connection] ?? plain(connection)}
    </span>
  );
}

export function FeedStatus({
  summary,
}: {
  summary: WorkspaceState["summary"];
}) {
  const feed = summary?.market_feed;
  const age = numeric(feed?.last_tick_age_ms);
  const fresh =
    feed?.state === "live" && age !== null && age >= 0 && age <= 2_000;
  return (
    <span
      className="num inline-flex items-center gap-1.5 text-dense text-text-2"
      title={`${SHELL.feed}: ${plain(feed?.state)}`}
    >
      <CircleDot
        aria-hidden
        className={cn(
          "size-3.5",
          fresh ? "text-gain" : feed ? "text-warn" : "text-text-4",
        )}
      />
      <span className="text-text-3">{SHELL.tick}</span>
      {ageLabel(age)}
    </span>
  );
}

/** The exchange clock in IST, ticking each second. */
export function IstClock({ win }: { win: Window }) {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const id = win.setInterval(() => setNow(Date.now()), 1_000);
    return () => win.clearInterval(id);
  }, [win]);
  const seconds = new Intl.DateTimeFormat("en-IN", {
    timeZone: "Asia/Kolkata",
    second: "2-digit",
  }).format(now);
  return (
    <span
      className="num text-dense text-text-2"
      role="timer"
      aria-label={`${clock(now)} ${SHELL.clock}`}
    >
      {clock(now)}
      <span className="text-text-4">:{seconds.padStart(2, "0")}</span>
      <span className="ml-1 text-text-3">{SHELL.clock}</span>
    </span>
  );
}

export function SessionSelect({
  state,
  onSelect,
  className,
}: {
  state: WorkspaceState;
  onSelect: (key: string) => void;
  className?: string;
}) {
  const rows = sessions(state, state.meta);
  const current = rows.find((r) => r.current) ?? rows[0];
  const value = state.session || (current ? sessionKey(current) : "");
  if (!rows.length) return null;
  return (
    <label className={cn("relative inline-flex items-center", className)}>
      <span className="sr-only">{SHELL.session}</span>
      <select
        value={value}
        onChange={(e) => onSelect(e.target.value)}
        className="num h-8 cursor-pointer appearance-none rounded-control border border-line bg-raised py-0 pr-8 pl-2.5 text-dense text-text transition-colors duration-[120ms] hover:border-line-strong"
      >
        {rows.map((r) => (
          <option key={sessionKey(r)} value={sessionKey(r)}>
            {r.id?.date ?? plain(null)}
            {r.current ? ` · ${SHELL.sessionCurrent}` : ""}
          </option>
        ))}
      </select>
      <ChevronDown
        aria-hidden
        className="pointer-events-none absolute right-2 size-3.5 text-text-3"
      />
    </label>
  );
}
