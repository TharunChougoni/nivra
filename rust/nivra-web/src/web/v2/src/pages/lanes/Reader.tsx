import { m } from "motion/react";
import { MessagesSquare, X } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { useWindow, useWorkspace } from "../../app/workspace";
import { hrefFor, laneHref, navigate } from "../../app/router";
import { useRead, useRevision } from "../../reads";
import type { AgentTranscript } from "../../types";
import { duration, usd } from "../../data";
import { LANE_ORDER, instrumentIndex, laneStats } from "../../model";
import { LANES, laneLabel } from "../../labels";
import { cn } from "../../ui/cn";
import { DURATION, EASE_OUT, prefersReducedMotion } from "../../ui/motion";
import { Button, Empty, IconButton, Loadable } from "../../ui/primitives";
import { Exchange } from "./Transcript";
import { LiveNow, TurnRow } from "./parts";

/**
 * One lane's conversation as a full reading view below the top bar. Close,
 * Escape or the browser's back button return to the lanes overview.
 */
export function LaneReader({ lane, turn }: { lane: string; turn?: string }) {
  const [state] = useWorkspace();
  const win = useWindow();
  const thread = useRef<HTMLDivElement>(null);
  const [limit, setLimit] = useState(20);
  const [focused, setFocused] = useState<string | undefined>(turn);
  const revision = useRevision("agent_turns");
  const read = useRead<AgentTranscript>(
    (api) => api.agentTranscript({ lane, limit }),
    `${lane}|${limit}|${revision}`,
  );
  const stats = useMemo(
    () => laneStats(state.agent?.turns, state.agent?.usage),
    [state.agent],
  );
  const mine = stats.find((s) => s.lane === lane);
  const lanes = stats.length ? stats.map((s) => s.lane) : LANE_ORDER;
  const turns = (state.agent?.turns ?? []).filter((t) => t.lane === lane);
  const index = useMemo(
    () =>
      instrumentIndex({
        fills: state.fills?.items ?? null,
        scanner: state.scanner?.items ?? null,
      }),
    [state.fills, state.scanner],
  );
  const exchanges = read.value?.exchanges ?? [];
  const sessionsById = useMemo(
    () => new Map((read.value?.sessions ?? []).map((s) => [s.id, s])),
    [read.value?.sessions],
  );

  const close = () => navigate(win, "lanes");
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || e.defaultPrevented) return;
      if (win.document.querySelector('[role="dialog"]')) return;
      close();
    };
    win.addEventListener("keydown", onKey);
    return () => win.removeEventListener("keydown", onKey);
  }, [win]);

  /** Bring one turn's exchange into view once it is loaded. */
  const show = (id: string) => {
    setFocused(id);
    const target = [
      ...(thread.current?.querySelectorAll<HTMLElement>("[data-turn]") ?? []),
    ].find((el) => el.dataset.turn === id);
    target?.scrollIntoView?.({
      block: "start",
      behavior: prefersReducedMotion(win) ? "auto" : "smooth",
    });
  };
  useEffect(() => {
    if (turn && exchanges.length) show(turn);
  }, [turn, exchanges.length]);

  return (
    <m.section
      aria-label={LANES.laneTitle(laneLabel(lane))}
      initial={{ opacity: 0, y: 4 }}
      animate={{ opacity: 1, y: 0 }}
      transition={{ duration: DURATION.slow, ease: EASE_OUT }}
      className="flex min-h-0 flex-1 flex-col"
    >
      <header className="flex min-h-14 flex-wrap items-center gap-x-4 gap-y-2 border-b border-line-subtle px-4 py-2 lg:px-6">
        <MessagesSquare
          aria-hidden
          className="size-4 text-text-3"
          strokeWidth={1.75}
        />
        <div className="min-w-0 flex-1">
          <h1 className="text-title font-semibold text-text">
            {LANES.laneTitle(laneLabel(lane))}
          </h1>
          {mine && (
            <p className="num truncate text-caption text-text-3">
              {LANES.summary(
                mine.turns,
                mine.failed,
                usd(mine.cost_usd),
                duration(mine.p50_ms),
              )}
            </p>
          )}
        </div>
        <nav
          aria-label={LANES.switchLane}
          className="flex items-center gap-1 max-sm:order-last max-sm:w-full"
        >
          {lanes.map((l) => (
            <a
              key={l}
              href={laneHref(l)}
              aria-current={l === lane ? "page" : undefined}
              className={cn(
                "relative rounded-control px-2.5 py-1 text-dense transition-colors duration-[120ms]",
                l === lane
                  ? "text-text"
                  : "text-text-3 hover:bg-raised hover:text-text-2",
              )}
            >
              {l === lane && (
                <m.span
                  layoutId="reader-lane"
                  transition={{ duration: DURATION.slow, ease: EASE_OUT }}
                  className="absolute inset-0 rounded-control border border-accent-line/50 bg-accent-soft"
                />
              )}
              <span className="relative">{laneLabel(l)}</span>
            </a>
          ))}
        </nav>
        <IconButton
          icon={X}
          label={LANES.close}
          onClick={close}
          className="-mr-2"
        />
      </header>
      <div className="flex min-h-0 flex-1">
        <aside
          aria-label={LANES.turnList}
          className="hidden w-72 shrink-0 overflow-y-auto overscroll-contain border-r border-line-subtle lg:block"
        >
          {turns.length ? (
            <ul className="divide-y divide-line-subtle">
              {turns.map((t) => (
                <TurnRow
                  key={t.turn_id}
                  turn={t}
                  onOpen={show}
                  active={t.turn_id === focused}
                />
              ))}
            </ul>
          ) : (
            <Empty title={LANES.noTurns} />
          )}
        </aside>
        <div
          ref={thread}
          className="min-w-0 flex-1 overflow-y-auto overscroll-contain"
        >
          <div className="mx-auto max-w-[860px] space-y-8 px-4 py-6 lg:px-8">
            <LiveNow lane={lane} />
            <Loadable state={read.state} hasValue={!!read.value} rows={10}>
              {exchanges.length ? (
                <div className="space-y-12">
                  {exchanges.map((x, i) => (
                    <Exchange
                      key={`${x.session}-${x.at_ms}`}
                      exchange={x}
                      id={`x-${lane}-${i}`}
                      index={index}
                      session={sessionsById.get(x.session)}
                    />
                  ))}
                  {(read.value?.next || read.value?.truncated) &&
                    limit < 50 && (
                      <div className="flex justify-center pb-4">
                        <Button
                          size="sm"
                          variant="quiet"
                          onClick={() => setLimit((l) => Math.min(50, l + 15))}
                        >
                          {LANES.older}
                        </Button>
                      </div>
                    )}
                </div>
              ) : (
                <Empty
                  icon={MessagesSquare}
                  title={LANES.noExchanges}
                  action={
                    <a
                      className="text-accent hover:underline"
                      href={hrefFor("lanes")}
                    >
                      {LANES.close}
                    </a>
                  }
                />
              )}
            </Loadable>
          </div>
        </div>
      </div>
    </m.section>
  );
}
