import { AlertTriangle, Info, OctagonPause, RefreshCw } from "lucide-react";
import type { LucideIcon } from "lucide-react";
import { m } from "motion/react";
import type { Condition } from "../model";
import { CONDITION_TEXT, plain, riskReasonLabel, stalledText } from "../labels";
import { cn } from "../ui/cn";
import { Button } from "../ui/primitives";
import { DURATION, EASE_OUT } from "../ui/motion";

function textOf(condition: Condition): {
  title: string;
  body: string;
  detail?: string;
  icon: LucideIcon;
  tone: "warn" | "loss" | "neutral";
} | null {
  switch (condition.kind) {
    case "nominal":
      return null;
    case "stalled":
      return {
        ...stalledText(condition.lastUpdateMs),
        icon: AlertTriangle,
        tone: "warn",
      };
    case "starting":
      return { ...CONDITION_TEXT.starting, icon: Info, tone: "neutral" };
    case "halted": {
      const copy = condition.stopped
        ? CONDITION_TEXT.stopped
        : CONDITION_TEXT.halted;
      return {
        ...copy,
        detail: condition.reason
          ? `${CONDITION_TEXT.reason}: ${plain(condition.reason)}`
          : undefined,
        icon: OctagonPause,
        tone: "loss",
      };
    }
    case "research":
      return { ...CONDITION_TEXT.research, icon: Info, tone: "neutral" };
    case "closed":
      return { ...CONDITION_TEXT.closed, icon: Info, tone: "neutral" };
    case "reducing":
      return {
        ...CONDITION_TEXT.reducing,
        detail: condition.latch
          ? `${CONDITION_TEXT.reason}: ${riskReasonLabel(condition.latch.reason)}`
          : undefined,
        icon: AlertTriangle,
        tone: "warn",
      };
    case "degraded":
      return {
        ...CONDITION_TEXT.degraded,
        detail: condition.missing.length
          ? `${CONDITION_TEXT.missing}: ${condition.missing.map((i) => plain(i.source)).join(", ")}`
          : undefined,
        icon: AlertTriangle,
        tone: "warn",
      };
  }
}

/** The one workspace-wide condition, explained in a sentence under the status bar. */
export function StateBanner({
  condition,
  onRefresh,
  refreshing,
}: {
  condition: Condition;
  onRefresh: () => void;
  refreshing: boolean;
}) {
  const text = textOf(condition);
  if (!text) return null;
  const Icon = text.icon;
  return (
    <m.div
      role="status"
      initial={{ opacity: 0, y: -4 }}
      animate={{ opacity: 1, y: 0 }}
      transition={{ duration: DURATION.base, ease: EASE_OUT }}
      className={cn(
        "flex flex-wrap items-center gap-x-3 gap-y-1 rounded-panel border px-4 py-2.5",
        text.tone === "warn" && "border-warn/30 bg-warn-soft",
        text.tone === "loss" && "border-loss/30 bg-loss-soft",
        text.tone === "neutral" && "border-line bg-surface",
      )}
    >
      <Icon
        aria-hidden
        className={cn(
          "size-4 shrink-0",
          text.tone === "warn"
            ? "text-warn"
            : text.tone === "loss"
              ? "text-loss"
              : "text-text-3",
        )}
      />
      <p className="min-w-0 flex-1 text-body">
        <strong className="font-medium text-text">{text.title}</strong>
        <span className="text-text-2"> {text.body}</span>
        {text.detail && <span className="text-text-3"> {text.detail}</span>}
      </p>
      {(condition.kind === "stalled" || condition.kind === "degraded") && (
        <Button
          size="sm"
          variant="quiet"
          icon={RefreshCw}
          onClick={onRefresh}
          disabled={refreshing}
        >
          {CONDITION_TEXT.retry}
        </Button>
      )}
    </m.div>
  );
}
