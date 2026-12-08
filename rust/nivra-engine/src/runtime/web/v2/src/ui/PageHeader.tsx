import type { ReactNode } from "react";
import type { RouteName } from "../data";
import { NAV } from "../labels";

/** Page title, its one-line purpose and page-level actions. */
export function PageHeader({
  route,
  actions,
  meta,
}: {
  route: RouteName;
  actions?: ReactNode;
  meta?: ReactNode;
}) {
  return (
    <div className="flex flex-wrap items-end gap-x-6 gap-y-3 pt-1 pb-1">
      <div className="min-w-0 flex-1">
        <h1 className="text-page font-semibold tracking-[-0.01em] text-text">
          {NAV[route].label}
        </h1>
        <p className="mt-0.5 text-body text-text-3">
          {meta ?? NAV[route].hint}
        </p>
      </div>
      {actions && (
        <div className="flex flex-wrap items-center gap-2">{actions}</div>
      )}
    </div>
  );
}
