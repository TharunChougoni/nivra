// Pure ranking for the command palette: best matches first, capped per group.

export interface Rankable {
  label: string;
  hint?: string;
  group: string;
  /** Words that match but are not shown, such as an instrument key. */
  terms?: string;
}

/** 0 exact, 1 prefix, 2 word start, 3 inside the label, 4 hint or group; null when absent. */
export function matchScore(item: Rankable, query: string): number | null {
  const q = query.trim().toLowerCase();
  if (!q) return 0;
  const label = item.label.toLowerCase();
  if (label === q) return 0;
  if (label.startsWith(q)) return 1;
  if (label.split(/[\s·/|_-]+/).some((word) => word.startsWith(q))) return 2;
  if (label.includes(q)) return 3;
  if (
    `${item.hint ?? ""} ${item.group} ${item.terms ?? ""}`
      .toLowerCase()
      .includes(q)
  )
    return 4;
  return null;
}

/**
 * The matches for `query`, ordered by score, then by the group order given,
 * then shorter labels first; at most `perGroup` from one group and `limit` in all.
 */
export function rankCommands<T extends Rankable>(
  items: T[],
  query: string,
  groups: string[],
  { limit = 40, perGroup = 8 }: { limit?: number; perGroup?: number } = {},
): T[] {
  const scored = items
    .map((item, index) => ({ item, index, score: matchScore(item, query) }))
    .filter(
      (v): v is { item: T; index: number; score: number } => v.score !== null,
    )
    .sort(
      (a, b) =>
        a.score - b.score ||
        groups.indexOf(a.item.group) - groups.indexOf(b.item.group) ||
        a.item.label.length - b.item.label.length ||
        a.index - b.index,
    );
  const taken = new Map<string, number>();
  const out: T[] = [];
  for (const { item } of scored) {
    const n = taken.get(item.group) ?? 0;
    if (n >= perGroup) continue;
    taken.set(item.group, n + 1);
    out.push(item);
    if (out.length >= limit) break;
  }
  // Show results grouped, groups in their best match's order.
  const order = [...new Set(out.map((c) => c.group))];
  return order.flatMap((g) => out.filter((c) => c.group === g));
}
