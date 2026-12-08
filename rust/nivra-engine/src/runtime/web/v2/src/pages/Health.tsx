import { useWorkspace } from "../app/workspace";
import { useRead, useRevision } from "../reads";
import type {
  HealthResponse,
  KeyHealth,
  LaneBudget,
  OperationalHealth,
} from "../types";
import { amount, count, datetime, numeric, percentPoints, usd } from "../data";
import {
  ageLabel,
  alertStoreLabel,
  calendarOutsideLabel,
  calendarSource,
  controllerLivenessFrom,
  coverageLabel,
  daysRemaining,
  exchangeDate,
  failureCategory,
  freshness,
  isVerifiedCalendarSource,
  keyFamilySummary,
  keyHealthHeadline,
  lastCompletedAt,
  livenessLabel,
  metric,
  operationalHealthPresence,
  operationalHealthState,
  yesNo,
} from "../operational";
import { HEALTH, laneLabel, plain, reported } from "../labels";
import { PageHeader } from "../ui/PageHeader";
import { Rise, Stagger } from "../ui/motion";
import {
  Empty,
  Facts,
  Loadable,
  Meter,
  Panel,
  StatusMark,
} from "../ui/primitives";
import type { Status } from "../ui/primitives";
import { Table } from "../ui/Table";
import { AlertList, RiskPanel, Signed, span } from "./shared";

const statusOf = (value: unknown): Status => {
  const v = String(value ?? "").toLowerCase();
  if (!v) return "idle";
  if (
    [
      "ready",
      "ok",
      "healthy",
      "live",
      "running",
      "available",
      "complete",
      "completed",
    ].includes(v)
  )
    return "ok";
  if (/fail|error|stale|malformed|unreadable|halt|stop|missing/.test(v))
    return "fault";
  if (/partial|degraded|unknown|warn|expir|future|fallback/.test(v))
    return "warn";
  return "info";
};

/** A silent key is worse than a stale one: it never spoke at all. */
const keyHealthStatus = (value?: KeyHealth | null): Status =>
  value?.state === "silent"
    ? "fault"
    : value?.state === "stale"
      ? "warn"
      : value?.state === "live"
        ? "ok"
        : "idle";

function Calendar({ op }: { op: OperationalHealth }) {
  const c = op.calendar;
  if (!c) return <p className="text-dense text-text-3">{plain(null)}</p>;
  const outside = c.covered === false || c.requested_session_covered === false;
  return (
    <div className="space-y-2">
      <StatusMark
        status={
          c.expired || outside
            ? "fault"
            : c.expiring
              ? "warn"
              : c.covered
                ? "ok"
                : "idle"
        }
      >
        {outside ? calendarOutsideLabel(c) : coverageLabel(c.covered)}
        {c.days_remaining != null && ` · ${daysRemaining(c.days_remaining)}`}
      </StatusMark>
      {(c.expiring || c.expired) && (
        <p className="text-dense text-text-2">
          {c.expired ? HEALTH.expired : HEALTH.expiring}
        </p>
      )}
      <Facts
        items={[
          {
            label: HEALTH.calendarSource,
            value: calendarSource(c.source),
            tone:
              c.source != null && !isVerifiedCalendarSource(c.source)
                ? "warn"
                : undefined,
          },
          {
            label: HEALTH.coveredRange,
            value: `${exchangeDate(c.covered_from)} – ${exchangeDate(c.covered_to)}`,
          },
          {
            label: HEALTH.today,
            value: exchangeDate(c.current_operational_date),
          },
          {
            label: HEALTH.requested,
            value: `${exchangeDate(c.requested_session)} · ${coverageLabel(c.requested_session_covered)}`,
          },
          {
            label: HEALTH.historical,
            value: `${exchangeDate(c.historical_session)} · ${coverageLabel(c.historical_session_covered)}`,
          },
          {
            label: HEALTH.warningBasis,
            value: HEALTH.warningDays(c.expiry_warning_days),
          },
        ]}
      />
    </div>
  );
}

