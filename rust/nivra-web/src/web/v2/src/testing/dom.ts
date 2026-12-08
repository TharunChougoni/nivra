// Test-only: a JSDOM window installed as the global DOM for Testing Library.
import { JSDOM, VirtualConsole } from "jsdom";

export function installDom(url = "http://localhost/") {
  const quiet = new VirtualConsole();
  const page = new JSDOM(
    '<!doctype html><html><body><div id="root"></div></body></html>',
    { url, pretendToBeVisual: true, virtualConsole: quiet },
  );
  const win = page.window as unknown as Window & typeof globalThis;
  Object.defineProperty(win, "matchMedia", {
    value: (query: string) => ({
      matches: false,
      media: query,
      addEventListener() {},
      removeEventListener() {},
      addListener() {},
      removeListener() {},
      onchange: null,
      dispatchEvent: () => false,
    }),
  });
  Object.defineProperty(win.HTMLElement.prototype, "scrollIntoView", {
    value() {},
    configurable: true,
  });
  const g = globalThis as Record<string, unknown>;
  // DOM event classes must be jsdom's own, even where Node has one too.
  const dom =
    /(^Event$|Event$|^EventTarget$|^Node$|^Element$|^Document|^HTML|^SVG)/;
  for (const key of Object.getOwnPropertyNames(win)) {
    if (key in g && !dom.test(key)) continue;
    g[key] = (win as unknown as Record<string, unknown>)[key];
  }
  g.window = win;
  g.document = win.document;
  g.IS_REACT_ACT_ENVIRONMENT = true;
  return { dom: page, win };
}
