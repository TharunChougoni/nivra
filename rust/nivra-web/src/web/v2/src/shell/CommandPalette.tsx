import * as Dialog from "@radix-ui/react-dialog";
import { AnimatePresence, m } from "motion/react";
import {
  CalendarDays,
  CornerDownLeft,
  FileSearch,
  Lock,
  Moon,
  RefreshCw,
  Search,
  Sun,
  TrendingUp,
} from "lucide-react";
import type { LucideIcon } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import type { RouteName } from "../data";
import { sessionKey, sessions } from "../data";
import type { CatalogInstrument } from "../types";
import { instrumentLabel } from "../model";
import { NAV, SHELL, classLabel, plain } from "../labels";
import { instrumentHref, navigate } from "../app/router";
import { catalogRecord } from "../pages/shared";
import { rankCommands } from "./rank";
import { useWindow, useWorkspace } from "../app/workspace";
import { cn } from "../ui/cn";
import { DURATION, EASE_OUT } from "../ui/motion";
import { ROUTE_ICONS } from "./nav";

const GROUP_ORDER = [
  SHELL.paletteGroups.pages,
  SHELL.paletteGroups.actions,
  SHELL.paletteGroups.instruments,
  SHELL.paletteGroups.sessions,
];

export interface PaletteCommand {
  id: string;
  group: string;
  label: string;
  hint?: string;
  terms?: string;
  icon: LucideIcon;
  run: () => void;
}

