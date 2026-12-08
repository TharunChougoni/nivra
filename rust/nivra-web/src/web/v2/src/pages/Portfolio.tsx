import { Check, Circle, X } from "lucide-react";
import { useMemo } from "react";
import { useWorkspace } from "../app/workspace";
import type { Allocation, PlanAction } from "../types";
import {
  amount,
  clock,
  count,
  datetime,
  executionText,
  fillsFor,
  finance,
  numeric,
  plansFor,
} from "../data";
import { STAGES, instrumentIndex, modeOf, orderTracks } from "../model";
import type { InstrumentRecord, OrderTrack, StageState } from "../model";
import {
  ALLOCATION_REASONS,
  FILL_TEXT,
  PORTFOLIO,
  STAGE_LABELS,
  STAGE_STATE_LABELS,
  instrumentName,
  plain,
  sleeveLabel,
} from "../labels";
import { cn } from "../ui/cn";
import { Hash } from "../ui/controls";
import { PageHeader } from "../ui/PageHeader";
import { Rise, Stagger } from "../ui/motion";
import {
  Chip,
  Empty,
  Facts,
  Loadable,
  Panel,
  Stat,
  StatusMark,
} from "../ui/primitives";
import { Table } from "../ui/Table";
import {
  FillsTable,
  PositionsTable,
  RiskPanel,
  Side,
  price,
} from "./shared";

function StageMark({ state, label }: { state: StageState; label: string }) {
  const title = `${label}: ${STAGE_STATE_LABELS[state]}`;
  return (
    <span title={title} className="flex flex-col items-center gap-1">
      <span
        role="img"
        aria-label={title}
        className={cn(
          "inline-flex size-5 items-center justify-center rounded-full border",
          state === "done" && "border-gain/50 bg-gain-soft text-gain",
          state === "failed" && "border-loss/50 bg-loss-soft text-loss",
          state === "simulated" &&
            "border-dashed border-accent-line text-accent",
          state === "pending" && "border-dashed border-line-strong text-text-3",
          state === "absent" && "border-line-subtle text-text-4",
        )}
      >
        {state === "done" && <Check aria-hidden className="size-3" />}
        {state === "failed" && <X aria-hidden className="size-3" />}
        {state === "simulated" && (
          <Circle aria-hidden className="size-2 fill-current" />
        )}
      </span>
    </span>
  );
}

const STAGE_GRID =
  "grid grid-cols-[repeat(5,52px)] sm:grid-cols-[repeat(5,76px)]";

function OrderRow({ track, name }: { track: OrderTrack; name: string }) {
  return (
    <li className="grid gap-3 px-4 py-3 sm:grid-cols-[minmax(0,1fr)_auto] sm:items-center">
      <div className="min-w-0">
        <div className="flex items-center gap-2 text-body">
          <Side buy={track.side === null ? null : track.side === "buy"} />
          <span className="truncate font-medium text-text">{name}</span>
          <span className="num text-caption text-text-3">
            {clock(track.at_ms)}
          </span>
        </div>
        <p className="mt-0.5 truncate text-dense text-text-3">
          {plain(track.outcome)}
        </p>
      </div>
      <ol className={STAGE_GRID} aria-label={name}>
        {STAGES.map((stage, i) => (
          <li key={stage} className="relative flex justify-center">
            {i > 0 && (
              <span
                aria-hidden
                className={cn(
                  "absolute top-1/2 right-[calc(50%+12px)] h-px w-[calc(100%-24px)]",
                  track.stages[stage] === "absent"
                    ? "bg-line-subtle"
                    : "bg-line-strong",
                )}
              />
            )}
            <span className="relative">
              <StageMark
                state={track.stages[stage]}
                label={STAGE_LABELS[stage]}
              />
            </span>
          </li>
        ))}
      </ol>
    </li>
  );
}