function AlertTransport({ op }: { op: OperationalHealth }) {
  const a = op.alert_transport;
  if (!a) return <p className="text-dense text-text-3">{plain(null)}</p>;
  const k = a.counts;
  return (
    <div className="space-y-2">
      <StatusMark status={statusOf(a.status)}>
        {alertStoreLabel(a.status)}
      </StatusMark>
      <div className="grid grid-cols-3 gap-3 py-1">
        {[
          [HEALTH.queued, k?.queued],
          [HEALTH.retrying, k?.retrying],
          [HEALTH.accepted, k?.transport_accepted],
          [HEALTH.dead, k?.dead],
          [HEALTH.dropped, k?.dropped],
          [HEALTH.inFlight, k?.in_flight_or_transport_error],
        ].map(([label, value]) => (
          <div key={String(label)}>
            <div className="text-caption text-text-3">{label}</div>
            <div className="num text-title text-text">{metric(value)}</div>
          </div>
        ))}
      </div>
      <Facts
        items={[
          {
            label: HEALTH.lastAccepted,
            value: datetime(a.last_accepted_at_ms),
          },
          {
            label: HEALTH.lastFailure,
            value: a.last_failure_at_ms
              ? `${datetime(a.last_failure_at_ms)} · ${failureCategory(a.last_failure_category)}`
              : plain(null),
            tone: a.last_failure_at_ms ? "warn" : undefined,
          },
          {
            label: HEALTH.window,
            value:
              a.retention_window_seconds != null
                ? span(a.retention_window_seconds * 1000)
                : plain(null),
          },
          { label: HEALTH.guarantee, value: yesNo(a.delivery_guarantee) },
        ]}
      />
    </div>
  );
}

export function OperationalPanel({
  summary,
  health,
  now,
}: {
  summary: { operational_health?: unknown } | null;
  health: { operational_health?: unknown } | null;
  now: number;
}) {
  const value = operationalHealthPresence(summary, health);
  const presence = operationalHealthState(value);
  if (presence === "missing") return <Empty title={HEALTH.opMissing} />;
  if (presence === "unsupported") return <Empty title={HEALTH.opUnsupported} />;
  const op = value as OperationalHealth;
  const fresh = freshness(op.captured_at_ms, now);
  return (
    <div className="space-y-4">
      <StatusMark
        status={
          fresh.state === "recent"
            ? "ok"
            : fresh.state === "aging"
              ? "warn"
              : fresh.state === "unknown"
                ? "idle"
                : "fault"
        }
      >
        {fresh.label} · {fresh.detail}
      </StatusMark>
      <div className="grid gap-6 lg:grid-cols-2">
        <section>
          <h3 className="eyebrow mb-2">{HEALTH.calendar}</h3>
          <Calendar op={op} />
        </section>
        <section>
          <h3 className="eyebrow mb-2">{HEALTH.alerts}</h3>
          <AlertTransport op={op} />
        </section>
      </div>
    </div>
  );
}

function Budgets({ roles }: { roles: LaneBudget[] }) {
  return (
    <Table<LaneBudget>
      caption={HEALTH.budgets}
      rows={roles}
      rowKey={(r) => r.role}
      empty={<Empty title={HEALTH.noBudgets} />}
      columns={[
        {
          key: "lane",
          header: HEALTH.lane,
          render: (r) => (
            <div>
              <div className="font-medium text-text">{laneLabel(r.role)}</div>
              <div className="text-caption text-text-3">
                {[r.model, r.provider].filter(Boolean).join(" · ") ||
                  plain(null)}
              </div>
            </div>
          ),
          className: "py-2",
        },
        {
          key: "status",
          header: HEALTH.status,
          hideBelow: "md",
          render: (r) => (
            <StatusMark
              status={r.enabled === false ? "idle" : statusOf(r.status)}
            >
              {plain(r.status)}
            </StatusMark>
          ),
        },
        {
          key: "calls",
          header: HEALTH.calls,
          render: (r) => {
            const used = numeric(r.current_usage),
              cap = numeric(r.daily_call_budget);
            return (
              <div className="w-36 space-y-1">
                <div className="num flex justify-between text-caption">
                  <span
                    className={
                      used !== null && cap !== null && used > cap
                        ? "text-warn"
                        : "text-text-2"
                    }
                  >
                    {count(used)}
                  </span>
                  <span className="text-text-3">{count(cap)}</span>
                </div>
                <Meter
                  value={used}
                  max={cap}
                  tone={
                    used !== null && cap !== null && used > cap
                      ? "warn"
                      : "accent"
                  }
                  label={`${laneLabel(r.role)} ${HEALTH.calls}`}
                />
              </div>
            );
          },
        },
        {
          key: "cost",
          header: HEALTH.cost,
          numeric: true,
          render: (r) => (
            <span>
              {usd(r.current_cost_usd)}{" "}
              <span className="text-text-3">/ {usd(r.daily_cost_usd)}</span>
            </span>
          ),
        },
      ]}
    />
  );
}

