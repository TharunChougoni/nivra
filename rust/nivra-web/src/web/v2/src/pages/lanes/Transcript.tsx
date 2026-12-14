import { AnimatePresence, m } from "motion/react";
import {
  AlertCircle,
  Brain,
  Check,
  ChevronRight,
  Wrench,
  X,
} from "lucide-react";
import type { ReactNode } from "react";
import { memo, useMemo, useState } from "react";
import type {
  AgentTurn,
  TranscriptExchange,
  TranscriptItem,
  TranscriptSession,
  TranscriptText,
} from "../../types";
import { clock, count, duration, usd } from "../../data";
import type { InstrumentRecord } from "../../model";
import {
  AUTORESEARCH_STEP_LABELS,
  LANES,
  TOOL_LABELS,
  plain,
  prospectTitle,
  triggerSummary,
  turnOutcome,
} from "../../labels";
import { cn } from "../../ui/cn";
import { Markdown } from "../../ui/Markdown";
import { DURATION, EASE_OUT } from "../../ui/motion";
import { span } from "../shared";
import { briefMarkdown, parseBrief, splitWork } from "./blocks";
import { JsonView } from "../../ui/JsonView";
import type { Block } from "./blocks";

type Tool = Extract<TranscriptItem, { kind: "tool" }>;

/** Height-animated body shared by every collapsible row in the thread. */
function Reveal({
  open,
  children,
  id,
}: {
  open: boolean;
  children: ReactNode;
  id: string;
}) {
  return (
    <AnimatePresence initial={false}>
      {open && (
        <m.div
          id={id}
          key="body"
          initial={{ height: 0, opacity: 0 }}
          animate={{ height: "auto", opacity: 1 }}
          exit={{ height: 0, opacity: 0 }}
          transition={{ duration: DURATION.base, ease: EASE_OUT }}
          className="overflow-hidden"
        >
          {children}
        </m.div>
      )}
    </AnimatePresence>
  );
}

/** A quiet one-line toggle: icon, summary, chevron. */
function Row({
  icon: Icon,
  open,
  onToggle,
  controls,
  children,
  className,
}: {
  icon?: typeof Wrench;
  open: boolean;
  onToggle: () => void;
  controls: string;
  children: ReactNode;
  className?: string;
}) {
  return (
    <button
      type="button"
      aria-expanded={open}
      aria-controls={controls}
      onClick={onToggle}
      className={cn(
        "group flex max-w-full cursor-pointer items-center gap-2 rounded-control py-1 pr-2 text-left text-dense text-text-3 transition-colors duration-[120ms] hover:text-text-2",
        className,
      )}
    >
      {Icon && (
        <Icon aria-hidden className="size-3.5 shrink-0" strokeWidth={1.75} />
      )}
      <span className="min-w-0 truncate">{children}</span>
      <ChevronRight
        aria-hidden
        className={cn(
          "size-3.5 shrink-0 opacity-60 transition-transform duration-[180ms] ease-out group-hover:opacity-100",
          open && "rotate-90",
        )}
      />
    </button>
  );
}

function Code({ label, text }: { label: string; text: TranscriptText }) {
  return (
    <div className="space-y-1">
      <div className="flex items-center gap-2 text-caption text-text-3">
        {label}
        {text.truncated && <span className="text-warn">· {LANES.cut}</span>}
      </div>
      <pre className="max-h-64 overflow-auto rounded-control border border-line-subtle bg-bg px-3 py-2 font-mono text-caption leading-5 whitespace-pre-wrap text-text-2">
        {text.text}
      </pre>
    </div>
  );
}

