import { useMemo, useState } from "react";
import { useWorkspace } from "../app/workspace";
import { useRead, useRevision } from "../reads";
import {
  moneyText as t,
  progressText as r,
  desks,
  stages,
  plain,
  OVERVIEW,
  riskLatchLabel,
  versionName,
} from "../labels";
import {
  amount,
  datetime,
  numeric,
  percentPoints,
  istDateString,
  signed,
} from "../data";
import { fromMarketOpen, rebased, sleeveCurve } from "../series";
import type {
  Alert,
  Desk,
  Version,
  PerformanceRow,
  Daily,
  SleeveView,
  Point,
} from "../types";
import { PageHeader } from "../ui/PageHeader";
import { Chip, Panel } from "../ui/primitives";
import { Tabs, TabPanel } from "../ui/controls";
import { HoldingChart, SleeveCurve } from "./SleeveCharts";
import { MultiTimeChart } from "../charts/MultiTimeChart";
import { FillsTable, AlertList } from "./shared";
import { StrategiesPage } from "./Strategies";
import {
  colour,
  closest,
  heat,
  Identity,
  Funnel,
  series as seriesIndex,
  statusText,
} from "./Progress";

export const paths = {
  cash_intraday: "sleeve/intraday",
  options: "sleeve/options",
  cash_swing: "sleeve/swing",
} as const;
export function useDeskData() {
  const revision = `${useRevision("research")}|${useRevision("agent")}`,
    [state] = useWorkspace();
  const p = useRead(
    (a) => a.performance(),
    [
      state.summary?.session,
      Math.floor((state.summary?.as_of_ms ?? 0) / 60000),
      state.portfolio?.fills_count,
    ].join(),
  );
  const q = useRead((a) => a.qualification(), revision);
  return {
    stats: p.value?.rows ?? [],
    versions: q.value?.rows ?? [],
    status: p.state,
  };
}
export function Figures({
  s,
  p,
  compact = false,
  columns = "wide",
}: {
  s: SleeveView;
  p?: PerformanceRow;
  compact?: boolean;
  columns?: "wide" | "rail";
}) {
  const fields = [
    [t.today, signed(p?.today ?? null)],
    [t.five, signed(p?.five ?? null)],
    [t.rate, p?.win_rate == null ? "—" : percentPoints(p.win_rate)],
    [t.room, s.sleeve === "cash_swing" ? t.noLimit : amount(s.loss_room)],
    ...(compact
      ? []
      : [
          [t.since, amount(s.pnl)],
          [t.avgWin, amount(p?.avg_win)],
          [t.avgLoss, amount(p?.avg_loss)],
          [t.fees, amount(p?.fees)],
          [t.drawdown, amount(p?.drawdown)],
          [t.trades, p?.trades ?? "—"],
        ]),
  ];
  return (
    <div
      className={
        "grid grid-cols-2 gap-3 " +
        (compact || columns === "rail" ? "" : "md:grid-cols-5")
      }
    >
      {fields.map(([k, v]) => (
        <div key={k}>
          <div className="eyebrow">{k}</div>
          <div className={"num mt-1 " + (compact ? "" : "text-title")}>{v}</div>
        </div>
      ))}
    </div>
  );
}
export function Counts({ rows }: { rows: Version[] }) {
  return (
    <div className="flex flex-wrap gap-2">
      {(["candidate", "eligible", "demoted"] as const).map((k) => (
        <Chip key={k}>
          {stages[k]} · {rows.filter((v) => v.stage === k).length}
        </Chip>
      ))}
    </div>
  );
}
export function Returns({
  sleeves,
  points,
  fill = false,
}: {
  sleeves: SleeveView[];
  points: Point[];
  fill?: boolean;
}) {
  const series = useMemo(
    () =>
      sleeves.map((s) => {
        const d = s.sleeve as Desk;
        return {
          id: d,
          label: desks[d],
          color: seriesIndex[d],
          points: rebased(sleeveCurve(points, s.sleeve), numeric(s.capital)),
        };
      }),
    [sleeves, points],
  );
  const summary = series
    .map((s) => `${s.label} ${percentPoints(s.points.at(-1)?.value)}`)
    .join(", ");
  return (
    <Panel title={t.returns} fill={fill} bodyClassName={fill ? "flex flex-col" : undefined}>
      <MultiTimeChart
        series={series}
        label={t.returns}
        summary={summary || r.empty}
        format={(v) => percentPoints(v)}
        baseline={0}
        height={280}
        stretch={fill}
        empty={<p className="text-dense text-text-3">{r.empty}</p>}
      />
    </Panel>
  );
}
const isBackgroundAlert = (alert: Alert) =>
  alert.id === "history_partial" ||
  alert.id === "book_closed" ||
  Boolean(alert.id?.startsWith("held_quote_stale:"));

export function splitAttentionAlerts(alerts: Alert[]) {
  const actionable: Alert[] = [];
  const background: Alert[] = [];
  for (const alert of alerts) {
    if (isBackgroundAlert(alert)) background.push(alert);
    else actionable.push(alert);
  }
  return { actionable, background };
}