export function HealthPage() {
  const [state] = useWorkspace();
  const healthRead = useRead<HealthResponse>(
    (api) => api.health(),
    useRevision("health"),
  );
  const alertsRead = useRead(
    (api) => api.alerts({ limit: 100 }),
    useRevision("alerts"),
  );
  const h = healthRead.value;
  const s = h ?? state.summary;
  const now = Date.now();
  const r = s?.readiness;
  const feed = s?.market_feed;
  const history = s?.history_preparation ?? r?.history;
  const liveness = controllerLivenessFrom(h);
  const attribution = h?.activity_attribution;
  const fin = attribution?.financials,
    turn = attribution?.turnover,
    dd = attribution?.drawdown;
  const modelInit = h?.model_initialization as
    { status?: string } | null | undefined;

  return (
    <Stagger className="space-y-4">
      <Rise>
        <PageHeader route="health" />
      </Rise>
      <div className="grid gap-4 md:grid-cols-2 xl:grid-cols-4">
        <Rise>
          <Panel fill title={HEALTH.readiness}>
            <StatusMark status={statusOf(r?.status)} className="text-body">
              {plain(r?.status)}
            </StatusMark>
            <Facts
              className="mt-2"
              items={[
                { label: HEALTH.reason, value: plain(r?.reason) },
                {
                  label: HEALTH.lifecycle,
                  value: `${plain(r?.lifecycle?.status)} · ${plain(r?.lifecycle?.reason)}`,
                },
                { label: HEALTH.models, value: plain(modelInit?.status) },
                { label: HEALTH.checked, value: datetime(r?.checked_at_ms) },
              ]}
            />
          </Panel>
        </Rise>
        <Rise>
          <Panel fill title={HEALTH.feed}>
            <StatusMark status={statusOf(feed?.state)} className="text-body">
              {plain(feed?.state)}
            </StatusMark>
            <Facts
              className="mt-2"
              items={[
                {
                  label: HEALTH.lastTick,
                  value: ageLabel(feed?.last_tick_age_ms),
                },
                { label: HEALTH.feedMode, value: plain(feed?.mode) },
                { label: HEALTH.cachedKeys, value: count(feed?.cached_keys) },
                {
                  label: HEALTH.depthStream,
                  value: plain(feed?.sockets?.full?.state),
                },
                {
                  label: HEALTH.depthQuotes,
                  value: `${count(feed?.sockets?.full?.fresh_keys)} / ${count(feed?.sockets?.full?.keys)}`,
                },
                { label: HEALTH.reconnects, value: count(feed?.reconnects) },
                {
                  label: HEALTH.fallback,
                  value:
                    typeof feed?.fallback === "string"
                      ? plain(feed.fallback)
                      : yesNo(feed?.fallback),
                },
                {
                  label: HEALTH.oldestScan,
                  value: ageLabel(s?.oldest_scan_age_ms),
                },
              ]}
            />
            <div className="mt-3 space-y-1">
              <StatusMark status={keyHealthStatus(feed?.key_health)}>
                {HEALTH.keyFreshness}:{" "}
                {keyHealthHeadline(feed?.key_health) ?? plain(null)}
              </StatusMark>
              {keyFamilySummary(feed?.key_health) && (
                <p className="text-caption text-text-3">
                  {HEALTH.keyQuietFamilies}:{" "}
                  {keyFamilySummary(feed?.key_health)}
                </p>
              )}
              {feed?.key_health?.silent_since_ms != null && (
                <p className="text-caption text-text-3">
                  {HEALTH.keySilentSince}{" "}
                  {datetime(feed.key_health.silent_since_ms)} ·{" "}
                  {ageLabel(feed.key_health.silent_age_ms)}
                </p>
              )}
              {feed?.key_health?.silent_since_ms == null &&
                feed?.key_health?.stale_since_ms != null && (
                  <p className="text-caption text-text-3">
                    {HEALTH.keyStaleSince}{" "}
                    {datetime(feed.key_health.stale_since_ms)} ·{" "}
                    {ageLabel(feed.key_health.stale_age_ms)}
                  </p>
                )}
              {feed?.key_health && (
                <p className="text-caption text-text-3">
                  {HEALTH.keyHealthBasis}
                </p>
              )}
            </div>
            {feed?.reason && (
              <p className="mt-2 text-caption text-text-3">
                {plain(feed.reason)}
              </p>
            )}
          </Panel>
        </Rise>
        <Rise>
          <Panel fill title={HEALTH.history}>
            <StatusMark
              status={statusOf(history?.status)}
              className="text-body"
            >
              {plain(history?.status)}
            </StatusMark>
            <div className="mt-3 space-y-1.5">
              <div className="num flex justify-between text-dense">
                <span className="text-text-3">{HEALTH.readyInstruments}</span>
                <span className="text-text">
                  {count(history?.ready_instruments)} /{" "}
                  {count(history?.instruments)}
                </span>
              </div>
              <Meter
                value={numeric(history?.ready_instruments)}
                max={numeric(history?.instruments)}
                tone="gain"
                label={HEALTH.readyInstruments}
              />
            </div>
            <Facts
              className="mt-2"
              items={[
                {
                  label: HEALTH.target,
                  value: reported(history?.target_session),
                },
                {
                  label: HEALTH.failure,
                  value: history?.failure ? plain(history.failure) : "—",
                  tone: history?.failure ? "loss" : undefined,
                },
              ]}
            />
          </Panel>
        </Rise>
        <Rise>
          <Panel fill title={HEALTH.controller}>
            <Loadable state={healthRead.state} hasValue={!!h}>
              <StatusMark
                status={statusOf(liveness?.status)}
                className="text-body"
              >
                {livenessLabel(liveness?.status)}
              </StatusMark>
              <Facts
                className="mt-2"
                items={[
                  { label: HEALTH.age, value: ageLabel(liveness?.age_ms) },
                  {
                    label: HEALTH.maxAge,
                    value: ageLabel(liveness?.max_age_ms),
                  },
                  {
                    label: HEALTH.lastLoop,
                    value: datetime(
                      lastCompletedAt(liveness, s?.operational_health),
                    ),
                  },
                  {
                    label: HEALTH.generation,
                    value: count(liveness?.loop_generation),
                  },
                  { label: HEALTH.bookState, value: plain(h?.book?.health) },
                  ...(h?.book?.read_failure_reason
                    ? [
                        {
                          label: HEALTH.readFailure,
                          value: plain(h.book.read_failure_reason),
                          tone: "loss" as const,
                        },
                      ]
                    : []),
                ]}
              />
            </Loadable>
          </Panel>
        </Rise>
      </div>
      <Rise>
        <Panel title={HEALTH.operational}>
          <OperationalPanel
            summary={state.summary}
            health={h ?? null}
            now={now}
          />
        </Panel>
      </Rise>
      <div className="grid gap-4 xl:grid-cols-12">
        <Rise className="xl:col-span-7">
          <Panel fill title={HEALTH.budgets} flush>
            <Loadable state={healthRead.state} hasValue={!!h}>
              <Budgets roles={h?.readiness?.models?.roles ?? []} />
            </Loadable>
          </Panel>
        </Rise>
        <Rise className="xl:col-span-5">
          <Panel fill title={HEALTH.services}>
            <Loadable state={healthRead.state} hasValue={!!h}>
              <Facts
                items={[
                  {
                    label: HEALTH.retention,
                    value: `${plain(h?.retention && (h.retention as { status?: string }).status)}`,
                  },
                  {
                    label: HEALTH.telemetry,
                    value: plain(h?.independent_telemetry?.status),
                  },
                  {
                    label: HEALTH.researchTasks,
                    value: plain(s?.research_tasks?.status),
                  },
                ]}
              />
              <p className="mt-2 text-caption text-text-3">
                {[
                  h?.retention && (h.retention as { reason?: string }).reason,
                  h?.independent_telemetry?.reason,
                ]
                  .filter(Boolean)
                  .map((v) => plain(v))
                  .join(". ")}
              </p>
            </Loadable>
          </Panel>
        </Rise>
      </div>
      <Rise>
        <RiskPanel risk={s?.risk} />
      </Rise>
      {attribution && (
        <Rise>
          <Panel title={HEALTH.attribution} eyebrow={attribution.session}>
            <div className="grid gap-6 lg:grid-cols-3">
              <Facts
                items={[
                  {
                    label: HEALTH.realized,
                    value: <Signed value={numeric(fin?.realized_pnl)} />,
                  },
                  {
                    label: HEALTH.marked,
                    value: <Signed value={numeric(fin?.marked_pnl)} />,
                  },
                  {
                    label: HEALTH.gross,
                    value: <Signed value={numeric(fin?.gross_profit)} />,
                  },
                  { label: HEALTH.totalFees, value: amount(fin?.total_fees) },
                  {
                    label: HEALTH.slippage,
                    value: amount(fin?.total_slippage),
                  },
                  {
                    label: HEALTH.net,
                    value: <Signed value={numeric(fin?.net_after_cost_pnl)} />,
                  },
                ]}
              />
              <Facts
                items={[
                  {
                    label: HEALTH.notional,
                    value: amount(turn?.notional_traded),
                  },
                  {
                    label: HEALTH.turnoverRatio,
                    value: HEALTH.ratio(turn?.turnover_ratio),
                  },
                  {
                    label: HEALTH.feeDrag,
                    value: HEALTH.bp(turn?.fee_drag_bps),
                  },
                  {
                    label: HEALTH.slipDrag,
                    value: HEALTH.bp(turn?.slippage_drag_bps),
                  },
                  {
                    label: HEALTH.costDrag,
                    value: HEALTH.bp(turn?.total_cost_drag_bps),
                  },
                ]}
              />
              <div>
                <Facts
                  items={[
                    {
                      label: HEALTH.highWater,
                      value: amount(dd?.high_water_mark),
                    },
                    {
                      label: HEALTH.currentDd,
                      value: amount(dd?.current_drawdown),
                    },
                    {
                      label: HEALTH.maxDd,
                      value: `${amount(dd?.max_drawdown)} · ${percentPoints(dd?.max_drawdown_pct)}`,
                    },
                    {
                      label: HEALTH.ddDuration,
                      value:
                        dd?.max_drawdown_duration_ms != null
                          ? span(dd.max_drawdown_duration_ms)
                          : plain(null),
                    },
                  ]}
                />
                {attribution.drawdown_coverage?.complete === false && (
                  <p className="mt-2 text-caption text-text-3">
                    {HEALTH.ddIncomplete}{" "}
                    {plain(attribution.drawdown_coverage.reason).toLowerCase()}.
                  </p>
                )}
              </div>
            </div>
          </Panel>
        </Rise>
      )}
      <Rise>
        <Panel title={HEALTH.alertList} flush>
          <Loadable state={alertsRead.state} hasValue={!!alertsRead.value}>
            <AlertList
              alerts={alertsRead.value?.items ?? []}
              empty={HEALTH.noAlerts}
            />
          </Loadable>
        </Panel>
      </Rise>
    </Stagger>
  );
}
