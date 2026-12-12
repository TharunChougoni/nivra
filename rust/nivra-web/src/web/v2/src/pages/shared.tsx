import { useEffect, useState } from "react";
import type {
  Alert,
  CatalogInstrument,
  Fill,
  Position,
  RiskStatus,
} from "../types";
import {
  amount,
  clock,
  count,
  lotQuantity,
  numeric,
  signed,
  tone,
} from "../data";
import { instrumentLabel } from "../model";
import type { InstrumentRecord } from "../model";
import {
  FILL_TEXT,
  POSITION_TEXT,
  RISK_COVERAGE_LABELS,
  RISK_MODE_LABELS,
  RISK_TEXT,
  SEVERITY_LABELS,
  classLabel,
  plain,
  riskLatchLabel,
} from "../labels";
import { Table } from "../ui/Table";
import type { Column } from "../ui/Table";
import {
  Chip,
  Empty,
  Facts,
  Panel,
  StatusMark,
  TONE_TEXT,
  signTone,
} from "../ui/primitives";
import type { Status } from "../ui/primitives";
import { Hash } from "../ui/controls";
import { cn } from "../ui/cn";

/** Price without the currency sign, for dense columns. */
export const price = (v: unknown) =>
  numeric(v) === null
    ? "—"
    : new Intl.NumberFormat("en-IN", {
        minimumFractionDigits: 2,
        maximumFractionDigits: 2,
      }).format(Number(v));

/** ₹ in lakh/crore notation for chart axes. */
export const compactInr = (v: number | null) =>
  v === null
    ? "—"
    : "₹" +
      new Intl.NumberFormat("en-IN", {
        notation: "compact",
        maximumFractionDigits: 2,
      }).format(v);

/**
 * How many viewBox units one screen pixel is for an SVG drawn `width` units
 * wide, so its text keeps a readable size when the chart shrinks to a phone.
 * `narrow` is true below 480 px, where minor labels are left out.
 */
