// Test-only: mount the real workspace against the fixture API.
import { act, cleanup, screen, waitFor } from "@testing-library/react";
import { mountApp } from "../main";
import { TOKEN, fixtureFetch } from "./fixtures";
import type { FixtureOptions } from "./fixtures";
import { win } from "./setup";

let current: ReturnType<typeof mountApp> | null = null;

export async function mountWorkspace(
  options: FixtureOptions & { hash?: string; unlocked?: boolean } = {},
) {
  await unmountWorkspace();
  win.location.hash = options.hash ?? "";
  win.sessionStorage.clear();
  if (options.unlocked !== false)
    win.sessionStorage.setItem("paperToken", TOKEN);
  await act(async () => {
    current = mountApp(win.document, win, {
      fetch: fixtureFetch(options),
      connect: false,
    });
  });
  if (options.unlocked !== false)
    await waitFor(() => screen.getByRole("main"), { timeout: 4000 });
  return current!;
}

export async function unmountWorkspace() {
  if (!current) return;
  const handle = current;
  current = null;
  await act(async () => handle.unmount());
  cleanup();
  win.document.body.replaceChildren(
    Object.assign(win.document.createElement("div"), { id: "root" }),
  );
}

export async function go(hash: string) {
  await act(async () => {
    win.location.hash = hash;
    win.dispatchEvent(new win.HashChangeEvent("hashchange"));
  });
}
