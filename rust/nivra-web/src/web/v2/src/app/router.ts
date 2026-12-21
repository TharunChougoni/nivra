import { useEffect, useState } from "react";
import { route } from "../data";
import type { Route, RouteName } from "../data";

/** The current hash route; `#/models` and `#/runs/*` land on the lanes. */
export function useRoute(win: Window): Route {
  const [current, setCurrent] = useState(() => route(win.location.hash));
  useEffect(() => {
    const update = () => setCurrent(route(win.location.hash));
    win.addEventListener("hashchange", update);
    return () => win.removeEventListener("hashchange", update);
  }, [win]);
  return current;
}

export const hrefFor = (name: RouteName) => `#/${name}`;
/** The lane reader for one lane, optionally opened at one turn. */
export const laneHref = (lane: string, turn?: string) =>
  `#/lanes/${lane}${turn ? `/${encodeURIComponent(turn)}` : ""}`;
/** One catalog instrument, opened on the Instruments page. */
export const instrumentHref = (key: string, symbol?: string | null) =>
  `#/instruments/${encodeURIComponent(key)}${symbol ? `/${encodeURIComponent(symbol)}` : ""}`;
/** One instrument focused in the main candlestick chart on the Charts page. */
export const chartHref = (key: string, symbol?: string | null) =>
  `#/charts/${encodeURIComponent(key)}${symbol ? `/${encodeURIComponent(symbol)}` : ""}`;
export function navigate(win: Window, name: RouteName) {
  win.location.hash = `/${name}`;
}