export function useTextScale(width: number) {
  // A callback ref: the chart may mount after its data arrives.
  const [el, ref] = useState<SVGSVGElement | null>(null);
  const [shown, setShown] = useState(0);
  useEffect(() => {
    if (!el || typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(() => setShown(el.clientWidth));
    observer.observe(el);
    return () => observer.disconnect();
  }, [el]);
  return {
    ref,
    scale: shown > 0 ? Math.max(1, width / shown) : 1,
    narrow: shown > 0 && shown < 480,
  };
}

export function Signed({
  value,
  className,
}: {
  value: number | null;
  className?: string;
}) {
  return (
    <span className={cn("num", TONE_TEXT[signTone(tone(value))], className)}>
      {signed(value)}
    </span>
  );
}

export function InstrumentCell({
  record,
}: {
  record?: InstrumentRecord | null;
}) {
  const label = instrumentLabel(record);
  return (
    <span className="inline-flex min-w-0 items-center gap-2">
      <span className="truncate font-medium text-text">{label.primary}</span>
      {label.kind !== "unknown" && label.kind !== "cash" && (
        <Chip className="h-5 px-1.5">{classLabel(label.kind)}</Chip>
      )}
    </span>
  );
}

export function Side({ buy }: { buy: boolean | null | undefined }) {
  if (buy === undefined || buy === null)
    return <span className="text-text-3">—</span>;
  return (
    <span className={buy ? "text-gain" : "text-loss"}>
      {buy ? FILL_TEXT.buy : FILL_TEXT.sell}
    </span>
  );
}

function quantity(p: Position) {
  const lots = lotQuantity(p);
  return (
    <span>
      {count(p.units)}
      {lots && lots.lot_size > 1 && (
        <span className="ml-1.5 text-text-3">
          {POSITION_TEXT.lots(lots.lots)}
        </span>
      )}
    </span>
  );
}

const unrealised = (p: Position) => {
  const mark = numeric(p.mark),
    entry = numeric(p.entry),
    units = numeric(p.units);
  return mark === null || entry === null || units === null
    ? null
    : (mark - entry) * units;
};

export function PositionsTable({
  positions,
  detailed = false,
  empty,
}: {
  positions: Position[];
  detailed?: boolean;
  empty: string;
}) {
  const columns: Column<Position>[] = [
    {
      key: "instrument",
      header: POSITION_TEXT.instrument,
      render: (p) => <InstrumentCell record={p.instrument} />,
    },
    {
      key: "qty",
      header: POSITION_TEXT.quantity,
      numeric: true,
      render: quantity,
    },
    {
      key: "entry",
      header: POSITION_TEXT.entry,
      numeric: true,
      render: (p) => price(p.entry),
      hideBelow: "sm",
    },
    {
      key: "mark",
      header: POSITION_TEXT.mark,
      numeric: true,
      render: (p) => price(p.mark),
    },
    {
      key: "pnl",
      header: POSITION_TEXT.unrealised,
      numeric: true,
      render: (p) => <Signed value={unrealised(p)} />,
    },
    {
      key: "target",
      header: POSITION_TEXT.target,
      numeric: true,
      render: (p) => price(p.exit_intent?.target),
      hideBelow: "md",
    },
    {
      key: "stop",
      header: POSITION_TEXT.stop,
      numeric: true,
      render: (p) => price(p.exit_intent?.stop),
      hideBelow: "md",
    },
    {
      key: "origin",
      header: POSITION_TEXT.openedBy,
      hideBelow: "md",
      render: (p) => <Hash value={p.origin} />,
    },
    {
      key: "trigger",
      header: POSITION_TEXT.protection,
      hideBelow: "lg",
      render: (p) =>
        p.exit_trigger ? (
          <span className="text-caption text-text-2">
            {plain(p.exit_trigger)}
          </span>
        ) : (
          <span className="text-text-4">—</span>
        ),
    },
  ];
  if (detailed)
    columns.push(
      {
        key: "margin",
        header: POSITION_TEXT.margin,
        numeric: true,
        hideBelow: "lg",
        render: (p) =>
          p.margin?.total_margin != null ? (
            amount(p.margin.total_margin)
          ) : (
            <span className="text-text-4">—</span>
          ),
      },
      {
        key: "greeks",
        header: POSITION_TEXT.greeks,
        hideBelow: "lg",
        render: (p) =>
          p.greeks ? (
            <span className="num text-caption text-text-2">
              Δ {p.greeks.delta ?? "—"} · Θ {p.greeks.theta ?? "—"}
            </span>
          ) : (
            <span className="text-text-4">—</span>
          ),
      },
      {
        key: "decision",
        header: POSITION_TEXT.decision,
        hideBelow: "lg",
        render: (p) => <Hash value={p.decision_id} />,
      },
      {
        key: "marked",
        header: POSITION_TEXT.marked,
        numeric: true,
        hideBelow: "md",
        render: (p) => clock(p.marked_at),
      },
    );
  return (
    <Table
      caption={POSITION_TEXT.instrument}
      columns={columns}
      rows={positions}
      rowKey={(p, i) => p.instrument?.key ?? String(i)}
      empty={<Empty title={empty} />}
    />
  );
}

export function FillsTable({
  fills,
  empty,
  maxHeight,
}: {
  fills: Fill[];
  empty: string;
  maxHeight?: string;
}) {
  const columns: Column<Fill>[] = [
    {
      key: "at",
      header: FILL_TEXT.time,
      numeric: true,
      render: (f) => clock(numeric(f.at) ?? Date.parse(String(f.at))),
    },
    {
      key: "instrument",
      header: POSITION_TEXT.instrument,
      render: (f) => <InstrumentCell record={f.instrument} />,
    },
    {
      key: "side",
      header: FILL_TEXT.side,
      render: (f) => <Side buy={f.buy} />,
    },
    {
      key: "units",
      header: FILL_TEXT.units,
      numeric: true,
      render: (f) => count(f.units),
    },
    {
      key: "price",
      header: FILL_TEXT.price,
      numeric: true,
      render: (f) => price(f.price),
    },
    {
      key: "expected",
      header: FILL_TEXT.expected,
      numeric: true,
      render: (f) => price(f.expected_price),
      hideBelow: "md",
    },
    {
      key: "slip",
      header: FILL_TEXT.slippage,
      numeric: true,
      hideBelow: "md",
      render: (f) =>
        numeric(f.slippage_bps) === null
          ? "—"
          : `${Number(f.slippage_bps).toFixed(1)} bp`,
    },
    {
      key: "fee",
      header: FILL_TEXT.fee,
      numeric: true,
      render: (f) => price(f.fee),
      hideBelow: "sm",
    },
    {
      key: "decision",
      header: FILL_TEXT.decision,
      hideBelow: "lg",
      render: (f) => <Hash value={f.decision_id} />,
    },
  ];
  return (
    <Table
      caption={FILL_TEXT.title}
      columns={columns}
      rows={fills}
      rowKey={(f, i) => `${f.decision_id}-${f.at}-${i}`}
      maxHeight={maxHeight}
      empty={<Empty title={empty} />}
    />
  );
}

const SEVERITY_STATUS: Record<string, Status> = {
  error: "fault",
  critical: "fault",
  warning: "warn",
  info: "info",
};
export function AlertList({
  alerts,
  empty,
}: {
  alerts: Alert[];
  empty: string;
}) {
  if (!alerts.length) return <Empty title={empty} />;
  return (
    <ul className="divide-y divide-line-subtle">
      {alerts.map((a, i) => (
        <li key={a.id ?? i} className="flex gap-3 px-4 py-3">
          <StatusMark
            status={SEVERITY_STATUS[a.severity ?? ""] ?? "info"}
            className="mt-0.5 w-20 shrink-0 self-start"
          >
            {plain(a.severity, SEVERITY_LABELS)}
          </StatusMark>
          <div className="min-w-0 flex-1">
            <p className="text-body text-text">{a.message ?? plain(null)}</p>
            <p className="num mt-0.5 text-caption text-text-3">
              {plain(a.source)} · {clock(a.observed_at_ms)}
            </p>
          </div>
        </li>
      ))}
    </ul>
  );
}

/** A catalog row as the instrument record the label rules read. */
export const catalogRecord = (c: CatalogInstrument): InstrumentRecord => ({
  ...c,
  symbol: c.symbol ?? undefined,
  kind: c.kind ?? undefined,
});

/** A length of time as hours, minutes and seconds: "3 h 24 min", "1 min 12 s". */
export function span(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms) || ms < 0) return "Not reported";
  const s = Math.round(ms / 1000);
  if (s < 60) return `${s} s`;
  const m = Math.floor(s / 60);
  if (m < 60) return s % 60 ? `${m} min ${s % 60} s` : `${m} min`;
  const h = Math.floor(m / 60);
  if (h < 48) return m % 60 ? `${h} h ${m % 60} min` : `${h} h`;
  return `${Math.round(h / 24)} days`;
}

