import { Download, FileJson, Play } from "lucide-react";
import { useState } from "react";
import { useWorkspace } from "../app/workspace";
import { ApiError } from "../api";
import type { Point, ReplayResult } from "../types";
import { amount, clock, count, numeric } from "../data";
import { BACKTEST, plain, reported } from "../labels";
import { TimeChart } from "../charts/TimeChart";
import { cn } from "../ui/cn";
import { Hash } from "../ui/controls";
import { PageHeader } from "../ui/PageHeader";
import { Rise, Stagger } from "../ui/motion";
import {
  Button,
  Chip,
  Empty,
  Facts,
  Panel,
  Stat,
  StatusMark,
} from "../ui/primitives";
import { Signed, compactInr } from "./shared";

const MANIFEST_MAX = 512 * 1024;
const EVENTS_MAX = 4 * 1024 * 1024;
const bytes = (text: string) => new TextEncoder().encode(text).length;

interface Stored extends ReplayResult {
  id: number;
  at: number;
}

function Field({
  id,
  label,
  hint,
  value,
  onChange,
  rows,
}: {
  id: string;
  label: string;
  hint: string;
  value: string;
  onChange: (v: string) => void;
  rows: number;
}) {
  return (
    <div className="space-y-1.5">
      <div className="flex items-baseline justify-between gap-3">
        <label htmlFor={id} className="text-dense font-medium text-text-2">
          {label}
        </label>
        <span className="num text-caption text-text-4">
          {count(bytes(value))} B
        </span>
      </div>
      <textarea
        id={id}
        value={value}
        onChange={(e) => onChange(e.target.value)}
        rows={rows}
        spellCheck={false}
        aria-describedby={`${id}-hint`}
        className="block w-full resize-y rounded-control border border-line bg-bg px-3 py-2 font-mono text-caption leading-5 text-text-2 outline-none transition-colors duration-[120ms] focus:border-accent-line"
      />
      <p id={`${id}-hint`} className="text-caption text-text-3">
        {hint}
      </p>
    </div>
  );
}

