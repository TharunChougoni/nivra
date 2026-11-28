import { useWorkspace } from "../app/workspace";
import { useRead, useRevision } from "../reads";
import type { ScannerRow } from "../types";
import { clock, count, numeric } from "../data";
import { ageLabel } from "../operational";
import {
  REFERENCE_STRATEGY_LABELS,
  SCANNER,
  SCREEN_LABELS,
  plain,
} from "../labels";
import { BarList } from "../charts/small";
import { Tabs } from "../ui/controls";
import { PageHeader } from "../ui/PageHeader";
import { Rise, Stagger } from "../ui/motion";
import { Empty, Loadable, Meter, Panel, StatusMark } from "../ui/primitives";
import { Table } from "../ui/Table";
import { useState } from "react";
import { price } from "./shared";

function ChangeBps({ value }: { value: unknown }) {
  const v = numeric(value);
  if (v === null) return <span className="text-text-4">—</span>;
  return (
    <span className={v > 0 ? "text-gain" : v < 0 ? "text-loss" : "text-text-3"}>
      {v > 0 ? "+" : v < 0 ? "−" : ""}
      {(Math.abs(v) / 100).toFixed(2)}%
    </span>
  );
}

export function ScannerPage() {
  const [state, app] = useWorkspace();
  const [tab, setTab] = useState<"prospects" | "missing">("prospects");
  const scanner = state.scanner;
  const coverage = scanner?.coverage;
  const revision = useRevision("scanner");
  const missing = useRead(
    (api) => api.scanner({ segment: "missing", limit: 500 }),
    revision,
  );
  const prospects = Array.isArray(scanner?.items) ? scanner.items : [];
  const missingRows = missing.value?.items ?? [];
  const universe = numeric(coverage?.universe);
  const reasons = Object.entries(scanner?.screen_reasons ?? {})
    .sort((a, b) => b[1] - a[1])
    .map(([key, value]) => ({
      key,
      label: plain(key, SCREEN_LABELS),
      value,
      tone: key.startsWith("fresh")
        ? ("gain" as const)
        : key === "stale" || key === "unseen"
          ? ("warn" as const)
          : ("loss" as const),
    }));
  const now = numeric(scanner?.as_of_ms) ?? Date.now();

  return (
    <Stagger className="space-y-4">
      <Rise>
        <PageHeader route="scanner" meta={SCANNER.displayOnly} />
      </Rise>
      <div className="grid gap-4 xl:grid-cols-12">
        <Rise className="xl:col-span-5">
          <Panel fill title={SCANNER.coverage}>
            <Loadable state={state.scannerState} hasValue={!!scanner}>
              <div className="grid grid-cols-3 gap-4">
                {[
                  {
                    label: SCANNER.fresh,
                    value: coverage?.fresh,
                    tone: "gain" as const,
                  },
                  {
                    label: SCANNER.stale,
                    value: coverage?.stale,
                    tone: "warn" as const,
                  },
                  {
                    label: SCANNER.unseen,
                    value: coverage?.unseen,
                    tone: "neutral" as const,
                  },
                ].map((c) => (
                  <div key={c.label} className="space-y-2">
                    <div className="eyebrow">{c.label}</div>
                    <div className="num text-figure font-medium text-text">
                      {count(c.value)}
                    </div>
                    <Meter
                      value={numeric(c.value)}
                      max={universe}
                      tone={c.tone}
                      label={c.label}
                    />
                  </div>
                ))}
              </div>
              <dl className="num mt-5 grid grid-cols-2 gap-x-6 gap-y-2 text-dense sm:grid-cols-3">
                {[
                  [SCANNER.universe, count(coverage?.universe)],
                  [SCANNER.eligible, count(coverage?.eligible)],
                  [SCANNER.presented, count(coverage?.presented)],
                  [
                    SCANNER.oldestFresh,
                    ageLabel(coverage?.oldest_fresh_age_ms),
                  ],
                  [SCANNER.maxAge, ageLabel(coverage?.max_scan_age_ms)],
                ].map(([k, v]) => (
                  <div key={k}>
                    <dt className="text-caption text-text-3">{k}</dt>
                    <dd className="text-text">{v}</dd>
                  </div>
                ))}
              </dl>
            </Loadable>
          </Panel>
        </Rise>
        <Rise className="xl:col-span-7">
          <Panel fill title={SCANNER.reasons}>
            <BarList
              rows={reasons}
              label={SCANNER.reasons}
              empty={<Empty title={SCANNER.noReasons} />}
            />
          </Panel>
        </Rise>
      </div>
      <Rise>
        <Panel flush>
          <Tabs
            label={SCANNER.prospects}
            value={tab}
            onChange={setTab}
            items={[
              {
                value: "prospects",
                label: SCANNER.prospects,
                count: prospects.length,
              },
              {
                value: "missing",
                label: SCANNER.missing,
                count: missing.value ? missingRows.length : null,
              },
            ]}
          />
          {tab === "prospects" ? (
            <Loadable state={state.scannerState} hasValue={!!scanner} rows={8}>
              <p className="px-4 pt-3 text-caption text-text-3">
                {SCANNER.watchHint}
              </p>
              <Table<ScannerRow>
                caption={SCANNER.prospects}
                rows={prospects}
                rowKey={(r, i) => r.instrument_key ?? String(i)}
                onRowClick={(r) => app.watch(r.instrument_key ?? "")}
                selected={(r) => r.instrument_key === state.watch}
                maxHeight="max-h-[640px]"
                empty={<Empty title={SCANNER.noProspects} />}
                columns={[
                  {
                    key: "symbol",
                    header: SCANNER.symbol,
                    render: (r) => (
                      <span className="font-medium">
                        {r.symbol ?? plain(r.instrument_key)}
                      </span>
                    ),
                  },
                  {
                    key: "price",
                    header: SCANNER.price,
                    numeric: true,
                    render: (r) =>
                      price(
                        state.quotes[r.instrument_key ?? ""]?.price ??
                          r.latest_screening_price ??
                          r.latest_sampled_bid,
                      ),
                  },
                  {
                    key: "change",
                    header: SCANNER.change,
                    numeric: true,
                    render: (r) => <ChangeBps value={r.sample_change_bps} />,
                  },
                  {
                    key: "samples",
                    header: SCANNER.samples,
                    numeric: true,
                    hideBelow: "md",
                    render: (r) => count(r.sample_count),
                  },
                  {
                    key: "age",
                    header: SCANNER.age,
                    numeric: true,
                    hideBelow: "sm",
                    render: (r) =>
                      ageLabel(
                        numeric(r.sampled_price_ms) === null
                          ? null
                          : now - Number(r.sampled_price_ms),
                      ),
                  },
                  {
                    key: "screen",
                    header: SCANNER.screen,
                    hideBelow: "sm",
                    render: (r) => (
                      <StatusMark
                        status={
                          String(r.screening_reason).startsWith("fresh")
                            ? "ok"
                            : "warn"
                        }
                      >
                        {plain(r.screening_reason, SCREEN_LABELS)}
                      </StatusMark>
                    ),
                  },
                  {
                    key: "strategy",
                    header: SCANNER.strategy,
                    hideBelow: "lg",
                    render: (r) =>
                      r.strategy_spec_id ? (
                        <span className="text-text-2">
                          {plain(
                            String(r.strategy_spec_id).replaceAll("-", "_"),
                            REFERENCE_STRATEGY_LABELS,
                          )}
                          {r.strategy_spec_version != null && (
                            <span className="text-text-3">
                              {" "}
                              v{r.strategy_spec_version}
                            </span>
                          )}
                        </span>
                      ) : (
                        <span className="text-text-4">—</span>
                      ),
                  },
                  {
                    key: "score",
                    header: SCANNER.score,
                    numeric: true,
                    hideBelow: "lg",
                    render: (r) =>
                      numeric(r.strategy_score) === null
                        ? "—"
                        : Number(r.strategy_score).toFixed(2),
                  },
                ]}
              />
            </Loadable>
          ) : (
            <Loadable state={missing.state} hasValue={!!missing.value} rows={6}>
              <Table<ScannerRow>
                caption={SCANNER.missing}
                rows={missingRows}
                rowKey={(r, i) => r.instrument_key ?? String(i)}
                maxHeight="max-h-[640px]"
                empty={<Empty title={SCANNER.noMissing} />}
                columns={[
                  {
                    key: "symbol",
                    header: SCANNER.symbol,
                    render: (r) => (
                      <span className="font-medium">
                        {r.symbol ?? plain(r.instrument_key)}
                      </span>
                    ),
                  },
                  {
                    key: "reason",
                    header: SCANNER.screen,
                    render: (r) => (
                      <StatusMark status="warn">
                        {plain(r.reason, SCREEN_LABELS)}
                      </StatusMark>
                    ),
                  },
                  {
                    key: "diag",
                    header: SCANNER.diagnostic,
                    hideBelow: "sm",
                    render: (r) => (
                      <span className="text-text-2">
                        {r.diagnostic ? plain(r.diagnostic) : "—"}
                      </span>
                    ),
                  },
                  {
                    key: "last",
                    header: SCANNER.lastSeen,
                    numeric: true,
                    render: (r) => clock(r.last_observed_ms),
                  },
                ]}
              />
              {coverage?.unavailable_truncated && (
                <p className="px-4 py-2 text-caption text-text-3">
                  {SCANNER.truncated}
                </p>
              )}
            </Loadable>
          )}
        </Panel>
      </Rise>
    </Stagger>
  );
}