function ToolCall({ call, id }: { call: Tool; id: string }) {
  const [open, setOpen] = useState(false);
  const failed = call.is_error === true;
  return (
    <li>
      <button
        type="button"
        aria-expanded={open}
        aria-controls={id}
        onClick={() => setOpen((v) => !v)}
        className="flex w-full cursor-pointer items-center gap-2.5 rounded-control px-2 py-1 text-left text-dense transition-colors duration-[120ms] hover:bg-raised"
      >
        {call.is_error === null ? (
          <span
            aria-hidden
            className="breathe size-1.5 rounded-full bg-text-3"
          />
        ) : failed ? (
          <X aria-hidden className="size-3.5 text-loss" />
        ) : (
          <Check aria-hidden className="size-3.5 text-gain/80" />
        )}
        <span className="sr-only">
          {call.is_error === null
            ? LANES.noResult
            : failed
              ? LANES.toolFailed
              : LANES.toolOk}
          :{" "}
        </span>
        <span className={cn("truncate", failed ? "text-loss" : "text-text-2")}>
          {plain(call.name, TOOL_LABELS)}
        </span>
        <span className="num ml-auto shrink-0 text-caption text-text-4">
          {call.duration_ms != null ? duration(call.duration_ms) : ""}
        </span>
        <ChevronRight
          aria-hidden
          className={cn(
            "size-3 shrink-0 text-text-4 transition-transform duration-[180ms]",
            open && "rotate-90",
          )}
        />
      </button>
      <Reveal open={open} id={id}>
        <div className="space-y-2 py-2 pr-2 pl-8">
          <Code label={LANES.args} text={call.args} />
          {call.result ? (
            <Code label={LANES.result} text={call.result} />
          ) : (
            <p className="text-caption text-text-3">{LANES.noResult}</p>
          )}
        </div>
      </Reveal>
    </li>
  );
}

function ToolGroup({ calls, id }: { calls: Tool[]; id: string }) {
  const [open, setOpen] = useState(false);
  const failed = calls.filter((c) => c.is_error === true).length;
  const names = [...new Set(calls.map((c) => plain(c.name, TOOL_LABELS)))];
  return (
    <div>
      <Row
        icon={Wrench}
        open={open}
        onToggle={() => setOpen((v) => !v)}
        controls={id}
      >
        {LANES.ranTools(calls.length)}
        <span className="text-text-4">
          {" "}
          · {names.slice(0, 4).join(", ")}
          {names.length > 4 ? "…" : ""}
        </span>
        {failed > 0 && (
          <span className="text-loss/90"> · {LANES.toolsFailed(failed)}</span>
        )}
      </Row>
      <Reveal open={open} id={id}>
        <ul className="mt-1 ml-1.5 space-y-0.5 border-l border-line-subtle pl-2">
          {calls.map((c, i) => (
            <ToolCall key={c.id || i} call={c} id={`${id}-${i}`} />
          ))}
        </ul>
      </Reveal>
    </div>
  );
}

function Thinking({ text, id }: { text: string; id: string }) {
  const [open, setOpen] = useState(false);
  return (
    <div>
      <Row
        icon={Brain}
        open={open}
        onToggle={() => setOpen((v) => !v)}
        controls={id}
      >
        {LANES.reasoning}
      </Row>
      <Reveal open={open} id={id}>
        <div className="mt-1 ml-1.5 border-l border-line-subtle py-1 pl-4">
          <Markdown text={text} dim />
        </div>
      </Reveal>
    </div>
  );
}

function BlockView({ block, id }: { block: Block; id: string }) {
  switch (block.kind) {
    case "tools":
      return <ToolGroup calls={block.calls} id={id} />;
    case "thinking":
      return <Thinking text={block.text} id={id} />;
    case "text":
      return <Markdown text={block.text} />;
    case "error":
      return (
        <p className="flex items-start gap-2 text-dense text-loss/90">
          <AlertCircle aria-hidden className="mt-0.5 size-3.5 shrink-0" />
          <span className="min-w-0">{block.text}</span>
        </p>
      );
    case "note":
      return (
        <div
          className="flex items-center gap-3 py-1 text-caption text-text-4"
          role="note"
        >
          <span aria-hidden className="h-px flex-1 bg-line-subtle" />
          <span className="max-w-[70%] text-center">{block.text}</span>
          <span aria-hidden className="h-px flex-1 bg-line-subtle" />
        </div>
      );
  }
}

