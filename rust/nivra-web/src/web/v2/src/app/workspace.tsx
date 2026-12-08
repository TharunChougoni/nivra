import { createContext, useContext, useSyncExternalStore } from "react";
import type { ReactNode } from "react";
import type { Controller } from "../controller";
import type { WorkspaceState } from "../types";

const WorkspaceContext = createContext<Controller | null>(null);
const WindowContext = createContext<Window | null>(null);

export function WorkspaceProvider({
  controller,
  win,
  children,
}: {
  controller: Controller;
  win: Window;
  children: ReactNode;
}) {
  return (
    <WindowContext.Provider value={win}>
      <WorkspaceContext.Provider value={controller}>
        {children}
      </WorkspaceContext.Provider>
    </WindowContext.Provider>
  );
}

/** The window the workspace is mounted in (a JSDOM window under test). */
export function useWindow(): Window {
  const win = useContext(WindowContext);
  if (!win) throw Error("workspace_provider_missing");
  return win;
}

/** The controller snapshot and the controller, re-rendered on every change. */
export function useWorkspace(): [WorkspaceState, Controller] {
  const app = useContext(WorkspaceContext);
  if (!app) throw Error("workspace_provider_missing");
  const state = useSyncExternalStore(
    app.subscribe,
    app.getSnapshot,
    app.getSnapshot,
  );
  return [state, app];
}
