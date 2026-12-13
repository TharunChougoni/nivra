import { useState } from "react";
import { useRead, useRevision } from "../reads";
import {
  desks,
  stages,
  progressText as t,
  versionName,
  plain,
} from "../labels";
import { amount, count, percentPoints } from "../data";
import type {
  Desk,
  Stage,
  Score,
  Version,
  ResearchNight,
  LoadState,
} from "../types";
import { PageHeader } from "../ui/PageHeader";
import { Panel, Chip } from "../ui/primitives";
import { Markdown } from "../ui/Markdown";

export const deskIds = Object.keys(desks) as Desk[];
const stageIds = Object.keys(stages) as Stage[];
const kinds = Object.keys(t.kinds) as (keyof typeof t.kinds)[];
export const series: Record<Desk, import("../charts/theme").SeriesIndex> = {
  options: 4,
  cash_intraday: 1,
  cash_swing: 3,
};
export const colour = (d: Desk) => "var(--c-series-" + series[d] + ")";
export const statusText = (s: LoadState) =>
  s === "error" || s === "unavailable"
    ? t.error
    : s === "loading"
      ? t.loading
      : t.empty;
export function heat(n: number, max: number) {
  return n === 0
    ? "var(--c-raised)"
    : `color-mix(in oklch, var(--c-${n > 0 ? "gain" : "loss"}) ${12 + Math.min(1, Math.abs(n) / (max || 1)) * 40}%, var(--c-surface))`;
}
export function Identity({ v }: { v: Version }) {
  return (
    <span
      className="inline-flex flex-wrap items-center gap-1"
      title={plain(v.reason)}
    >
      <span style={{ color: colour(v.sleeve) }}>
        {versionName(v.version)} {v.slot && plain(v.slot)}
      </span>
      {v.pinned && <Chip tone="accent">{t.pin}</Chip>}
      {v.disabled && <Chip tone="warn">{t.disabled}</Chip>}
    </span>
  );
}
export const closest = (rows: Version[]) =>
  rows
    .filter((v) => v.stage === "candidate" && !v.disabled)
    .sort(
      (a, b) =>
        a.required_sessions -
        a.clean_sessions -
        (b.required_sessions - b.clean_sessions),
    );
