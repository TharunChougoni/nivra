import { m } from "motion/react";
import type { RouteName } from "../data";
import { NAV, SHELL } from "../labels";
import { hrefFor } from "../app/router";
import { cn } from "../ui/cn";
import { DURATION, EASE_OUT } from "../ui/motion";
import { NAV_TREE, ROUTE_ICONS } from "./nav";

/**
 * The wordmark: "nivra" in tight semibold type with a sage full stop. Text,
 * not an image, so it stays crisp and takes the theme's colours.
 */
export function Wordmark({
  size = "md",
  className,
}: {
  size?: "sm" | "md" | "lg";
  className?: string;
}) {
  return (
    <span
      role="img"
      aria-label={SHELL.brand}
      className={cn(
        "inline-flex items-baseline font-semibold tracking-[-0.035em] text-text select-none",
        size === "sm" && "text-[17px] leading-none",
        size === "md" && "text-[20px] leading-none",
        size === "lg" && "text-[26px] leading-none",
        className,
      )}
    >
      <span aria-hidden>nivra</span>
      <span
        aria-hidden
        className={cn(
          "ml-[0.06em] inline-block translate-y-[-0.02em] rounded-[1px] bg-gain",
          "size-[0.22em]",
        )}
      />
    </span>
  );
}

export function Brand({ live = false }: { live?: boolean }) {
  return (
    <div className="flex flex-col gap-1.5 px-3 pt-1">
      <Wordmark />
      <span className={cn("eyebrow", live && "text-live!")}>
        {live ? SHELL.brandSubLive : SHELL.brandSub}
      </span>
    </div>
  );
}

/** Grouped navigation with a shared-layout highlight on the current page. */
export function NavList({
  current,
  onNavigate,
  layout = "nav",
}: {
  current: RouteName | "missing";
  onNavigate?: () => void;
  layout?: string;
}) {
  return (
    <nav aria-label={SHELL.pages} className="space-y-5">
      {NAV_TREE.map(({ group, routes }) => (
        <div key={group}>
          <div className="eyebrow px-3 pb-1.5">{group}</div>
          <ul className="space-y-0.5">
            {routes.map((name: RouteName) => {
              const Icon = ROUTE_ICONS[name];
              const active = current === name;
              return (
                <li key={name}>
                  <a
                    href={hrefFor(name)}
                    onClick={onNavigate}
                    aria-current={active ? "page" : undefined}
                    className={cn(
                      "relative flex h-9 items-center gap-3 rounded-control px-3 text-body transition-colors duration-[120ms] ease-out",
                      active
                        ? "text-text"
                        : "text-text-2 hover:bg-raised hover:text-text",
                    )}
                  >
                    {active && (
                      <m.span
                        layoutId={layout}
                        transition={{ duration: DURATION.slow, ease: EASE_OUT }}
                        className="absolute inset-0 rounded-control border border-accent-line/50 bg-accent-soft"
                      />
                    )}
                    <Icon
                      aria-hidden
                      strokeWidth={1.75}
                      className={cn(
                        "relative size-4 shrink-0",
                        active ? "text-accent" : "text-text-3",
                      )}
                    />
                    <span className="relative truncate">{NAV[name].label}</span>
                  </a>
                </li>
              );
            })}
          </ul>
        </div>
      ))}
    </nav>
  );
}