export function BacktestPage() {
  const [, app] = useWorkspace();
  const [manifest, setManifest] = useState("");
  const [events, setEvents] = useState("");
  const [label, setLabel] = useState<string | null>(null);
  const [busy, setBusy] = useState<"example" | "run" | null>(null);
  const [error, setError] = useState("");
  const [reports, setReports] = useState<Stored[]>([]);
  const [shown, setShown] = useState<number | null>(null);
  const report = reports.find((r) => r.id === shown) ?? reports[0] ?? null;

  async function loadExample() {
    setBusy("example");
    setError("");
    try {
      const example = await app.api.example();
      setManifest(JSON.stringify(example.manifest, null, 2));
      setEvents(example.events);
      setLabel(example.label ?? BACKTEST.synthetic);
    } catch (e) {
      setError(
        BACKTEST.errors[e instanceof ApiError ? e.code : ""] ??
          BACKTEST.errors.replay_unavailable,
      );
    } finally {
      setBusy(null);
    }
  }

  async function run() {
    setError("");
    if (bytes(manifest) > MANIFEST_MAX)
      return setError(
        BACKTEST.tooLarge(BACKTEST.manifest.toLowerCase(), "512 KiB"),
      );
    if (bytes(events) > EVENTS_MAX)
      return setError(
        BACKTEST.tooLarge(BACKTEST.events.toLowerCase(), "4 MiB"),
      );
    try {
      JSON.parse(manifest);
    } catch {
      return setError(BACKTEST.invalidJson);
    }
    setBusy("run");
    try {
      const result = await app.api.replay({ manifest, events });
      const stored: Stored = {
        ...result,
        synthetic: label !== null,
        label: label ?? undefined,
        id: Date.now(),
        at: Date.now(),
      };
      setReports((list) => [stored, ...list].slice(0, 10));
      setShown(stored.id);
    } catch (e) {
      const code = e instanceof ApiError ? e.code : "replay_unavailable";
      setError(BACKTEST.errors[code] ?? plain(code));
    } finally {
      setBusy(null);
    }
  }

  function download(r: Stored) {
    const blob = new Blob([JSON.stringify(r, null, 2)], {
      type: "application/json",
    });
    const url = URL.createObjectURL(blob);
    const a = Object.assign(document.createElement("a"), {
      href: url,
      download: `nivra-replay-${r.report?.session ?? "report"}-${r.id}.json`,
    });
    a.click();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }

  const curve: Point[] = (report?.equity_curve ?? [])
    .map((p) => ({ at: p.at, value: numeric(p.equity) }))
    .filter((p) => p.value !== null);

  return (
    <Stagger className="space-y-4">
      <Rise>
        <PageHeader route="backtest" />
      </Rise>
      <div className="grid gap-4 xl:grid-cols-12">
        <Rise className="xl:col-span-5">
          <Panel
            fill
            title={BACKTEST.input}
            actions={label && <Chip tone="warn">{label}</Chip>}
          >
            <div className="space-y-4">
              <Field
                id="manifest"
                label={BACKTEST.manifest}
                hint={BACKTEST.manifestHint}
                value={manifest}
                onChange={(v) => {
                  setManifest(v);
                  setLabel(null);
                }}
                rows={8}
              />
              <Field
                id="events"
                label={BACKTEST.events}
                hint={BACKTEST.eventsHint}
                value={events}
                onChange={(v) => {
                  setEvents(v);
                  setLabel(null);
                }}
                rows={10}
              />
              <p
                role="alert"
                className={cn("text-dense text-loss", !error && "hidden")}
              >
                {error}
              </p>
              <div className="flex flex-wrap gap-2">
                <Button
                  icon={FileJson}
                  onClick={loadExample}
                  disabled={busy !== null}
                >
                  {busy === "example"
                    ? BACKTEST.exampleLoading
                    : BACKTEST.example}
                </Button>
                <Button
                  variant="primary"
                  icon={Play}
                  onClick={run}
                  disabled={busy !== null || !manifest.trim() || !events.trim()}
                >
                  {busy === "run" ? BACKTEST.running : BACKTEST.run}
                </Button>
              </div>
            </div>
          </Panel>
        </Rise>
        <Rise className="space-y-4 xl:col-span-7">
          <Panel
            title={BACKTEST.report}
            eyebrow={
              report
                ? `${report.label ?? report.report?.session ?? ""} · ${clock(report.at)}`
                : undefined
            }
            actions={
              report && (
                <Button
                  size="sm"
                  variant="quiet"
                  icon={Download}
                  onClick={() => download(report)}
                >
                  {BACKTEST.download}
                </Button>
              )
            }
          >
            {report ? (
              <div className="space-y-5">
                <div className="grid grid-cols-2 gap-4 sm:grid-cols-4">
                  <Stat
                    size="title"
                    label={BACKTEST.pnl}
                    value={
                      <Signed
                        value={numeric(report.report?.realized_pnl_if_flat)}
                      />
                    }
                  />
                  <Stat
                    size="title"
                    label={BACKTEST.drawdown}
                    value={amount(report.report?.maximum_drawdown)}
                  />
                  <Stat
                    size="title"
                    label={BACKTEST.fees}
                    value={amount(report.report?.fees)}
                  />
                  <Stat
                    size="title"
                    label={BACKTEST.eventCount}
                    value={count(report.report?.events)}
                  />
                </div>
                <TimeChart
                  key={report.id}
                  points={curve}
                  label={BACKTEST.curve}
                  summary={BACKTEST.curveSummary(curve.length)}
                  format={compactInr}
                  height={200}
                />
                <div className="grid gap-6 lg:grid-cols-2">
                  <Facts
                    items={[
                      {
                        label: BACKTEST.session,
                        value: reported(report.report?.session),
                      },
                      {
                        label: BACKTEST.clock,
                        value: plain(report.report?.receipt_clock),
                      },
                    ]}
                  />
                  <div>
                    <div className="eyebrow mb-1.5">{BACKTEST.limitations}</div>
                    <ul className="space-y-1">
                      {(report.report?.limitations ?? []).map((l) => (
                        <li key={l}>
                          <StatusMark status="info">{l}</StatusMark>
                        </li>
                      ))}
                    </ul>
                  </div>
                </div>
              </div>
            ) : (
              <Empty icon={Play} title={BACKTEST.noReport} />
            )}
          </Panel>
          {report && (
            <Panel title={BACKTEST.hashes} eyebrow={BACKTEST.hashesHint}>
              <Facts
                items={[
                  {
                    label: BACKTEST.engine,
                    value: <Hash value={report.engine_hash} />,
                  },
                  {
                    label: BACKTEST.manifestHash,
                    value: <Hash value={report.manifest_hash} />,
                  },
                  {
                    label: BACKTEST.dataHash,
                    value: <Hash value={report.data_hash} />,
                  },
                ]}
              />
              <div className="mt-3 text-caption text-text-3">
                {BACKTEST.cli}
              </div>
              <pre className="mt-1 overflow-x-auto rounded-control border border-line-subtle bg-bg px-3 py-2 font-mono text-caption text-text-2">
                nivra backtest --manifest MANIFEST --events EVENTS
              </pre>
            </Panel>
          )}
          {reports.length > 1 && (
            <Panel
              title={BACKTEST.reports}
              eyebrow={BACKTEST.reportsHint}
              flush
            >
              <ul className="divide-y divide-line-subtle">
                {reports.map((r) => (
                  <li key={r.id}>
                    <button
                      type="button"
                      onClick={() => setShown(r.id)}
                      aria-current={r.id === report?.id ? "true" : undefined}
                      className={cn(
                        "flex w-full cursor-pointer items-center gap-3 px-4 py-2.5 text-left text-dense transition-colors duration-[120ms] hover:bg-raised",
                        r.id === report?.id && "bg-accent-soft",
                      )}
                    >
                      <span className="num text-text-3">{clock(r.at)}</span>
                      <span className="truncate text-text">
                        {r.label ?? r.report?.session}
                      </span>
                      <Signed
                        value={numeric(r.report?.realized_pnl_if_flat)}
                        className="ml-auto"
                      />
                    </button>
                  </li>
                ))}
              </ul>
            </Panel>
          )}
        </Rise>
      </div>
    </Stagger>
  );
}
