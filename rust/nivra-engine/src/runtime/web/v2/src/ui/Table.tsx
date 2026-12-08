import type { ReactNode } from "react";
import { cn } from "./cn";

export interface Column<T> {
  key: string;
  header: ReactNode;
  render: (row: T, index: number) => ReactNode;
  /** Numbers align right and use tabular figures. */
  numeric?: boolean;
  className?: string;
  /** Hidden below this breakpoint to keep phone tables readable. */
  hideBelow?: "sm" | "md" | "lg";
}

const HIDE = { sm: "max-sm:hidden", md: "max-md:hidden", lg: "max-lg:hidden" };

/** A dense, aligned table that scrolls inside its panel on narrow screens. */
export function Table<T>({
  columns,
  rows,
  rowKey,
  onRowClick,
  selected,
  caption,
  empty,
  className,
  maxHeight,
}: {
  columns: Column<T>[];
  rows: T[];
  rowKey: (row: T, index: number) => string;
  onRowClick?: (row: T) => void;
  selected?: (row: T) => boolean;
  caption: string;
  empty?: ReactNode;
  className?: string;
  /** Scroll the body inside the panel past this height; the header stays. */
  maxHeight?: string;
}) {
  if (!rows.length && empty) return <>{empty}</>;
  return (
    <div
      className={cn("min-w-0 overflow-auto", maxHeight, className)}
      tabIndex={0}
      role="region"
      aria-label={caption}
    >
      <table className="w-full border-collapse text-dense">
        <caption className="sr-only">{caption}</caption>
        <thead className="sticky top-0 z-[1] bg-surface">
          <tr>
            {columns.map((c) => (
              <th
                key={c.key}
                scope="col"
                className={cn(
                  "h-9 border-b border-line-subtle px-3 text-caption font-medium whitespace-nowrap text-text-3 first:pl-4 last:pr-4",
                  c.numeric ? "text-right" : "text-left",
                  c.hideBelow && HIDE[c.hideBelow],
                  c.className,
                )}
              >
                {c.header}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((row, i) => {
            const active = selected?.(row) ?? false;
            return (
              <tr
                key={rowKey(row, i)}
                onClick={onRowClick ? () => onRowClick(row) : undefined}
                onKeyDown={
                  onRowClick
                    ? (e) => {
                        if (e.key === "Enter" || e.key === " ") {
                          e.preventDefault();
                          onRowClick(row);
                        }
                      }
                    : undefined
                }
                tabIndex={onRowClick ? 0 : undefined}
                aria-current={active ? "true" : undefined}
                className={cn(
                  "border-b border-line-subtle last:border-b-0",
                  onRowClick &&
                    "cursor-pointer transition-colors duration-[120ms] ease-out hover:bg-raised",
                  active && "bg-accent-soft hover:bg-accent-soft",
                )}
              >
                {columns.map((c) => (
                  <td
                    key={c.key}
                    className={cn(
                      "h-10 px-3 whitespace-nowrap text-text first:pl-4 last:pr-4",
                      c.numeric && "num text-right",
                      c.hideBelow && HIDE[c.hideBelow],
                      c.className,
                    )}
                  >
                    {c.render(row, i)}
                  </td>
                ))}
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}