export function Attention({ stacked = false }: { stacked?: boolean }) {
  const [state] = useWorkspace(),
    p = useRead(
      (a) => a.progress(),
      `${useRevision("research")}|${useRevision("agent")}`,
    ),
    n = p.value?.nights?.[0],
    latches = state.summary?.risk?.latches ?? [],
    exits = Object.values(state.portfolio?.positions ?? {}).filter(
      (l) => l.exit_trigger,
    ),
    { actionable, background } = splitAttentionAlerts(
      state.summary?.alerts ?? [],
    );
  return (
    <div className={stacked ? "space-y-4" : "grid gap-4 md:grid-cols-2"}>
      <Panel title={<a href="#/progress">{r.night} ↗</a>}>
        {n ? <Funnel night={n} /> : statusText(p.state)}
      </Panel>
      <Panel title={t.needs}>
        {latches.map((l, i) => (
          <p className="text-warn" key={i}>
            {riskLatchLabel(l)}
          </p>
        ))}
        {exits.map((l, i) => (
          <p key={i} className="text-warn">
            {t.exit} · {l.instrument?.symbol} · {plain(l.exit_trigger)}
          </p>
        ))}
        {(actionable.length > 0 || (!latches.length && !exits.length)) && (
          <AlertList alerts={actionable} empty={OVERVIEW.noAlerts} />
        )}
        {background.length > 0 && (
          <p className="mt-2 border-t border-line-subtle pt-2 text-caption text-text-3">
            <a
              href="#/health"
              className="transition-colors hover:text-text-2"
            >
              {t.healthNotices(background.length)}
            </a>
          </p>
        )}
      </Panel>
    </div>
  );
}

export function Calendar({ daily }: { daily: Daily[] }) {
  const [focus, setFocus] = useState<Daily>();
  if (!daily.length) return <>{r.empty}</>;
  const max = Math.max(1, ...daily.map((d) => Math.abs(d.net ?? 0)));
  const start = Date.parse(daily[0].date),
    offset = new Date(start).getUTCDay();
  const chosen = focus ?? daily.at(-1)!;
  return (
    <div>
      <p className="num mb-3">
        {chosen.date} · {signed(chosen.net)}
      </p>
      <div className="overflow-auto">
        <div
          className="grid w-max gap-1"
          style={{
            gridTemplateRows: "repeat(7,1.5rem)",
            gridAutoColumns: "1.5rem",
            gridTemplateColumns: "3rem",
          }}
        >
          {t.days.map((name, i) => (
            <span
              className="text-text-3 text-caption"
              style={{ gridRow: i + 1, gridColumn: 1 }}
              key={name}
            >
              {name}
            </span>
          ))}
          {daily.map((d) => {
            const i = (Date.parse(d.date) - start) / 86400000 + offset;
            return (
              <button
                key={d.date}
                title={d.date + " · " + signed(d.net)}
                aria-label={d.date + " · " + signed(d.net)}
                onFocus={() => setFocus(d)}
                onMouseEnter={() => setFocus(d)}
                onClick={() => setFocus(d)}
                style={{
                  gridRow: (i % 7) + 1,
                  gridColumn: 2 + Math.floor(i / 7),
                  background:
                    d.net === null ? "var(--c-raised)" : heat(d.net, max),
                }}
                className="cursor-pointer rounded-sm text-caption hover:ring-1"
              >
                {d.date.slice(-2)}
              </button>
            );
          })}
        </div>
      </div>
    </div>
  );
}
const minute = (m: number) =>
  String(Math.floor(m / 60)).padStart(2, "0") +
  ":" +
  String(m % 60).padStart(2, "0");