export function RiskPanel({
  risk,
  fill,
}: {
  risk?: RiskStatus | null;
  fill?: boolean;
}) {
  const mode = risk?.mode ?? "active";
  const status: Status =
    mode === "halted" ? "fault" : mode === "reducing" ? "warn" : "ok";
  const coverage = risk?.coverage;
  return (
    <Panel fill={fill} title={RISK_TEXT.title}>
      <div className="space-y-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <StatusMark status={status}>{RISK_MODE_LABELS[mode]}</StatusMark>
          {risk?.enabled && coverage && (
            <Chip tone={coverage === "degraded" ? "warn" : "neutral"}>
              {RISK_COVERAGE_LABELS[coverage]}
            </Chip>
          )}
        </div>
        {risk?.enabled ? (
          <>
            <Facts
              columns={3}
              items={[
                { label: RISK_TEXT.dailyLoss, value: amount(risk.daily_loss) },
                { label: RISK_TEXT.drawdown, value: amount(risk.drawdown) },
                { label: RISK_TEXT.highWater, value: amount(risk.high_water) },
              ]}
            />
            {(risk.latches?.length ?? 0) > 0 && (
              <Facts
                items={(risk.latches ?? []).map((latch) => ({
                  label: RISK_TEXT.latch,
                  value: `${riskLatchLabel(latch)} · ${RISK_TEXT.latchDetail(amount(latch.loss), amount(latch.limit))}`,
                  tone: "loss" as const,
                }))}
              />
            )}
            {coverage === "degraded" && (
              <p className="text-caption text-text-3">
                {RISK_TEXT.degradedNote}
              </p>
            )}
          </>
        ) : (
          <p className="text-dense text-text-3">{RISK_TEXT.disabled}</p>
        )}
      </div>
    </Panel>
  );
}