function PlanActionRow({
  row,
  decision,
  execution,
  index,
}: {
  row: PlanAction;
  decision: string | null;
  execution: string | null;
  index: Map<string, InstrumentRecord>;
}) {
  const accepted = row.reason === "accepted";
  return (
    <li className="space-y-1 px-4 py-3">
      <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-body">
        <Side buy={row.action?.side ? row.action.side === "buy" : null} />
        <span className="num text-text">
          {count(row.units ?? row.action?.units)}
        </span>
        <span className="font-medium text-text">
          {instrumentName(row.action?.instrument_key, index)}
        </span>
        {row.action?.max_price != null && (
          <span className="num text-dense text-text-3">
            {PORTFOLIO.maxPrice} {price(row.action.max_price)}
          </span>
        )}
        <span className="ml-auto flex items-center gap-2">
          <StatusMark
            status={!row.reason ? "pending" : accepted ? "ok" : "fault"}
          >
            {plain(row.reason)}
          </StatusMark>
        </span>
      </div>
      {row.action?.rationale && (
        <p className="text-dense text-text-2">{row.action.rationale}</p>
      )}
      {execution && (
        <p className="text-caption text-text-3">
          {PORTFOLIO.verdict}: {execution}
          {decision && <span className="sr-only"> {decision}</span>}
        </p>
      )}
    </li>
  );
}

const budgetOf = (used: unknown, budgets: unknown) => {
  const u =
    used && typeof used === "object"
      ? numeric((used as Record<string, unknown>).decisions)
      : null;
  const b =
    budgets && typeof budgets === "object"
      ? numeric((budgets as Record<string, unknown>).decisions_per_day)
      : null;
  return u === null
    ? plain(null)
    : b === null
      ? count(u)
      : `${count(u)} of ${count(b)}`;
};

