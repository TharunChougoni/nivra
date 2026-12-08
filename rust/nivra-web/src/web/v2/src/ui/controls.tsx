import * as RadixTabs from "@radix-ui/react-tabs";
import * as RadixTooltip from "@radix-ui/react-tooltip";
import { AnimatePresence, m } from "motion/react";
import { Check, ChevronRight, Copy } from "lucide-react";
import type { ReactNode } from "react";
import { useEffect, useId, useRef, useState } from "react";
import { cn } from "./cn";
import { DURATION, EASE_OUT, prefersReducedMotion } from "./motion";
import { SHELL, shortId } from "../labels";

// ---------------------------------------------------------------- tooltip
export function Tip({
  content,
  children,
  side = "top",
}: {
  content: ReactNode;
  children: ReactNode;
  side?: "top" | "bottom" | "left" | "right";
}) {
  return (
    <RadixTooltip.Root delayDuration={300}>
      <RadixTooltip.Trigger asChild>{children}</RadixTooltip.Trigger>
      <RadixTooltip.Portal>
        <RadixTooltip.Content
          side={side}
          sideOffset={6}
          className="z-50 max-w-xs rounded-control border border-line bg-overlay px-2.5 py-1.5 text-caption text-text-2 shadow-pop"
        >
          {content}
        </RadixTooltip.Content>
      </RadixTooltip.Portal>
    </RadixTooltip.Root>
  );
}

// ------------------------------------------------------------------- tabs
/** Tabs with a shared-layout underline that slides to the active tab. */
export function Tabs<K extends string>({
  value,
  onChange,
  items,
  children,
  label,
  className,
}: {
  value: K;
  onChange: (value: K) => void;
  items: { value: K; label: ReactNode; count?: number | null }[];
  children?: ReactNode;
  label: string;
  className?: string;
}) {
  const layout = useId();
  return (
    <RadixTabs.Root
      value={value}
      onValueChange={(v) => onChange(v as K)}
      className={className}
    >
      <RadixTabs.List
        aria-label={label}
        className="flex min-w-0 gap-1 overflow-x-auto border-b border-line-subtle px-2"
      >
        {items.map((item) => (
          <RadixTabs.Trigger
            key={item.value}
            value={item.value}
            className="relative flex h-10 shrink-0 cursor-pointer items-center gap-2 px-2.5 text-body text-text-3 transition-colors duration-[120ms] hover:text-text-2 data-[state=active]:text-text"
          >
            {item.label}
            {item.count != null && (
              <span className="num rounded-chip bg-raised px-1.5 text-caption text-text-3">
                {item.count}
              </span>
            )}
            {item.value === value && (
              <m.span
                layoutId={`tab-${layout}`}
                transition={{ duration: DURATION.slow, ease: EASE_OUT }}
                className="absolute inset-x-2 -bottom-px h-0.5 rounded-full bg-accent"
              />
            )}
          </RadixTabs.Trigger>
        ))}
      </RadixTabs.List>
      {children}
    </RadixTabs.Root>
  );
}
export const TabPanel = RadixTabs.Content;

// ------------------------------------------------------------- disclosure
/** A quiet row that expands its body with a short height transition. */
export function Disclosure({
  summary,
  children,
  defaultOpen = false,
  className,
  summaryClassName,
}: {
  summary: ReactNode;
  children: ReactNode;
  defaultOpen?: boolean;
  className?: string;
  summaryClassName?: string;
}) {
  const [open, setOpen] = useState(defaultOpen);
  const id = useId();
  return (
    <div className={className}>
      <button
        type="button"
        aria-expanded={open}
        aria-controls={id}
        onClick={() => setOpen((v) => !v)}
        className={cn(
          "group flex w-full min-w-0 cursor-pointer items-center gap-1.5 rounded-control text-left text-dense text-text-3 transition-colors duration-[120ms] hover:text-text-2",
          summaryClassName,
        )}
      >
        <ChevronRight
          aria-hidden
          className={cn(
            "size-3.5 shrink-0 transition-transform duration-[180ms] ease-out",
            open && "rotate-90",
          )}
        />
        <span className="min-w-0 flex-1">{summary}</span>
      </button>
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
    </div>
  );
}

// ------------------------------------------------------------------ hash
/** A hash or id: the first eight characters, the full value on hover and copy. */
export function Hash({
  value,
  className,
}: {
  value: unknown;
  className?: string;
}) {
  const { text, title } = shortId(value);
  const [copied, setCopied] = useState(false);
  const full = value == null ? "" : String(value);
  return (
    <span className={cn("inline-flex items-center gap-1", className)}>
      <span title={title} className="font-mono text-caption text-text-2">
        {text}
      </span>
      {full && title && (
        <button
          type="button"
          aria-label={`${SHELL.copy} ${full}`}
          onClick={() => {
            void navigator.clipboard?.writeText(full).then(() => {
              setCopied(true);
              setTimeout(() => setCopied(false), 1200);
            });
          }}
          className="inline-flex size-5 cursor-pointer items-center justify-center rounded-chip text-text-4 hover:bg-raised hover:text-text-2"
        >
          {copied ? (
            <Check aria-hidden className="size-3" />
          ) : (
            <Copy aria-hidden className="size-3" />
          )}
        </button>
      )}
    </span>
  );
}

// ---------------------------------------------------------------- number
/**
 * A figure that tweens to its new value in 280 ms instead of jumping, so a
 * change is visible without a flash. Reduced motion shows it at once.
 */
export function Tween({
  value,
  format,
}: {
  value: number | null;
  format: (v: number | null) => string;
}) {
  const [shown, setShown] = useState(value);
  const from = useRef(value);
  useEffect(() => {
    const start = from.current;
    from.current = value;
    if (
      value === null ||
      start === null ||
      start === value ||
      prefersReducedMotion(typeof window === "undefined" ? null : window) ||
      typeof requestAnimationFrame === "undefined"
    ) {
      setShown(value);
      return;
    }
    const began = performance.now();
    let frame = 0;
    const step = (now: number) => {
      const t = Math.min(1, (now - began) / 280);
      const eased = 1 - Math.pow(1 - t, 3);
      setShown(start + (value - start) * eased);
      if (t < 1) frame = requestAnimationFrame(step);
    };
    frame = requestAnimationFrame(step);
    return () => cancelAnimationFrame(frame);
  }, [value]);
  return <>{format(shown)}</>;
}
