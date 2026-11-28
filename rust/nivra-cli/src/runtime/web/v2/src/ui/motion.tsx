import { m } from "motion/react";
import type { ReactNode } from "react";
import { cn } from "./cn";

/** Shared easing and durations from the design system (docs/DASHBOARD.md). */
export const EASE_OUT = [0.22, 1, 0.36, 1] as const;
export const DURATION = { fast: 0.12, base: 0.18, slow: 0.22 } as const;

const container = {
  hidden: {},
  shown: { transition: { staggerChildren: 0.03 } },
};
export const rise = {
  hidden: { opacity: 0, y: 4 },
  shown: {
    opacity: 1,
    y: 0,
    transition: { duration: DURATION.base, ease: EASE_OUT },
  },
};

/** A route body: its direct `Rise` children fade and rise in, 30 ms apart. */
export function Stagger({
  children,
  className,
}: {
  children: ReactNode;
  className?: string;
}) {
  return (
    <m.div
      variants={container}
      initial="hidden"
      animate="shown"
      className={className}
    >
      {children}
    </m.div>
  );
}

export function Rise({
  children,
  className,
}: {
  children: ReactNode;
  className?: string;
}) {
  return (
    <m.div variants={rise} className={cn("min-w-0", className)}>
      {children}
    </m.div>
  );
}

/** Whether the owner asked the system for less motion. */
export function prefersReducedMotion(win?: Window | null): boolean {
  try {
    return !!win?.matchMedia?.("(prefers-reduced-motion: reduce)").matches;
  } catch {
    return false;
  }
}
