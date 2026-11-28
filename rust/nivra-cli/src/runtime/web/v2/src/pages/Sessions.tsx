import { useWorkspace } from "../app/workspace";
import type { SessionRecord } from "../types";
import {
  amount,
  count,
  datetime,
  fillsFor,
  finance,
  numeric,
  sessionKey,
  sessions,
} from "../data";
import { SESSIONS, SESSION_STATUS_LABELS, plain, reported } from "../labels";
import { PageHeader } from "../ui/PageHeader";
import { Rise, Stagger } from "../ui/motion";
import { Chip, Empty, Facts, Loadable, Panel } from "../ui/primitives";
import { Table } from "../ui/Table";
import { FillsTable, PositionsTable, Signed } from "./shared";

const result = (r: SessionRecord) => {
  const equity = finance(r).equity,
    capital = numeric(r.capital);
  return equity !== null && capital !== null ? equity - capital : null;
};

export function SessionsPage() {
  const [state, app] = useWorkspace();
  const rows = sessions(state, state.meta);
  const record = app.record();
  const key = record ? sessionKey(record) : "";
  const f = finance(record);
  const fills = fillsFor(state, record);
  return (
    <Stagger className="space-y-4">
      <Rise>
        <PageHeader route="sessions" meta={SESSIONS.selectHint} />
      </Rise>
      <Rise>
        <Panel title={SESSIONS.list} flush>
          <Loadable state={state.sessionsState} hasValue={rows.length > 0}>
            <Table<SessionRecord>
              caption={SESSIONS.list}
              rows={rows}
              rowKey={(r) => sessionKey(r)}
              onRowClick={(r) => app.selectSession(sessionKey(r))}
              selected={(r) => sessionKey(r) === key}
              empty={<Empty title={SESSIONS.none} />}
              columns={[
                {
                  key: "date",
                  header: SESSIONS.date,
                  render: (r) => (
                    <span className="inline-flex items-center gap-2">
                      <span className="num font-medium">
                        {r.id?.date ?? plain(null)}
                      </span>
                      {r.current && (
                        <Chip tone="accent">{SESSIONS.current}</Chip>
                      )}
                      {r.stale && <Chip>{SESSIONS.stale}</Chip>}
                    </span>
                  ),
                },
                {
                  key: "status",
                  header: SESSIONS.status,
                  render: (r) => plain(r.status, SESSION_STATUS_LABELS),
                },
                {
                  key: "phase",
                  header: SESSIONS.phase,
                  hideBelow: "md",
                  render: (r) => plain(r.phase),
                },
                {
                  key: "capital",
                  header: SESSIONS.capital,
                  numeric: true,
                  hideBelow: "lg",
                  render: (r) => amount(r.capital),
                },
                {
                  key: "equity",
                  header: SESSIONS.equity,
                  numeric: true,
                  hideBelow: "sm",
                  render: (r) => amount(finance(r).equity),
                },
                {
                  key: "result",
                  header: SESSIONS.result,
                  numeric: true,
                  render: (r) => <Signed value={result(r)} />,
                },
                {
                  key: "positions",
                  header: SESSIONS.positions,
                  numeric: true,
                  hideBelow: "md",
                  render: (r) =>
                    count(r.positions ?? finance(r).positions.length),
                },
                {
                  key: "fills",
                  header: SESSIONS.fills,
                  numeric: true,
                  hideBelow: "sm",
                  render: (r) => count(r.fills ?? r.portfolio?.fills?.length),
                },
              ]}
            />
          </Loadable>
        </Panel>
      </Rise>
      {record && (
        <>
          <div className="grid gap-4 xl:grid-cols-12">
            <Rise className="xl:col-span-4">
              <Panel
                fill
                title={record.id?.date ?? SESSIONS.selected}
                eyebrow={SESSIONS.selected}
              >
                <Facts
                  items={[
                    {
                      label: SESSIONS.status,
                      value: plain(record.status, SESSION_STATUS_LABELS),
                    },
                    { label: SESSIONS.mode, value: plain(record.mode) },
                    {
                      label: SESSIONS.broker,
                      value: reported(record.id?.broker),
                    },
                    {
                      label: SESSIONS.account,
                      value: reported(record.id?.account),
                    },
                    { label: SESSIONS.capital, value: amount(record.capital) },
                    { label: SESSIONS.cash, value: amount(f.cash) },
                    { label: SESSIONS.equity, value: amount(f.equity) },
                    {
                      label: SESSIONS.result,
                      value: <Signed value={result(record)} />,
                    },
                    {
                      label: SESSIONS.asOf,
                      value: datetime(record.as_of_ms ?? record.observed_at_ms),
                    },
                    {
                      label: SESSIONS.provenance,
                      value: plain(record.provenance, SESSION_STATUS_LABELS),
                    },
                  ]}
                />
                <p className="mt-3 text-caption text-text-3">
                  {SESSIONS.tradingControls}
                </p>
              </Panel>
            </Rise>
            <Rise className="xl:col-span-8">
              <Panel fill title={SESSIONS.positions} flush>
                <PositionsTable
                  positions={f.positions}
                  empty={SESSIONS.noPositions}
                />
              </Panel>
            </Rise>
          </div>
          <Rise>
            <Panel title={SESSIONS.fills} flush>
              <FillsTable
                fills={fills ?? []}
                empty={SESSIONS.noFills}
                maxHeight="max-h-[480px]"
              />
            </Panel>
          </Rise>
        </>
      )}
    </Stagger>
  );
}
