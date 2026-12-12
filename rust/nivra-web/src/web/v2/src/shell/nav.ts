import {
  Activity,
  CalendarDays,
  FlaskConical,
  History,
  Layers,
  LayoutDashboard,
  Microscope,
  MessagesSquare,
  Radar,
  Wallet,
} from "lucide-react";
import type { LucideIcon } from "lucide-react";
import type { RouteName } from "../data";
import { NAV, NAV_GROUPS } from "../labels";

export const ROUTE_ICONS: Record<RouteName, LucideIcon> = {
  overview: LayoutDashboard,
  charts: Activity,
  "sleeve/options": Layers,
  "sleeve/intraday": Activity,
  "sleeve/swing": History,
  portfolio: Wallet,
  instruments: Layers,
  lanes: MessagesSquare,
  progress: Activity,
  scoreboard: Layers,
  research: Microscope,
  scanner: Radar,
  strategies: FlaskConical,
  backtest: History,
  sessions: CalendarDays,
  health: Activity,
};

/** Navigation in display order, grouped. */
export const NAV_TREE = NAV_GROUPS.map((group) => ({
  group,
  routes: (Object.keys(NAV) as RouteName[]).filter(
    (r) => r !== "strategies" && NAV[r].group === group,
  ),
}));