function Brief({
  brief,
  id,
}: {
  brief: TranscriptExchange["brief"];
  id: string;
}) {
  const [open, setOpen] = useState(false);
  const parsed = useMemo(() => parseBrief(brief.text), [brief.text]);
  const [raw, setRaw] = useState(false);
  const structured = parsed.json !== null && !raw;
  const long = brief.text.split("\n").length > 6 || brief.text.length > 420;
  return (
    <div className="flex justify-end">
      <div
        className={cn(
          "min-w-0 rounded-dialog rounded-tr-control border border-line-subtle bg-raised px-4 py-3 shadow-[0_1px_0_var(--shadow-pop-c)]",
          parsed.json
            ? "w-full sm:w-[min(75%,620px)]"
            : "w-fit max-w-[min(90%,620px)] sm:max-w-[min(75%,620px)]",
        )}
      >
        <div className="mb-1.5 flex items-center gap-3">
          <span className="eyebrow">{LANES.brief}</span>
          {parsed.json && (
            <button
              type="button"
              aria-pressed={raw}
              onClick={() => setRaw((v) => !v)}
              className="ml-auto cursor-pointer rounded-chip px-1.5 text-caption text-text-3 transition-colors duration-[120ms] hover:bg-overlay hover:text-text-2"
            >
              {raw ? LANES.briefStructured : LANES.briefRaw}
            </button>
          )}
        </div>
        <div
          id={id}
          className={cn(
            "relative overflow-hidden text-dense transition-[max-height] duration-[220ms] ease-out",
            long && !open
              ? "max-h-36 [mask-image:linear-gradient(to_bottom,black_60%,transparent)]"
              : "max-h-[4000px]",
          )}
        >
          {structured ? (
            <>
              {parsed.prose && (
                <Markdown text={parsed.prose} className="mb-2 text-dense" />
              )}
              <JsonView value={parsed.json!} />
            </>
          ) : (
            <Markdown
              text={briefMarkdown(brief.text)}
              className="text-dense [&_pre]:border-0 [&_pre]:bg-transparent [&_pre]:p-0"
            />
          )}
        </div>
        {(long || brief.truncated) && (
          <div className="mt-2 flex items-center gap-3 text-caption">
            {long && (
              <button
                type="button"
                aria-expanded={open}
                aria-controls={id}
                onClick={() => setOpen((v) => !v)}
                className="cursor-pointer whitespace-nowrap text-accent hover:underline"
              >
                {open ? LANES.showLess : LANES.showMore}
              </button>
            )}
            {brief.truncated && (
              <span className="text-text-4">{LANES.briefCut(brief.bytes)}</span>
            )}
          </div>
        )}
      </div>
    </div>
  );
}

function Meta({
  turn,
  index,
}: {
  turn: AgentTurn;
  index?: Map<string, InstrumentRecord>;
}) {
  const u = turn.usage;
  const bits = [
    [turn.model, turn.provider].filter(Boolean).join(" · "),
    u && (u.input != null || u.output != null)
      ? `${count(u.input)} ${LANES.tokensIn} · ${count(u.output)} ${LANES.tokensOut}${u.cache_read ? ` · ${count(u.cache_read)} ${LANES.cached}` : ""}`
      : null,
    u?.cost_usd != null ? usd(u.cost_usd) : null,
    turn.elapsed_ms != null ? span(turn.elapsed_ms) : null,
  ].filter(Boolean);
  return (
    <div className="space-y-2">
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-caption text-text-3">
        <span className="rounded-chip bg-raised px-1.5 py-0.5 text-text-2">
          {turnOutcome(turn)}
        </span>
        {bits.map((b) => (
          <span key={String(b)} className="num">
            {b}
          </span>
        ))}
        {turn.fallback && (
          <span className="text-warn">
            {LANES.fallbackTo} {turn.fallback.to?.id ?? plain(null)}
            {turn.fallback.reason ? ` · ${plain(turn.fallback.reason)}` : ""}
          </span>
        )}
      </div>
      {turn.verdict?.prospects?.length ? (
        <div className="space-y-1">
          <div className="eyebrow">{LANES.prospects}</div>
          <ol className="space-y-1">
            {turn.verdict.prospects.map((p) => (
              <li key={p.instrument_key} className="text-dense">
                <span className="num text-text-4">{p.rank}.</span>{" "}
                <span className="text-text-2">{prospectTitle(p, index)}</span>
                {p.why && <span className="text-text-3"> — {p.why}</span>}
              </li>
            ))}
          </ol>
        </div>
      ) : null}
    </div>
  );
}

