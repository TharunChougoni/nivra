import { useWorkspace } from "../app/workspace";
import { numeric } from "../data";
import { SHELL, instrumentName } from "../labels";
import { cn } from "../ui/cn";

const price = (v: number | null) =>
  v === null
    ? "—"
    : new Intl.NumberFormat("en-IN", {
        minimumFractionDigits: 2,
        maximumFractionDigits: 2,
      }).format(v);

/**
 * Streamed receipt prices for the scanner's prospects. Choosing one sets the
 * watched instrument, which drives the price chart.
 */
export function Ticker() {
  const [state, app] = useWorkspace();
  const rows = (
    Array.isArray(state.scanner?.items) ? state.scanner.items : []
  ).slice(0, 24);
  if (!rows.length) return null;
  return (
    <div
      role="toolbar"
      aria-label={SHELL.ticker}
      className="flex min-w-0 gap-1 overflow-x-auto border-b border-line-subtle px-4 py-1.5 [scrollbar-width:none] lg:px-6"
    >
      {rows.map((row) => {
        const key = row.instrument_key ?? "";
        const quote = state.quotes[key];
        const value = quote?.price ?? numeric(row.latest_screening_price);
        const change = numeric(row.sample_change_bps);
        const active = state.watch === key;
        return (
          <button
            key={key}
            type="button"
            aria-pressed={active}
            onClick={() => app.watch(key)}
            title={`${SHELL.watching}: ${instrumentName(key)}`}
            className={cn(
              "num inline-flex h-7 shrink-0 cursor-pointer items-center gap-2 rounded-control px-2.5 text-dense transition-colors duration-[120ms] ease-out",
              active
                ? "bg-accent-soft text-text ring-1 ring-accent-line/60"
                : "text-text-2 hover:bg-raised hover:text-text",
            )}
          >
            <span className="font-medium">
              {row.symbol ?? instrumentName(key)}
            </span>
            <span className="text-text">{price(value)}</span>
            {change !== null && (
              <span
                className={
                  change > 0
                    ? "text-gain"
                    : change < 0
                      ? "text-loss"
                      : "text-text-3"
                }
              >
                {change > 0 ? "+" : change < 0 ? "−" : ""}
                {(Math.abs(change) / 100).toFixed(2)}%
              </span>
            )}
          </button>
        );
      })}
    </div>
  );
}
