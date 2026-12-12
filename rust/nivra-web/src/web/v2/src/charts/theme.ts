// Chart colours come from the same CSS tokens as the rest of the workspace,
// read at draw time so a theme swap redraws in the new values.
export type SeriesIndex = 1 | 2 | 3 | 4 | 5 | 6;

export function token(name: string, doc?: Document | null): string {
  const root = doc?.documentElement;
  const view = doc?.defaultView;
  if (!root || !view) return "";
  return view.getComputedStyle(root).getPropertyValue(name).trim();
}

/** `oklch(L C H)` with an alpha channel; other colour strings pass through. */
export function withAlpha(color: string, alpha: number): string {
  const m = /^oklch\(([^/)]+)\)$/.exec(color);
  return m ? `oklch(${m[1].trim()} / ${alpha})` : color;
}

export function chartTheme(doc?: Document | null) {
  const read = (name: string, fallback: string) => token(name, doc) || fallback;
  return {
    loss: read("--c-loss","currentColor"),
    grid: read("--c-line-subtle", "#282522"),
    axis: read("--c-line-strong", "#4b4742"),
    tick: read("--c-text-3", "#97938d"),
    gap: read("--c-raised", "#201e1b"),
    baseline: read("--c-text-4", "#726e68"),
    series: (i: SeriesIndex) => read(`--c-series-${i}`, "#84a9c9"),
    font: "12px Inter, ui-sans-serif, system-ui, sans-serif",
  };
}