export function Funnel({
  night: n,
  running,
}: {
  night: ResearchNight;
  running?: number;
}) {
  const exploreRows = n.explore
    ? Object.entries(n.explore).map(([arena, v]) => [plain(arena), v])
    : kinds.map((k) => [t.kinds[k], n.backtests[k] ?? 0]);
  return (
    <div className="space-y-2">
      <span className="eyebrow">{n.night}</span>
      {[
        [t.turns, n.goal_turns],
        ...exploreRows,
        ...(n.verdicts == null ? [] : [[t.verdicts, n.verdicts]]),
        ...(n.passed_holdout == null ? [] : [[t.holdout, n.passed_holdout]]),
        ...(n.registrations == null ? [] : [[t.registered, n.registrations]]),
        ...(running == null ? [] : [[stages.running, running]]),
      ].map(([label, value]) => (
        <div
          className="flex justify-between border-b border-line-subtle pb-1"
          key={label}
        >
          <span className="text-text-2">{label}</span>
          <b className="num">{value}</b>
        </div>
      ))}
      {n.blocking_reason && (
        <p className="text-warn">
          {t.block} · {plain(n.blocking_reason)}
        </p>
      )}
    </div>
  );
}
function Plan({ night: n }: { night: ResearchNight }) {
  const plan = useRead(
    (a) => a.researchFiles("plans/" + n.night + ".md"),
    n.night,
  );
  return plan.value?.text ? (
    <div className="max-h-80 overflow-auto">
      <Markdown text={plan.value.text} />
    </div>
  ) : (
    <>{statusText(plan.state)}</>
  );
}
export function ProgressPage() {
  const revision = useRevision("agent"),
    p = useRead((a) => a.progress(), revision),
    q = useRead((a) => a.qualification(), revision),
    rows = q.value?.rows ?? [],
    nights = p.value?.nights ?? [],
    n = nights[0],
    max = Math.max(1, ...nights.map((d) => d.backtests.total));
  return (
    <div className="space-y-4">
      <PageHeader route="progress" />
      <div className="grid gap-4 xl:grid-cols-3">
        <Panel title={t.night}>
          {n ? (
            <Funnel
              night={n}
              running={rows.filter((v) => v.stage === "running").length}
            />
          ) : (
            statusText(p.state)
          )}
        </Panel>
        <Panel title={t.history} className="xl:col-span-2">
          <div className="flex flex-wrap gap-4">
            {kinds.map((k, i) => (
              <span key={k} style={{ color: `var(--c-series-${i + 1})` }}>
                ● {t.kinds[k]}
              </span>
            ))}
            <span>+ {t.registered}</span>
          </div>
          <div className="mt-5 flex gap-2 overflow-x-auto">
            {[...nights].reverse().map((d) => (
              <div
                key={d.night}
                className="min-w-9 flex-1 text-center text-caption num"
              >
                <div className="flex h-44 flex-col-reverse overflow-hidden rounded-control bg-raised">
                  {d.explore
                    ? Object.entries(d.explore).map(([arena, v], i) => (
                        <div
                          key={arena}
                          title={plain(arena) + " · " + v}
                          style={{
                            height: ((v ?? 0) * 100) / max + "%",
                            background: `var(--c-series-${(i % 5) + 1})`,
                          }}
                        />
                      ))
                    : kinds.map((k, i) => (
                        <div
                          key={k}
                          title={t.kinds[k] + " · " + (d.backtests[k] ?? 0)}
                          style={{
                            height: ((d.backtests[k] ?? 0) * 100) / max + "%",
                            background: `var(--c-series-${i + 1})`,
                          }}
                        />
                      ))}
                </div>
                <div className="mt-2 text-gain">+{d.registrations ?? 0}</div>
                {d.night.slice(5)}
              </div>
            ))}
          </div>
        </Panel>
      </div>
      <div className="grid gap-4 lg:grid-cols-3">
        <Panel className="lg:col-span-2" title={t.plan} eyebrow={n?.night}>
          {n?.plan_state === "written" ? (
            <>
              <Chip tone="gain">{t.written}</Chip>
              <Plan key={n.night} night={n} />
            </>
          ) : n?.plan_state === "plan_model_unavailable" ? (
            t.unavailable
          ) : n?.plan_state ? (
            t.failed
          ) : (
            statusText(p.state)
          )}
        </Panel>
        <Panel title={t.jobs}>
          {Object.entries(t.states).map(([k, l]) => (
            <div key={k} className="flex justify-between py-1">
              {l}
              <b>{p.value ? (p.value.jobs[k] ?? 0) : "—"}</b>
            </div>
          ))}
        </Panel>
      </div>
      <Panel title={t.board}>
        <div className="overflow-auto">
          <table className="desk-grid">
            <thead>
              <tr>
                <th>{t.sleeve}</th>
                {stageIds.map((k) => (
                  <th key={k}>{stages[k]}</th>
                ))}
              </tr>
            </thead>
            <tbody>
              {deskIds.map((d) => (
                <tr key={d}>
                  <th style={{ color: colour(d) }}>{desks[d]}</th>
                  {stageIds.map((k) => {
                    const vs = rows.filter(
                      (v) => v.sleeve === d && v.stage === k,
                    );
                    return (
                      <td key={k}>
                        <b>{q.value ? vs.length : "—"}</b>
                        {vs.map((v) => (
                          <div
                            className="my-1 rounded-control bg-raised p-2"
                            key={v.version + v.slot}
                          >
                            <Identity v={v} />
                          </div>
                        ))}
                      </td>
                    );
                  })}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </Panel>
      <Panel title={t.near}>
        <div className="overflow-auto">
          <table className="desk-grid">
            <thead>
              <tr>
                {[t.version, t.clean, t.last, t.waiting, t.test].map((h) => (
                  <th key={h}>{h}</th>
                ))}
              </tr>
            </thead>
            <tbody>
              {closest(rows).map((v) => (
                <tr key={v.sleeve + v.version + v.slot}>
                  <td>
                    <Identity v={v} />
                  </td>
                  <td>
                    {v.clean_sessions} / {v.required_sessions}
                  </td>
                  <td>
                    {v.scores[0]?.inconclusive
                      ? plain(v.scores[0].inconclusive)
                      : amount(v.scores[0]?.net_pnl)}
                  </td>
                  <td>
                    {Math.max(0, Math.floor((Date.now() - v.at_ms) / 86400000))}
                  </td>
                  <td>{t.passed}</td>
                </tr>
              ))}
            </tbody>
          </table>
          {!closest(rows).length && statusText(q.state)}
        </div>
      </Panel>
    </div>
  );
}

/** Whether `date` came before the scoreboard first scored `v`. */
function before(v: Version, date: string) {
  return v.first_session == null || date < v.first_session;
}
/** What a scoreboard cell says, for its tooltip and its accessible name. */
function cellText(v: Version, date: string, s?: Score) {
  if (s?.inconclusive) return plain(s.inconclusive);
  if (s) return amount(s.net_pnl);
  return before(v, date) ? t.notYet : t.missing;
}

function detail(s: Score) {
  return [
    [t.net, amount(s.net_pnl)],
    [t.trades, s.trades],
    [t.drawdown, percentPoints(s.drawdown_bps / 100)],
    [t.actions, s.actions],
    [t.refusals, s.refusals],
    [t.failures, s.failures],
    [t.tags, s.regime_tags.map((v) => plain(v)).join(" · ") || "—"],
  ];
}
export function ScoreboardPage() {
  const [filters, set] = useState({
    sleeve: "",
    stage: "",
    sessions: "12",
    cursor: "",
  });
  const [pick, select] = useState<{ v: Version; date: string; s?: Score }>();
  const result = useRead(
      (a) => a.scoreboard(filters),
      JSON.stringify(filters) + useRevision("agent"),
    ),
    b = result.value;
  const max = Math.max(
    1,
    ...(b?.rows ?? []).flatMap((v) =>
      v.scores.map((s) => Math.abs(+s.net_pnl)),
    ),
  );
  const update = (key: string, value: string) => {
    select(undefined);
    set({ ...filters, cursor: "", [key]: value });
  };
  return (
    <div className="space-y-4">
      <PageHeader
        route="scoreboard"
        actions={
          <>
            {(["sleeve", "stage", "sessions"] as const).map((k) => (
              <select
                key={k}
                className="desk-filter"
                aria-label={
                  k === "sessions" ? t.sessions : k === "stage" ? t.any : t.all
                }
                value={filters[k]}
                onChange={(e) => update(k, e.target.value)}
              >
                {Object.entries(
                  k === "sleeve"
                    ? { "": t.all, ...desks }
                    : k === "stage"
                      ? { "": t.any, ...stages }
                      : { 12: 12, 20: 20 },
                ).map(([v, l]) => (
                  <option key={v} value={v}>
                    {l}
                  </option>
                ))}
              </select>
            ))}
          </>
        }
      />
      <Panel
        title={"? " + t.unknown + " · × " + t.breach + " · — " + t.missing}
        actions={
          <>
            <button
              className="desk-filter"
              disabled={!filters.cursor}
              onClick={() =>
                update("cursor", String(Math.max(0, +filters.cursor - 30)))
              }
            >
              {t.prev}
            </button>
            <button
              className="desk-filter"
              disabled={!b?.next}
              onClick={() => update("cursor", b?.next ?? "")}
            >
              {t.next}
            </button>
          </>
        }
      >
        {b?.rows.length ? (
          <div className="overflow-auto">
            <table className="desk-grid">
              <thead>
                <tr>
                  <th>{t.version}</th>
                  {b.sessions.map((d) => (
                    <th key={d}>{d.slice(5)}</th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {b.rows.map((v) => (
                  <tr key={v.sleeve + v.version + v.slot}>
                    <th className="sticky left-0 bg-surface">
                      <div>
                        {desks[v.sleeve]} · <Chip>{stages[v.stage]}</Chip>
                      </div>
                      <Identity v={v} />
                    </th>
                    {b.sessions.map((date) => {
                      const s = v.scores.find((x) => x.session === date);
                      const title = cellText(v, date, s);
                      return (
                        <td key={date}>
                          <button
                            aria-pressed={pick?.date === date && pick.v === v}
                            aria-label={date + " · " + title}
                            title={title}
                            onClick={() => select({ v, date, s })}
                            style={{
                              background:
                                s && !s.inconclusive
                                  ? heat(+s.net_pnl, max)
                                  : undefined,
                            }}
                          >
                            {!s
                              ? before(v, date)
                                ? ""
                                : "—"
                              : s.inconclusive
                                ? "?"
                                : s.breach
                                  ? "×"
                                  : count(s.net_pnl)}
                          </button>
                        </td>
                      );
                    })}
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        ) : (
          statusText(result.state)
        )}
      </Panel>
      {pick && (
        <Panel title={<Identity v={pick.v} />} eyebrow={pick.date}>
          {!pick.s ? (
            cellText(pick.v, pick.date)
          ) : (
            <>
              {pick.s.inconclusive
                ? plain(pick.s.inconclusive)
                : pick.s.breach
                  ? t.breach
                  : null}
              <div className="flex flex-wrap gap-6">
                {detail(pick.s).map(([k, v]) => (
                  <div key={k}>
                    <div className="eyebrow">{k}</div>
                    {v}
                  </div>
                ))}
              </div>
            </>
          )}
        </Panel>
      )}
    </div>
  );
}
