import { win } from "./testing/setup";
import { after, test } from "node:test";
import assert from "node:assert/strict";
import {
  act,
  fireEvent,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { LIVE_PATCH, TOKEN } from "./testing/fixtures";
import { go, mountWorkspace, unmountWorkspace } from "./testing/mount";

after(unmountWorkspace);

test("unlock checks the token, shows and hides it, and lock clears the tab", async () => {
  await mountWorkspace({ unlocked: false, status: 401 });
  const input = (await screen.findByLabelText(
    "Dashboard token",
  )) as HTMLInputElement;
  assert.equal(input.type, "password");
  fireEvent.click(screen.getByRole("button", { name: "Show token" }));
  assert.equal(input.type, "text");
  fireEvent.click(screen.getByRole("button", { name: "Hide token" }));
  assert.equal(input.type, "password");

  fireEvent.click(screen.getByRole("button", { name: "Unlock" }));
  assert.equal(
    (await screen.findByRole("alert")).textContent,
    "Enter a dashboard token.",
  );

  fireEvent.change(input, { target: { value: TOKEN } });
  await act(async () =>
    fireEvent.click(screen.getByRole("button", { name: "Unlock" })),
  );
  await waitFor(() =>
    assert.equal(
      screen.getByRole("alert").textContent,
      "That token was not accepted.",
    ),
  );
  assert.equal(win.sessionStorage.getItem("paperToken"), null);

  await mountWorkspace({ unlocked: false });
  fireEvent.change(await screen.findByLabelText("Dashboard token"), {
    target: { value: TOKEN },
  });
  await act(async () =>
    fireEvent.click(screen.getByRole("button", { name: "Unlock" })),
  );
  await screen.findByRole("heading", { name: "Overview" });
  assert.equal(win.sessionStorage.getItem("paperToken"), TOKEN);

  await act(async () =>
    fireEvent.click(
      screen.getAllByRole("button", { name: /Lock the workspace/ })[0],
    ),
  );
  await screen.findByLabelText("Dashboard token");
  assert.equal(win.sessionStorage.getItem("paperToken"), null);
});

test("navigation reaches every page and the command palette runs commands", async () => {
  await mountWorkspace();
  await screen.findByRole("heading", { name: "Overview" });
  const nav = screen.getAllByRole("navigation", { name: "Pages" })[0];
  for (const [label, heading] of [
    ["Portfolio & fills", "Portfolio & fills"],
    ["Instruments", "Instruments"],
    ["Model lanes", "Model lanes"],
    ["Scanner", "Scanner"],
    ["Options", "Options"],
    ["Intraday cash", "Intraday cash"],
    ["Swing", "Swing"],
    ["Progress & qualification", "Progress & qualification"],
    ["Scoreboard", "Scoreboard"],
    ["Idea lineage & notes", "Idea lineage & notes"],
    ["Charts", "Charts"],
    ["Backtest lab", "Backtest lab"],
    ["Sessions", "Sessions"],
    ["Health", "Health"],
  ]) {
    const link = within(nav).getByRole("link", { name: label });
    await go(link.getAttribute("href")!.slice(1));
    await screen.findByRole("heading", { level: 1, name: heading });
    assert.equal(
      within(nav)
        .getByRole("link", { name: label })
        .getAttribute("aria-current"),
      "page",
    );
  }
  await go("#/nowhere");
  await screen.findByText("This page does not exist.");

  await act(async () => {
    win.dispatchEvent(
      new win.KeyboardEvent("keydown", { key: "k", ctrlKey: true }),
    );
  });
  const box = await screen.findByRole("combobox");
  fireEvent.change(box, { target: { value: "scanner" } });
  await act(async () => fireEvent.keyDown(box, { key: "Enter" }));
  await waitFor(() => assert.equal(win.location.hash, "#/scanner"));
  await waitFor(() =>
    assert.equal(!!win.document.querySelector('[role="combobox"]'), false),
  );

  // The palette searches the whole catalog, not only the scanner's picks.
  await act(async () => {
    win.dispatchEvent(
      new win.KeyboardEvent("keydown", { key: "k", ctrlKey: true }),
    );
  });
  const search = await screen.findByRole("combobox");
  fireEvent.change(search, { target: { value: "infy" } });
  const [option] = await screen.findAllByRole(
    "option",
    { name: /INFY .*FUT/ },
    { timeout: 3000 },
  );
  await act(async () => fireEvent.click(option));
  await waitFor(() =>
    assert.match(win.location.hash, /^#\/instruments\/NSE_FO%7C/),
  );
  await screen.findByRole("heading", { level: 1, name: "Instruments" });
  await waitFor(() =>
    assert.match(
      win.document.querySelector('tr[aria-current="true"]')?.textContent ?? "",
      /INFY.*FUT/,
    ),
  );
});

test("paper mode stays quiet and live mode carries one ochre top-bar chip", async () => {
  await mountWorkspace();
  await screen.findByRole("heading", { name: "Overview" });
  assert.ok(screen.getByText("Paper"));
  assert.equal(!!win.document.querySelector('[data-mode="live"]'), false);
  assert.equal(!!screen.queryByText(/Live trading/), false);

  await mountWorkspace({ patch: LIVE_PATCH });
  await screen.findByRole("heading", { name: "Overview" });
  const chip = win.document.querySelector('header [data-mode="live"]');
  assert.equal(chip?.textContent, "Live trading");
  assert.match(
    chip?.getAttribute("title") ?? "",
    /Orders go to upstox for account paper-alpha/,
  );
  assert.ok(screen.getByText("Live desk"));

  await mountWorkspace({ patch: { meta: LIVE_PATCH!.meta } });
  await screen.findByRole("heading", { name: "Overview" });
  assert.ok(screen.getByText("Mode unknown"));
  assert.equal(!!win.document.querySelector('[data-mode="live"]'), false);
});

test("backend text renders as text, never as markup", async () => {
  const hostile =
    '<img src=x onerror="window.__owned=1"><script>window.__owned=1</script>';
  await mountWorkspace({
    patch: {
      summary: (b) => ({
        ...b,
        alerts: [
          {
            id: "x",
            severity: "warning",
            message: hostile,
            source: "market_feed",
            observed_at_ms: 1,
          },
        ],
      }),
    },
  });
  await screen.findByText(hostile);
  assert.equal(!!win.document.querySelector("#root img, #root script"), false);
  assert.equal((win as unknown as { __owned?: number }).__owned, undefined);
});