export function CommandPalette({
  open,
  onOpenChange,
  onEvidence,
  theme,
  onTheme,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onEvidence: () => void;
  theme: "dark" | "light";
  onTheme: () => void;
}) {
  const [state, app] = useWorkspace();
  const win = useWindow();
  const [query, setQuery] = useState("");
  const [active, setActive] = useState(0);
  const list = useRef<HTMLDivElement>(null);
  const [hits, setHits] = useState<CatalogInstrument[]>([]);
  const [searching, setSearching] = useState(false);

  // The whole instrument catalog, searched on the server as the owner types.
  useEffect(() => {
    const q = query.trim();
    if (!open || q.length < 2) {
      setHits([]);
      setSearching(false);
      return;
    }
    let current = true;
    setSearching(true);
    const timer = setTimeout(() => {
      app.api
        .instruments({ scope: "all", q, limit: 25 })
        .then((body) => {
          if (current) setHits(body?.unavailable ? [] : (body?.items ?? []));
        })
        .catch(() => {
          if (current) setHits([]);
        })
        .finally(() => {
          if (current) setSearching(false);
        });
    }, 180);
    return () => {
      current = false;
      clearTimeout(timer);
    };
  }, [query, open, app]);

  const commands = useMemo<PaletteCommand[]>(() => {
    const pages = (Object.keys(NAV) as RouteName[])
      .filter((n) => n !== "strategies")
      .map((name) => ({
        id: `page:${name}`,
        group: SHELL.paletteGroups.pages,
        label: NAV[name].label,
        hint: NAV[name].hint,
        icon: ROUTE_ICONS[name],
        run: () => navigate(win, name),
      }));
    const actions: PaletteCommand[] = [
      {
        id: "refresh",
        group: SHELL.paletteGroups.actions,
        label: SHELL.refresh,
        icon: RefreshCw,
        run: () => void app.refresh(),
      },
      {
        id: "evidence",
        group: SHELL.paletteGroups.actions,
        label: SHELL.evidence,
        hint: SHELL.evidenceHint,
        icon: FileSearch,
        run: onEvidence,
      },
      {
        id: "theme",
        group: SHELL.paletteGroups.actions,
        label: theme === "dark" ? SHELL.themeLight : SHELL.themeDark,
        icon: theme === "dark" ? Sun : Moon,
        run: onTheme,
      },
      {
        id: "lock",
        group: SHELL.paletteGroups.actions,
        label: SHELL.lock,
        hint: SHELL.lockHint,
        icon: Lock,
        run: () => app.lock(),
      },
    ];
    const sessionRows = sessions(state, state.meta).map((r) => ({
      id: `session:${sessionKey(r)}`,
      group: SHELL.paletteGroups.sessions,
      label: `${SHELL.session} ${r.id?.date ?? ""}`,
      hint: r.current ? SHELL.sessionCurrent : undefined,
      icon: CalendarDays,
      run: () => app.selectSession(sessionKey(r)),
    }));
    const instruments = hits.map((c) => ({
      id: `instrument:${c.instrument_key}`,
      group: SHELL.paletteGroups.instruments,
      label: instrumentLabel(catalogRecord(c)).primary,
      hint: [classLabel(c.kind), plain(c.segment)].join(" · "),
      terms: [c.instrument_key, c.symbol, c.underlying_symbol].join(" "),
      icon: TrendingUp,
      run: () => {
        win.location.hash = instrumentHref(c.instrument_key, c.symbol).slice(1);
      },
    }));
    return [...pages, ...actions, ...sessionRows, ...instruments];
  }, [
    state.sessions,
    state.summary,
    state.meta,
    hits,
    theme,
    app,
    win,
    onEvidence,
    onTheme,
  ]);

  const shown = useMemo(() => {
    const q = query.trim();
    if (!q)
      return commands.filter(
        (c) => c.group !== SHELL.paletteGroups.instruments,
      );
    return rankCommands(commands, q, GROUP_ORDER, { limit: 40, perGroup: 12 });
  }, [commands, query]);

  useEffect(() => setActive(0), [query, open]);
  useEffect(() => {
    if (!open) setQuery("");
  }, [open]);
  useEffect(() => {
    list.current
      ?.querySelector(`[data-index="${active}"]`)
      ?.scrollIntoView?.({ block: "nearest" });
  }, [active]);

  const run = (command?: PaletteCommand) => {
    if (!command) return;
    onOpenChange(false);
    command.run();
  };

  let lastGroup = "";
  return (
    <Dialog.Root open={open} onOpenChange={onOpenChange}>
      <AnimatePresence>
        {open && (
          <Dialog.Portal forceMount>
            <Dialog.Overlay asChild forceMount>
              <m.div
                className="fixed inset-0 z-40 bg-scrim backdrop-blur-[3px]"
                initial={{ opacity: 0 }}
                animate={{ opacity: 1 }}
                exit={{ opacity: 0, transition: { duration: DURATION.fast } }}
                transition={{ duration: DURATION.base }}
              />
            </Dialog.Overlay>
            <Dialog.Content
              asChild
              forceMount
              aria-describedby={undefined}
              onKeyDown={(e) => {
                if (e.key === "ArrowDown") {
                  e.preventDefault();
                  setActive((i) => Math.min(shown.length - 1, i + 1));
                } else if (e.key === "ArrowUp") {
                  e.preventDefault();
                  setActive((i) => Math.max(0, i - 1));
                } else if (e.key === "Enter") {
                  e.preventDefault();
                  run(shown[active]);
                }
              }}
            >
              <m.div
                initial={{ opacity: 0, y: -8, scale: 0.985 }}
                animate={{ opacity: 1, y: 0, scale: 1 }}
                exit={{
                  opacity: 0,
                  y: -4,
                  transition: { duration: DURATION.fast },
                }}
                transition={{ duration: DURATION.slow, ease: EASE_OUT }}
                className="fixed top-[12vh] left-1/2 z-50 w-[min(640px,calc(100vw-32px))] -translate-x-1/2 overflow-hidden rounded-dialog border border-line bg-overlay/95 shadow-dialog backdrop-blur-md"
              >
                <Dialog.Title className="sr-only">{SHELL.palette}</Dialog.Title>
                <div className="flex items-center gap-3 border-b border-line-subtle px-4">
                  <Search aria-hidden className="size-4 text-text-3" />
                  <input
                    autoFocus
                    value={query}
                    onChange={(e) => setQuery(e.target.value)}
                    placeholder={SHELL.palettePlaceholder}
                    aria-label={SHELL.palettePlaceholder}
                    aria-controls="palette-list"
                    aria-activedescendant={
                      shown[active] ? `palette-${shown[active].id}` : undefined
                    }
                    role="combobox"
                    aria-expanded
                    className="h-12 min-w-0 flex-1 bg-transparent text-body text-text outline-none placeholder:text-text-4"
                  />
                  <kbd className="rounded-chip border border-line px-1.5 text-caption text-text-3">
                    Esc
                  </kbd>
                </div>
                <div
                  ref={list}
                  id="palette-list"
                  role="listbox"
                  aria-label={SHELL.palette}
                  className="max-h-[min(420px,60vh)] overflow-y-auto p-2"
                >
                  {!shown.length && !searching && (
                    <p className="px-3 py-6 text-center text-dense text-text-3">
                      {SHELL.paletteEmpty}
                    </p>
                  )}
                  {shown.map((c, i) => {
                    const header = c.group !== lastGroup;
                    lastGroup = c.group;
                    const Icon = c.icon;
                    return (
                      <div key={c.id}>
                        {header && (
                          <div className="eyebrow px-3 pt-2 pb-1">
                            {c.group}
                          </div>
                        )}
                        <div
                          id={`palette-${c.id}`}
                          role="option"
                          aria-selected={i === active}
                          data-index={i}
                          onMouseMove={() => setActive(i)}
                          onClick={() => run(c)}
                          className={cn(
                            "flex h-10 cursor-pointer items-center gap-3 rounded-control px-3 text-body",
                            i === active
                              ? "bg-raised text-text"
                              : "text-text-2",
                          )}
                        >
                          <Icon
                            aria-hidden
                            className="size-4 shrink-0 text-text-3"
                            strokeWidth={1.75}
                          />
                          <span className="truncate">{c.label}</span>
                          {c.hint && (
                            <span className="hidden truncate text-dense text-text-3 sm:inline">
                              {c.hint}
                            </span>
                          )}
                          {i === active && (
                            <CornerDownLeft
                              aria-hidden
                              className="ml-auto size-3.5 shrink-0 text-text-3"
                            />
                          )}
                        </div>
                      </div>
                    );
                  })}
                </div>
                {(searching || query.trim().length < 2) && (
                  <p
                    role="status"
                    className="border-t border-line-subtle px-4 py-2 text-caption text-text-4"
                  >
                    {searching
                      ? SHELL.paletteSearching
                      : SHELL.paletteCatalogHint}
                  </p>
                )}
              </m.div>
            </Dialog.Content>
          </Dialog.Portal>
        )}
      </AnimatePresence>
    </Dialog.Root>
  );
}
