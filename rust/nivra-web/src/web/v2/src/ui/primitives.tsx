import {
  AlertTriangle,
  CheckCircle2,
  CircleDashed,
  Clock3,
  Info,
  XCircle,
} from "lucide-react";
import type { LucideIcon } from "lucide-react";
import type { ButtonHTMLAttributes, ReactNode } from "react";
import { forwardRef } from "react";
import { cn } from "./cn";
import { STATE_TEXT } from "../labels";
import type { LoadState } from "../types";

export type Tone = "gain" | "loss" | "warn" | "accent" | "neutral";
export const TONE_TEXT: Record<Tone, string> = {
  gain: "text-gain",
  loss: "text-loss",
  warn: "text-warn",
  accent: "text-accent",
  neutral: "text-text-2",
};
const TONE_CHIP: Record<Tone, string> = {
  gain: "bg-gain-soft text-gain",
  loss: "bg-loss-soft text-loss",
  warn: "bg-warn-soft text-warn",
  accent: "bg-accent-soft text-accent",
  neutral: "bg-raised text-text-2",
};
/** `pos`/`neg` from data.tone() to a palette tone. */
export const signTone = (v: "pos" | "neg" | undefined): Tone =>
  v === "pos" ? "gain" : v === "neg" ? "loss" : "neutral";

// ------------------------------------------------------------------ panel
export function Panel({
  title,
  eyebrow,
  description,
  actions,
  children,
  className,
  bodyClassName,
  id,
  flush,
  fill,
}: {
  title?: ReactNode;
  eyebrow?: ReactNode;
  /** One quiet line under the title. */
  description?: ReactNode;
  actions?: ReactNode;
  children: ReactNode;
  className?: string;
  bodyClassName?: string;
  id?: string;
  /** No body padding: tables and lists run edge to edge. */
  flush?: boolean;
  /** Stretch to the height of its grid row. */
  fill?: boolean;
}) {
  return (
    <section
      id={id}
      aria-label={typeof title === "string" ? title : undefined}
      className={cn(
        "min-w-0 rounded-panel border border-line bg-surface",
        fill && "flex h-full flex-col",
        className,
      )}
    >
      {(title || actions || eyebrow) && (
        <header className="flex min-h-12 items-center gap-3 border-b border-line-subtle px-4 py-2.5 min-[1440px]:px-5">
          <div className="min-w-0 flex-1">
            {eyebrow && <div className="eyebrow">{eyebrow}</div>}
            {title && (
              <h2 className="truncate text-title font-medium text-text">
                {title}
              </h2>
            )}
            {description && (
              <p className="truncate text-caption text-text-3">{description}</p>
            )}
          </div>
          {actions && (
            <div className="flex shrink-0 items-center gap-2">{actions}</div>
          )}
        </header>
      )}
      <div
        className={cn(
          !flush && "p-4 min-[1440px]:p-5",
          "min-w-0",
          fill && "flex-1",
          bodyClassName,
        )}
      >
        {children}
      </div>
    </section>
  );
}

// ---------------------------------------------------------------- figures
export function Stat({
  label,
  value,
  sub,
  tone = "neutral",
  size = "figure",
  className,
  hint,
}: {
  label: ReactNode;
  value: ReactNode;
  sub?: ReactNode;
  tone?: Tone;
  size?: "hero" | "figure" | "title";
  className?: string;
  hint?: string;
}) {
  return (
    <div className={cn("min-w-0", className)} title={hint}>
      <div className="eyebrow truncate">{label}</div>
      <div
        className={cn(
          "num mt-1 truncate font-medium tracking-[-0.01em]",
          size === "hero"
            ? "text-hero"
            : size === "figure"
              ? "text-figure"
              : "text-title",
          tone === "neutral" ? "text-text" : TONE_TEXT[tone],
        )}
      >
        {value}
      </div>
      {sub && (
        <div className="num mt-1 truncate text-dense text-text-3">{sub}</div>
      )}
    </div>
  );
}