export function PortfolioPage() {
  const [state, app] = useWorkspace();
  const record = app.record();
  const current = record?.current === true;
  const p = record?.portfolio;
  const f = finance(record);
  const mode = modeOf(state.meta, state.summary);
  const fills = fillsFor(state, record);
  const plans = plansFor(state, record);
  const index = useMemo(
    () =>
      instrumentIndex({
        positions: f.positions,
        fills,
        scanner: state.scanner?.items ?? null,
      }),
    [f.positions, fills, state.scanner],
  );
  const tracks = useMemo(
    () => orderTracks(plans, fills, mode),
    [plans, fills, mode.kind],
  );
  const execution = Array.isArray(plans?.execution) ? plans.execution : [];
  const decision = plans?.planner?.decision_id ?? null;
  const allocations = Array.isArray(p?.allocations) ? p.allocations : [];
  const book = p?.stopped
    ? PORTFOLIO.stopped
    : p?.halted
      ? PORTFOLIO.halted
      : p?.closed
        ? PORTFOLIO.closed
        : p
          ? PORTFOLIO.open
          : plain(null);

  return (
    <Stagger className="space-y-4">
      <Rise>
        <PageHeader
          route="portfolio"
          actions={
            <>
              <Chip tone={p?.stopped || p?.halted ? "loss" : "neutral"}>
                {PORTFOLIO.book}: {book}
              </Chip>
              {p?.model_led && <Chip tone="accent">{PORTFOLIO.modelLed}</Chip>}
            </>
          }
        />
      </Rise>
      <Rise>
        <section className="grid grid-cols-2 gap-px overflow-hidden rounded-panel border border-line bg-line-subtle md:grid-cols-3 xl:grid-cols-6">
          {[
            { label: PORTFOLIO.capital, value: amount(record?.capital) },
            { label: PORTFOLIO.equity, value: amount(f.equity) },
            { label: PORTFOLIO.cash, value: amount(f.cash) },
            { label: PORTFOLIO.highWater, value: amount(p?.high_water) },
            { label: PORTFOLIO.fees, value: amount(f.fees) },
            {
              label: PORTFOLIO.fills,
              value: count(p?.fills_count ?? record?.fills ?? fills?.length),
            },
          ].map((s) => (
            <Stat
              key={s.label}
              className="bg-surface p-4"
              size="title"
              label={s.label}
              value={s.value}
            />
          ))}
        </section>
      </Rise>
      <Rise>
        <RiskPanel
          risk={p?.risk ?? (current ? state.summary?.risk : undefined)}
        />
      </Rise>
      <Rise>
        <Panel title={PORTFOLIO.positions} flush>
          <Loadable
            state={current ? state.portfolioState : "ready"}
            hasValue={f.positionsKnown}
          >
            <PositionsTable
              positions={f.positions}
              detailed
              empty={PORTFOLIO.noPositions}
            />
          </Loadable>
        </Panel>
      </Rise>
      <div className="grid gap-4 xl:grid-cols-2">
        <Rise>
          <Panel fill title={PORTFOLIO.orders} flush>
            <p className="px-4 pt-3 text-caption text-text-3">
              {PORTFOLIO.ordersHint}
            </p>
            <div
              className="mt-2 hidden justify-end border-b border-line-subtle px-4 pb-2 sm:flex"
              aria-hidden
            >
              <div className={STAGE_GRID}>
                {STAGES.map((s) => (
                  <span
                    key={s}
                    className="truncate text-center text-caption text-text-3"
                  >
                    {STAGE_LABELS[s]}
                  </span>
                ))}
              </div>
            </div>
            {tracks.length ? (
              <ul className="max-h-[560px] divide-y divide-line-subtle overflow-y-auto">
                {tracks.map((t, i) => (
                  <OrderRow
                    key={`${t.decisionId}-${t.instrument}-${i}`}
                    track={t}
                    name={instrumentName(t.instrument, index)}
                  />
                ))}
              </ul>
            ) : (
              <Empty title={PORTFOLIO.noOrders} />
            )}
          </Panel>
        </Rise>
        <Rise>
          <Panel fill title={PORTFOLIO.plans} flush>
            <Loadable
              state={current ? state.plansState : "ready"}
              hasValue={!!plans}
            >
              {plans ? (
                <>
                  <div className="px-4 pt-2">
                    <Facts
                      columns={2}
                      items={[
                        {
                          label: PORTFOLIO.planner,
                          value: plain(plans.planner?.status),
                        },
                        {
                          label: PORTFOLIO.decision,
                          value: <Hash value={decision} />,
                        },
                        {
                          label: PORTFOLIO.pending,
                          value: count(plans.planner?.pending_events),
                        },
                        {
                          label: PORTFOLIO.budget,
                          value: budgetOf(
                            plans.planner?.budget_used,
                            plans.planner?.budgets,
                          ),
                        },
                      ]}
                    />
                  </div>
                  {plans.actions?.length ? (
                    <ul className="mt-2 divide-y divide-line-subtle border-t border-line-subtle">
                      {plans.actions.map((row, i) => (
                        <PlanActionRow
                          key={row.index ?? i}
                          row={row}
                          decision={decision}
                          index={index}
                          execution={executionText(
                            execution.find(
                              (e) =>
                                e.decision_id === decision &&
                                e.index === row.index,
                            ),
                          )}
                        />
                      ))}
                    </ul>
                  ) : (
                    <Empty title={PORTFOLIO.noPlan} />
                  )}
                  {plans.note && (
                    <p className="border-t border-line-subtle px-4 py-3 text-caption text-text-3">
                      {plans.note}
                    </p>
                  )}
                </>
              ) : (
                <Empty title={PORTFOLIO.noPlan} />
              )}
            </Loadable>
          </Panel>
        </Rise>
      </div>
      <Rise>
        <Panel
          title={current ? PORTFOLIO.fillsTitle : PORTFOLIO.archivedFills}
          flush
        >
          <Loadable
            state={current ? state.fillsState : "ready"}
            hasValue={fills !== null}
          >
            <FillsTable
              fills={fills ?? []}
              empty={FILL_TEXT.none}
              maxHeight="max-h-[480px]"
            />
          </Loadable>
        </Panel>
      </Rise>
      <Rise>
        <Panel title={PORTFOLIO.allocations} flush>
          <Table<Allocation>
            caption={PORTFOLIO.allocations}
            rows={allocations}
            rowKey={(a, i) => `${a.sleeve}-${a.at_ms}-${i}`}
            empty={<Empty title={PORTFOLIO.noAllocations} />}
            columns={[
              {
                key: "at",
                header: PORTFOLIO.allocationTime,
                render: (a) =>
                  a.at_ms > 0 ? datetime(a.at_ms) : plain("session_start"),
              },
              {
                key: "sleeve",
                header: PORTFOLIO.sleeve,
                render: (a) => sleeveLabel(a.sleeve),
              },
              {
                key: "amount",
                header: PORTFOLIO.amount,
                numeric: true,
                render: (a) => amount(a.amount),
              },
              {
                key: "reason",
                header: PORTFOLIO.reason,
                render: (a) => plain(a.reason, ALLOCATION_REASONS),
              },
            ]}
          />
        </Panel>
      </Rise>
    </Stagger>
  );
}
