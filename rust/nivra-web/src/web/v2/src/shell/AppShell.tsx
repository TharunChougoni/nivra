import { FileSearch, Lock, Menu, RefreshCw, Search } from "lucide-react";
import type { ReactNode } from "react";
import { useCallback, useEffect, useRef, useState } from "react";
import { useWindow, useWorkspace } from "../app/workspace";
import { conditionOf, modeOf } from "../model";
import { SHELL } from "../labels";
import type { RouteName } from "../data";
import { cn } from "../ui/cn";
import { IconButton } from "../ui/primitives";
import { CommandPalette } from "./CommandPalette";
import { Drawer } from "./Drawer";
import { EvidenceDrawer } from "./Evidence";
import { Brand, NavList, Wordmark } from "./Sidebar";
import { StateBanner } from "./StateBanner";
import {
  ConditionChip,
  FeedStatus,
  IstClock,
  ModeChip,
  SessionSelect,
  StreamStatus,
} from "./status";
import { Ticker } from "./Ticker";

export type Theme = "dark" | "light";

/** The frame around every page: navigation, status, ticker, overlays. */
export function AppShell({
  route,
  reader = false,
  theme,
  onTheme,
  children,
}: {
  route: RouteName | "missing";
  /** A full-height reader replaces the page below the top bar. */
  reader?: boolean;
  theme: Theme;
  onTheme: () => void;
  children: ReactNode;
}) {
  const [state, app] = useWorkspace();
  const win = useWindow();
  const [palette, setPalette] = useState(false);
  const [evidence, setEvidence] = useState(false);
  const [menu, setMenu] = useState(false);
  const mode = modeOf(state.meta, state.summary);
  const condition = conditionOf(state);
  const refreshing = state.snapshotState === "loading";
  const openEvidence = useCallback(() => setEvidence(true), []);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        setPalette((v) => !v);
      }
    };
    win.addEventListener("keydown", onKey);
    return () => win.removeEventListener("keydown", onKey);
  }, [win]);

  useEffect(() => setMenu(false), [route]);

  // The reader fills the viewport below the chrome; measure the chrome.
  const chrome = useRef<HTMLDivElement>(null);
  const [chromeHeight, setChromeHeight] = useState(56);
  useEffect(() => {
    const el = chrome.current;
    if (!el) return;
    const measure = () =>
      setChromeHeight(el.getBoundingClientRect().bottom + win.scrollY);
    measure();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    return () => observer.disconnect();
  }, [reader, win]);

  return (
    <div className="min-h-dvh" data-mode={mode.kind}>
      <a
        href="#content"
        className="sr-only focus:not-sr-only focus:fixed focus:top-2 focus:left-2 focus:z-[70] focus:rounded-control focus:bg-overlay focus:px-3 focus:py-2"
      >
        {SHELL.skip}
      </a>
      <div className="lg:grid lg:grid-cols-[232px_minmax(0,1fr)]">
        <aside className="sticky top-0 hidden h-dvh flex-col gap-6 overflow-y-auto border-r border-line-subtle px-3 py-4 lg:flex">
          <Brand live={mode.kind === "live"} />
          <NavList current={route} />
        </aside>
        <div className="min-w-0">
          <header
            ref={chrome}
            className="sticky top-0 z-30 border-b border-line-subtle bg-bg/85 backdrop-blur-md"
          >
            <div className="flex h-14 items-center gap-2 px-4 lg:gap-3 lg:px-6">
              <IconButton
                icon={Menu}
                label={SHELL.menu}
                onClick={() => setMenu(true)}
                className="-ml-2 lg:hidden"
              />
              <Wordmark size="sm" className="mr-1 lg:hidden" />
              <div className="flex min-w-0 items-center gap-2">
                <ConditionChip condition={condition} />
                <ModeChip mode={mode} />
              </div>
              <div className="ml-3 hidden items-center gap-5 xl:flex">
                <FeedStatus summary={state.summary} />
                <StreamStatus connection={state.connection} />
                <IstClock win={win} />
              </div>
              <div className="ml-auto flex items-center gap-1">
                <SessionSelect
                  state={state}
                  onSelect={app.selectSession}
                  className="mr-1 hidden md:inline-flex"
                />
                <button
                  type="button"
                  onClick={() => setPalette(true)}
                  aria-label={SHELL.paletteHint}
                  className="hidden h-8 cursor-pointer items-center gap-2 rounded-control border border-line bg-raised pr-1.5 pl-2.5 text-dense text-text-3 transition-colors duration-[120ms] hover:border-line-strong hover:text-text-2 md:inline-flex"
                >
                  <Search aria-hidden className="size-3.5" />
                  {SHELL.palette}
                  <kbd className="ml-3 rounded-chip border border-line px-1 text-caption text-text-4">
                    {SHELL.paletteShortcut}
                  </kbd>
                </button>
                <IconButton
                  icon={Search}
                  label={SHELL.paletteHint}
                  onClick={() => setPalette(true)}
                  className="md:hidden"
                />
                <IconButton
                  icon={RefreshCw}
                  label={refreshing ? SHELL.refreshing : SHELL.refresh}
                  onClick={() => void app.refresh()}
                  className={cn(refreshing && "[&_svg]:animate-spin")}
                />
                <IconButton
                  icon={FileSearch}
                  label={SHELL.evidenceHint}
                  onClick={openEvidence}
                />
                <IconButton
                  icon={Lock}
                  label={SHELL.lockHint}
                  onClick={() => app.lock()}
                  className="max-sm:hidden"
                />
              </div>
            </div>
            <div className="flex h-9 items-center gap-5 overflow-x-auto border-t border-line-subtle px-4 [scrollbar-width:none] xl:hidden">
              <FeedStatus summary={state.summary} />
              <StreamStatus connection={state.connection} />
              <IstClock win={win} />
            </div>
          </header>
          {reader ? (
            <main
              id="content"
              tabIndex={-1}
              className="flex min-h-[420px] flex-col outline-none"
              style={{ height: `calc(100dvh - ${chromeHeight}px)` }}
            >
              {children}
            </main>
          ) : (
            <>
              <Ticker />
              <main
                id="content"
                tabIndex={-1}
                className="mx-auto max-w-[1600px] space-y-4 px-4 py-5 outline-none lg:px-6 min-[1440px]:px-8 min-[1440px]:py-6"
              >
                <StateBanner
                  condition={condition}
                  onRefresh={() => void app.refresh()}
                  refreshing={refreshing}
                />
                {children}
              </main>
            </>
          )}
        </div>
      </div>
      <Drawer
        open={menu}
        onOpenChange={setMenu}
        side="left"
        title={SHELL.menu}
        closeLabel={SHELL.closeMenu}
        hideHeader
        className="w-[280px]"
      >
        <div className="flex h-full flex-col gap-6 px-3 py-4">
          <Brand live={mode.kind === "live"} />
          <NavList
            current={route}
            onNavigate={() => setMenu(false)}
            layout="nav-mobile"
          />
          <div className="mt-auto space-y-3 border-t border-line-subtle px-2 pt-4">
            <SessionSelect
              state={state}
              onSelect={app.selectSession}
              className="w-full [&_select]:w-full"
            />
            <button
              type="button"
              onClick={() => app.lock()}
              className="inline-flex h-9 w-full cursor-pointer items-center gap-2 rounded-control px-2 text-body text-text-2 hover:bg-raised"
            >
              <Lock aria-hidden className="size-4" />
              {SHELL.lock}
            </button>
          </div>
        </div>
      </Drawer>
      <CommandPalette
        open={palette}
        onOpenChange={setPalette}
        onEvidence={openEvidence}
        theme={theme}
        onTheme={onTheme}
      />
      <EvidenceDrawer open={evidence} onOpenChange={setEvidence} />
    </div>
  );
}