/** A labelled list of facts, two columns wide when there is room. */
export function Facts({
  items,
  className,
  columns = 1,
}: {
  items: { label: ReactNode; value: ReactNode; tone?: Tone; mono?: boolean }[];
  className?: string;
  columns?: 1 | 2 | 3;
}) {
  return (
    <dl
      className={cn(
        "grid gap-x-6",
        columns === 2 && "sm:grid-cols-2",
        columns === 3 && "sm:grid-cols-2 xl:grid-cols-3",
        className,
      )}
    >
      {items.map((item, i) => (
        <div
          key={i}
          className="flex min-w-0 items-baseline justify-between gap-4 border-b border-line-subtle py-2 last:border-b-0"
        >
          <dt className="shrink-0 text-dense text-text-3">{item.label}</dt>
          <dd
            className={cn(
              "num min-w-0 truncate text-right text-dense",
              item.mono && "font-mono text-caption",
              item.tone ? TONE_TEXT[item.tone] : "text-text",
            )}
          >
            {item.value}
          </dd>
        </div>
      ))}
    </dl>
  );
}

// ---------------------------------------------------------------- status
export type Status = "ok" | "warn" | "fault" | "info" | "idle" | "pending";
const STATUS: Record<Status, { icon: LucideIcon; tone: Tone }> = {
  ok: { icon: CheckCircle2, tone: "gain" },
  warn: { icon: AlertTriangle, tone: "warn" },
  fault: { icon: XCircle, tone: "loss" },
  info: { icon: Info, tone: "accent" },
  idle: { icon: CircleDashed, tone: "neutral" },
  pending: { icon: Clock3, tone: "neutral" },
};
/** Colour never stands alone: every status pairs an icon with a word. */
export function StatusMark({
  status,
  children,
  className,
  title,
}: {
  status: Status;
  children: ReactNode;
  className?: string;
  title?: string;
}) {
  const { icon: Icon, tone } = STATUS[status];
  return (
    <span
      title={title}
      className={cn(
        "inline-flex min-w-0 items-center gap-1.5 text-dense",
        TONE_TEXT[tone],
        className,
      )}
    >
      <Icon aria-hidden className="size-3.5 shrink-0" strokeWidth={2} />
      <span className="truncate">{children}</span>
    </span>
  );
}

export function Chip({
  tone = "neutral",
  children,
  className,
  icon: Icon,
  title,
}: {
  tone?: Tone;
  children: ReactNode;
  className?: string;
  icon?: LucideIcon;
  title?: string;
}) {
  return (
    <span
      title={title}
      className={cn(
        "inline-flex h-6 max-w-full shrink-0 items-center gap-1.5 rounded-chip px-2 text-caption font-medium",
        TONE_CHIP[tone],
        className,
      )}
    >
      {Icon && <Icon aria-hidden className="size-3.5 shrink-0" />}
      <span className="truncate">{children}</span>
    </span>
  );
}

/** A quiet progress bar: `value` of `max`, never invented when either is unknown. */
export function Meter({
  value,
  max,
  tone = "accent",
  label,
  className,
}: {
  value: number | null;
  max: number | null;
  tone?: Tone;
  label: string;
  className?: string;
}) {
  const known = value !== null && max !== null && max > 0;
  const ratio = known ? Math.max(0, Math.min(1, value / max)) : 0;
  const fill: Record<Tone, string> = {
    gain: "bg-gain",
    loss: "bg-loss",
    warn: "bg-warn",
    accent: "bg-accent",
    neutral: "bg-text-3",
  };
  return (
    <div
      role="meter"
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={known ? max : undefined}
      aria-valuenow={known ? value : undefined}
      className={cn(
        "h-1.5 w-full overflow-hidden rounded-full bg-raised",
        className,
      )}
    >
      <div
        className={cn(
          "h-full rounded-full opacity-80 transition-[width] duration-200 ease-out",
          fill[tone],
        )}
        style={{ width: `${ratio * 100}%` }}
      />
    </div>
  );
}

// ---------------------------------------------------------------- states
export function Empty({
  icon: Icon = CircleDashed,
  title,
  body,
  action,
  className,
}: {
  icon?: LucideIcon;
  title: ReactNode;
  body?: ReactNode;
  action?: ReactNode;
  className?: string;
}) {
  return (
    <div
      className={cn(
        "flex flex-col items-center justify-center gap-2 px-4 py-8 text-center",
        className,
      )}
    >
      <Icon aria-hidden className="size-5 text-text-4" strokeWidth={1.75} />
      <div className="text-body text-text-2">{title}</div>
      {body && <div className="max-w-sm text-dense text-text-3">{body}</div>}
      {action && <div className="mt-2">{action}</div>}
    </div>
  );
}