export function triggerText(turn: AgentTurn | null | undefined): string {
  if (turn?.trigger?.kind === "autoresearch" && turn.trigger.step) {
    return plain(turn.trigger.step, AUTORESEARCH_STEP_LABELS);
  }
  return (
    triggerSummary(turn?.trigger?.kind, turn?.trigger?.reason) ?? plain(null)
  );
}

/** How long an unfinished exchange with no turn record may go quiet before
 * it reads as cut off: its process was stopped before it could journal. */
const STALE_AFTER_MS = 15 * 60_000;

/** An unfinished exchange is still working until its turn is journaled. The
 * turn row is written when the turn ends, so a row means it ended unfinished. */
export function stillWorking(
  exchange: Pick<TranscriptExchange, "turn" | "ended_ms" | "at_ms">,
  now = Date.now(),
): boolean {
  if (exchange.turn) return false;
  return now - (exchange.ended_ms ?? exchange.at_ms) < STALE_AFTER_MS;
}

/** One brief → model exchange, laid out like an agent chat thread. */
export const Exchange = memo(function Exchange({
  exchange,
  id,
  index,
  session,
}: {
  exchange: TranscriptExchange;
  id: string;
  index?: Map<string, InstrumentRecord>;
  session?: TranscriptSession | null;
}) {
  const { work, answer } = splitWork(exchange);
  const [open, setOpen] = useState(!exchange.complete);
  const elapsed =
    exchange.ended_ms != null ? exchange.ended_ms - exchange.at_ms : null;
  const modelName = exchange.turn?.model ?? session?.model ?? null;
  const providerName = exchange.turn?.provider ?? session?.provider ?? null;
  return (
    <m.article
      initial={{ opacity: 0 }}
      animate={{ opacity: 1 }}
      transition={{ duration: DURATION.base, ease: EASE_OUT }}
      className="scroll-mt-4 space-y-3"
      data-turn={exchange.turn?.turn_id}
      aria-label={`${clock(exchange.at_ms)} ${triggerText(exchange.turn)}`}
    >
      <div className="flex items-center gap-3 text-caption text-text-4">
        <span className="num">{clock(exchange.at_ms)}</span>
        <span className="truncate">{triggerText(exchange.turn)}</span>
        {modelName && (
          <span
            title={providerName ? `${modelName} · ${providerName}` : modelName}
            className="shrink-0 rounded-chip border border-line-subtle bg-raised px-1.5 py-0.5 font-mono text-[11px] text-text-3"
          >
            {modelName}
          </span>
        )}
        <span aria-hidden className="h-px flex-1 bg-line-subtle" />
      </div>
      <Brief brief={exchange.brief} id={`${id}-brief`} />
      <div className="space-y-2.5">
        {exchange.complete ? (
          work.length > 0 && (
            <Row
              open={open}
              onToggle={() => setOpen((v) => !v)}
              controls={`${id}-work`}
            >
              {LANES.worked(span(elapsed))}
            </Row>
          )
        ) : (
          <div
            className="flex items-center gap-2 py-1 text-dense text-text-3"
            role="status"
          >
            <span
              aria-hidden
              className="size-1.5 rounded-full bg-accent breathe"
            />
            {stillWorking(exchange) ? LANES.working : LANES.incomplete}
          </div>
        )}
        {exchange.complete ? (
          <Reveal open={open} id={`${id}-work`}>
            <div className="space-y-2.5 border-l border-line-subtle pb-1 pl-4">
              {work.map((b, i) => (
                <BlockView key={i} block={b} id={`${id}-w${i}`} />
              ))}
            </div>
          </Reveal>
        ) : (
          work.map((b, i) => <BlockView key={i} block={b} id={`${id}-w${i}`} />)
        )}
        {answer.map((b, i) => (
          <BlockView key={i} block={b} id={`${id}-a${i}`} />
        ))}
      </div>
      {exchange.turn && <Meta turn={exchange.turn} index={index} />}
    </m.article>
  );
});
