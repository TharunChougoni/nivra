import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { App } from "./app/App";
import { createController } from "./controller";
import type { ControllerOptions } from "./controller";

/**
 * Mount the workspace into `doc`'s `#root` (created when missing) and start
 * the controller. Returns the controller and an unmount that stops it.
 */
export function mountApp(
  doc: Document,
  win: Window,
  options: ControllerOptions = {},
) {
  const controller = createController(win, options);
  const host =
    doc.getElementById("root") ??
    doc.body.appendChild(
      Object.assign(doc.createElement("div"), { id: "root" }),
    );
  const root = createRoot(host);
  root.render(
    <StrictMode>
      <App controller={controller} win={win} />
    </StrictMode>,
  );
  controller.start();
  return {
    controller,
    unmount() {
      root.unmount();
      controller.stop();
    },
  };
}
