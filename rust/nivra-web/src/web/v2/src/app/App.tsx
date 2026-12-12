import { lazy, Suspense } from "react";
import { SleevePage } from "../pages/Sleeve";
import { ProgressPage, ScoreboardPage } from "../pages/Progress";
import * as Tooltip from "@radix-ui/react-tooltip";
import { LazyMotion, MotionConfig, domAnimation } from "motion/react";
import { Compass } from "lucide-react";
import type { ComponentType } from "react";
import { useEffect, useState } from "react";
import type { Controller } from "../controller";
import type { RouteName } from "../data";
import { SHELL } from "../labels";
import { AppShell } from "../shell/AppShell";
import type { Theme } from "../shell/AppShell";
import { Unlock } from "../shell/Unlock";
import { Empty } from "../ui/primitives";
import { BacktestPage } from "../pages/Backtest";
import { HealthPage } from "../pages/Health";
import { InstrumentsPage } from "../pages/Instruments";
import { LanesPage } from "../pages/lanes/Lanes";
import { LaneReader } from "../pages/lanes/Reader";
import { OverviewPage } from "../pages/Overview";
import { PortfolioPage } from "../pages/Portfolio";
import { ResearchPage } from "../pages/research/Research";
import { ScannerPage } from "../pages/Scanner";
import { SessionsPage } from "../pages/Sessions";
import { StrategiesPage } from "../pages/Strategies";
import { hrefFor, useRoute } from "./router";
import { WorkspaceProvider, useWindow, useWorkspace } from "./workspace";

const Charts = lazy(() => import("../pages/Charts"));
const PAGES: Record<RouteName, ComponentType> = {
  overview: OverviewPage,
  charts: () => (
    <Suspense>
      <Charts />
    </Suspense>
  ),
  "sleeve/options": () => <SleevePage desk="options" />,
  "sleeve/intraday": () => <SleevePage desk="cash_intraday" />,
  "sleeve/swing": () => <SleevePage desk="cash_swing" />,
  portfolio: PortfolioPage,
  instruments: InstrumentsPage,
  lanes: LanesPage,
  progress: ProgressPage,
  scoreboard: ScoreboardPage,
  research: ResearchPage,
  scanner: ScannerPage,
  strategies: StrategiesPage,
  backtest: BacktestPage,
  sessions: SessionsPage,
  health: HealthPage,
};

const THEME_KEY = "nivra-theme";
function savedTheme(win: Window): Theme {
  try {
    return win.localStorage.getItem(THEME_KEY) === "light" ? "light" : "dark";
  } catch {
    return "dark";
  }
}

function Workspace() {
  const [state] = useWorkspace();
  const win = useWindow();
  const current = useRoute(win);
  const route = current.name;
  const [theme, setTheme] = useState<Theme>(() => savedTheme(win));
  useEffect(() => {
    win.document.documentElement.dataset.theme = theme;
    try {
      win.localStorage.setItem(THEME_KEY, theme);
    } catch {
      // A blocked store only loses the preference.
    }
  }, [theme, win]);
  // The form stays mounted while a token is checked, so a refusal can be shown.
  if (!state.meta) return <Unlock />;
  const Page = route === "missing" ? null : PAGES[route];
  const reader = route === "lanes" && current.lane;
  return (
    <AppShell
      route={route}
      reader={!!reader}
      theme={theme}
      onTheme={() => setTheme((t) => (t === "dark" ? "light" : "dark"))}
    >
      {reader ? (
        <LaneReader
          key={current.lane}
          lane={current.lane!}
          turn={current.turn}
        />
      ) : Page ? (
        <Page key={route} />
      ) : (
        <Empty
          icon={Compass}
          title={SHELL.missing}
          action={
            <a
              className="text-accent underline-offset-2 hover:underline"
              href={hrefFor("overview")}
            >
              {SHELL.missingAction}
            </a>
          }
        />
      )}
    </AppShell>
  );
}

export function App({
  controller,
  win,
}: {
  controller: Controller;
  win: Window;
}) {
  return (
    <WorkspaceProvider controller={controller} win={win}>
      <LazyMotion features={domAnimation} strict>
        <MotionConfig reducedMotion="user">
          <Tooltip.Provider delayDuration={300}>
            <Workspace />
          </Tooltip.Provider>
        </MotionConfig>
      </LazyMotion>
    </WorkspaceProvider>
  );
}