export function Skeleton({ className }: { className?: string }) {
  return (
    <div aria-hidden className={cn("skeleton h-4 rounded-chip", className)} />
  );
}
export function SkeletonRows({ rows = 4 }: { rows?: number }) {
  return (
    <div
      role="status"
      aria-label={STATE_TEXT.loading}
      className="space-y-3 py-2"
    >
      {Array.from({ length: rows }, (_, i) => (
        <Skeleton key={i} className={i % 2 ? "w-3/4" : "w-full"} />
      ))}
    </div>
  );
}

/**
 * The designed loading, error and unavailable states of one report. Renders
 * `children` only when the report is ready (or cached, with a note).
 */
export function Loadable({
  state,
  children,
  rows,
  unavailableText,
  hasValue = false,
}: {
  state: LoadState;
  children: ReactNode;
  rows?: number;
  unavailableText?: ReactNode;
  /** A previous value is on screen; keep it while a reload runs. */
  hasValue?: boolean;
}) {
  if ((state === "loading" || state === "idle") && !hasValue)
    return <SkeletonRows rows={rows} />;
  if (state === "error" && !hasValue)
    return (
      <Empty
        icon={XCircle}
        title={STATE_TEXT.error}
        body={STATE_TEXT.errorHint}
      />
    );
  if (state === "unavailable" && !hasValue)
    return <Empty title={unavailableText ?? STATE_TEXT.unavailable} />;
  return (
    <>
      {state === "cached" && (
        <p className="mb-3 text-caption text-text-3">{STATE_TEXT.cached}</p>
      )}
      {children}
    </>
  );
}

// --------------------------------------------------------------- buttons
type ButtonVariant = "quiet" | "default" | "primary";
const BUTTON: Record<ButtonVariant, string> = {
  quiet: "text-text-2 hover:bg-raised hover:text-text",
  default: "border border-line bg-raised text-text hover:border-line-strong",
  primary:
    "border border-accent-line bg-accent-soft text-text hover:border-accent",
};
export const Button = forwardRef<
  HTMLButtonElement,
  ButtonHTMLAttributes<HTMLButtonElement> & {
    variant?: ButtonVariant;
    icon?: LucideIcon;
    size?: "sm" | "md";
  }
>(function Button(
  {
    variant = "default",
    icon: Icon,
    size = "md",
    className,
    children,
    type = "button",
    ...rest
  },
  ref,
) {
  return (
    <button
      ref={ref}
      type={type}
      className={cn(
        "inline-flex shrink-0 cursor-pointer items-center justify-center gap-2 rounded-control font-medium whitespace-nowrap transition-[background-color,border-color,color,transform] duration-[120ms] ease-out active:translate-y-px disabled:cursor-not-allowed disabled:opacity-50",
        size === "md" ? "h-9 px-3 text-body" : "h-7 px-2.5 text-dense",
        BUTTON[variant],
        className,
      )}
      {...rest}
    >
      {Icon && (
        <Icon aria-hidden className="size-4 shrink-0" strokeWidth={1.75} />
      )}
      {children}
    </button>
  );
});

/** An icon-only button. `label` is its accessible name and tooltip. */
export const IconButton = forwardRef<
  HTMLButtonElement,
  ButtonHTMLAttributes<HTMLButtonElement> & { icon: LucideIcon; label: string }
>(function IconButton(
  { icon: Icon, label, className, type = "button", ...rest },
  ref,
) {
  return (
    <button
      ref={ref}
      type={type}
      aria-label={label}
      title={label}
      className={cn(
        "inline-flex size-9 shrink-0 cursor-pointer items-center justify-center rounded-control text-text-2 transition-colors duration-[120ms] ease-out hover:bg-raised hover:text-text disabled:cursor-not-allowed disabled:opacity-50",
        className,
      )}
      {...rest}
    >
      <Icon aria-hidden className="size-4" strokeWidth={1.75} />
    </button>
  );
});

/** Screen-reader only text. */
export const Hidden = ({ children }: { children: ReactNode }) => (
  <span className="sr-only">{children}</span>
);