function Money({ desk }: { desk: Desk }) {
  const [state] = useWorkspace(),
    { stats, versions } = useDeskData(),
    p = stats.find((v) => v.sleeve === desk),
    s =
      state.portfolio?.sleeves?.find((v) => v.sleeve === desk) ??
      state.summary?.sleeves?.find((v) => v.sleeve === desk),
    slots = state.summary?.options_authority;
  const q = versions.filter((v) => v.sleeve === desk),
    near = closest(q)[0];
  const results = useRead((a) => a.decisions(), useRevision("agent")),
    timeline = results.value?.rows?.filter((v) => v.sleeve === desk) ?? [];
  const positions = Object.values(state.portfolio?.positions ?? {}).filter(
    (v) => v.sleeve === desk,
  );
  const fills = useRead((a) => a.fills({ limit: 500 }), useRevision("fills"));
  // The limit's own floor: what the sleeve may still lose from here.
  const equity = numeric(s?.equity),
    room = numeric(s?.loss_room),
    floor = equity !== null && room !== null ? equity - room : null;
  const session = state.summary?.session ?? state.portfolio?.session;
  const plotted = useMemo(
    () => fromMarketOpen(state.series.equity, session),
    [state.series.equity, session],
  );
  return (
    <div className="space-y-4">
      <div className="grid gap-4 xl:grid-cols-12">
        <div className={s ? "xl:col-span-8" : "xl:col-span-12"}>
          <Panel
            fill
            bodyClassName="flex flex-col"
            title={t.curve}
            description={
              t.capital +
              " · " +
              amount(s?.capital) +
              (floor === null ? "" : "    " + t.limit + " · " + amount(floor))
            }
          >
            <SleeveCurve
              sleeve={desk}
              series={plotted}
              capital={numeric(s?.capital)}
              floor={floor}
              height={300}
              stretch
            />
          </Panel>
        </div>
        {s && (
          <div className="xl:col-span-4">
            <Panel fill title={amount(s.equity)} eyebrow={desks[desk]}>
              <Figures s={s} p={p} columns="rail" />
            </Panel>
          </div>
        )}
      </div>
      {desk === "options" && (
        <Panel title={t.windows}>
          <div className="grid gap-3 md:grid-cols-3">
            {["open", "midday", "afternoon"].map((k) => {
              const w = slots?.slots?.[k];
              return w ? (
                <div key={k} className="rounded-control bg-raised p-3">
                  <b>{plain(k)}</b>
                  <div className="num text-caption text-text-3">
                    {t.slotWindow(
                      minute(w.entry_from),
                      minute(w.entry_until),
                      minute(w.flatten_at),
                    )}
                  </div>
                  <p>
                    {slots?.observed?.[k]
                      ?.map((v) => versionName(v))
                      .join(" · ") || "—"}
                  </p>
                  {amount(p?.slot_net[k])}
                </div>
              ) : null;
            })}
          </div>
          {!slots && r.empty}
        </Panel>
      )}
      <Panel title={t.holdings}>
        <div className="grid gap-4 lg:grid-cols-2">
          {positions.map((v, i) => (
            <div key={v.instrument?.key ?? i}>
              <HoldingChart position={v} always />
              <span className="text-caption text-loss">
                {t.stop} · {amount(v.exit_intent?.stop)}
              </span>
            </div>
          ))}
          {!positions.length && OVERVIEW.noPositions}
        </div>
      </Panel>
      <div className="grid gap-4 lg:grid-cols-2">
        <Panel title={t.timeline}>
          <div className="max-h-72 overflow-auto">
            {timeline.map((v, i) => (
              <div key={i} className="border-b border-line-subtle py-2">
                <div className="text-caption text-text-3">
                  {datetime(v.at_ms)} {v.slot && plain(v.slot)}
                </div>
                {plain(v.action ?? v.state)} ·{" "}
                {v.choice && versionName(v.choice)}{" "}
                <Chip>{plain(v.verdict ?? v.state)}</Chip>
                {v.advantage != null && (
                  <span className="num">
                    {" "}
                    {t.grade} · {amount(v.advantage)}
                  </span>
                )}
              </div>
            ))}
            {!timeline.length && statusText(results.state)}
          </div>
        </Panel>
        <Panel title={<a href="#/progress">{r.board} ↗</a>}>
          <Counts rows={q} />
          <p className="eyebrow mt-4">{r.near}</p>
          {near ? (
            <>
              <Identity v={near} /> · {near.clean_sessions}/
              {near.required_sessions}
            </>
          ) : (
            r.empty
          )}
        </Panel>
      </div>
      <Panel title={t.fills}>
        <FillsTable
          fills={(fills.value?.items ?? []).filter(
            (f) =>
              f.sleeve === desk &&
              f.at &&
              istDateString(+f.at) === state.summary?.session,
          )}
          empty={t.noTrades}
        />
      </Panel>
    </div>
  );
}
function History({ desk }: { desk: Desk }) {
  const { stats } = useDeskData();
  return (
    <Panel title={t.history}>
      <Calendar daily={stats.find((s) => s.sleeve === desk)?.daily ?? []} />
    </Panel>
  );
}
export function SleevePage({ desk }: { desk: Desk }) {
  const [tab, set] = useState("money"),
    [state] = useWorkspace(),
    plan = state.summary?.swing_plan;
  return (
    <div className="space-y-4">
      <PageHeader route={paths[desk]} />
      <Tabs
        label={desks[desk]}
        value={tab}
        onChange={set}
        items={Object.entries(t.tabs).map(([value, label]) => ({
          value,
          label,
        }))}
      >
        <TabPanel className="pt-4" value="money">
          <Money desk={desk} />
        </TabPanel>
        <TabPanel className="pt-4" value="execution">
          {desk === "cash_swing" ? (
            <Panel title={t.plan}>
              {plan?.present ? (
                <>
                  {plan.strategy_id
                    ? versionName(plan.strategy_id)
                    : plain(null)}{" "}
                  · {t.pending} {plan.pending} · {t.filled} {plan.filled} ·{" "}
                  {t.abandoned} {plan.orders_total - plan.pending - plan.filled}
                </>
              ) : (
                r.empty
              )}
            </Panel>
          ) : (
            <StrategiesPage desk={desk} />
          )}
        </TabPanel>
        <TabPanel value="history" className="pt-4">
          <History desk={desk} />
        </TabPanel>
      </Tabs>
    </div>
  );
}
