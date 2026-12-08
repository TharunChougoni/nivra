import { useWorkspace } from "../app/workspace";
import { datetime, clock } from "../data";
import { PROJECTION_NAMES } from "../types";
import type { LoadState } from "../types";
import { CONNECTION_LABELS, EVIDENCE, plain, reported } from "../labels";
import { Facts, StatusMark } from "../ui/primitives";
import type { Status } from "../ui/primitives";
import { Hash } from "../ui/controls";
import { Drawer } from "./Drawer";

const LOAD_STATUS: Record<LoadState, Status> = {
  ready: "ok",
  cached: "info",
  loading: "pending",
  idle: "idle",
  error: "fault",
  unavailable: "warn",
};
const LOAD_TEXT: Record<LoadState, string> = EVIDENCE.load;

/** Provenance: the identity, clocks, revisions and problems behind the screen. */
export function EvidenceDrawer({
  open,
  onOpenChange,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const [state] = useWorkspace();
  const s = state.summary;
  const meta = state.meta;
  const display = s?.instrument_display;
  const events = state.events.slice(-12).reverse();
  return (
    <Drawer
      open={open}
      onOpenChange={onOpenChange}
      title={EVIDENCE.title}
      description={EVIDENCE.body}
      closeLabel={EVIDENCE.close}
    >
      <div className="space-y-6 px-5 py-4">
        <section>
          <h3 className="eyebrow mb-1">{EVIDENCE.identity}</h3>
          <Facts
            items={[
              {
                label: EVIDENCE.broker,
                value: reported(s?.broker?.data ?? meta?.broker?.data),
              },
              {
                label: EVIDENCE.orders,
                value: reported(s?.broker?.orders ?? meta?.broker?.orders),
              },
              {
                label: EVIDENCE.account,
                value: reported(s?.account ?? meta?.account),
              },
              { label: EVIDENCE.session, value: reported(s?.session) },
              {
                label: EVIDENCE.version,
                value: reported(meta?.version),
                mono: true,
              },
              { label: EVIDENCE.asOf, value: datetime(s?.as_of_ms) },
              { label: EVIDENCE.received, value: datetime(state.received) },
              {
                label: EVIDENCE.connection,
                value: CONNECTION_LABELS[state.connection],
              },
              {
                label: EVIDENCE.catalog,
                value: display?.source_sha256 ? (
                  <Hash value={display.source_sha256} />
                ) : (
                  plain(display?.status)
                ),
              },
            ]}
          />
        </section>
        <section>
          <h3 className="eyebrow mb-1">{EVIDENCE.projections}</h3>
          <ul className="divide-y divide-line-subtle">
            {[...PROJECTION_NAMES, "agent" as const].map((name) => {
              const load = state[`${name}State`] as LoadState;
              const revision =
                name === "summary" ? undefined : s?.revisions?.[name];
              return (
                <li
                  key={name}
                  className="flex items-center gap-3 py-2 text-dense"
                >
                  <span className="w-24 shrink-0 text-text-2">
                    {plain(name)}
                  </span>
                  <StatusMark status={LOAD_STATUS[load]}>
                    {LOAD_TEXT[load]}
                  </StatusMark>
                  <span className="ml-auto">
                    {revision ? (
                      <Hash value={revision} />
                    ) : (
                      <span className="text-text-4">—</span>
                    )}
                  </span>
                </li>
              );
            })}
          </ul>
        </section>
        <section>
          <h3 className="eyebrow mb-1">{EVIDENCE.issues}</h3>
          {state.issues.length ? (
            <ul className="space-y-1.5">
              {state.issues.map((issue, i) => (
                <li key={i} className="text-dense">
                  <StatusMark
                    status={issue.state === "error" ? "fault" : "warn"}
                  >
                    {plain(issue.source)}: {plain(issue.reason)}
                  </StatusMark>
                </li>
              ))}
            </ul>
          ) : (
            <StatusMark status="ok">{EVIDENCE.noIssues}</StatusMark>
          )}
        </section>
        <section>
          <h3 className="eyebrow mb-1">{EVIDENCE.events}</h3>
          {events.length ? (
            <ul className="space-y-1 font-mono text-caption text-text-3">
              {events.map((e, i) => (
                <li key={`${e.seq ?? i}-${e.kind}`} className="flex gap-3">
                  <span className="num text-text-4">
                    {clock(e.at_ms ?? null)}
                  </span>
                  <span className="text-text-2">{plain(e.kind)}</span>
                  {e.seq !== undefined && <span className="num">#{e.seq}</span>}
                </li>
              ))}
            </ul>
          ) : (
            <p className="text-dense text-text-3">{EVIDENCE.noEvents}</p>
          )}
        </section>
      </div>
    </Drawer>
  );
}
