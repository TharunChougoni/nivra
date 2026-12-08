import { test } from "node:test";
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { createApi } from "./api";

test("application renders external evidence as text and never injects raw HTML or evaluates code", () => {
  const files = (
    readdirSync(new URL(".", import.meta.url), {
      recursive: true,
    }) as string[]
  ).filter((v) => /\.(ts|tsx)$/.test(v) && !v.includes(".test."));
  assert.ok(files.length > 30, "every source file is scanned");
  for (const file of files) {
    const source = readFileSync(new URL(file, import.meta.url), "utf8");
    assert.equal(source.includes("dangerouslySetInnerHTML"), false, file);
    assert.equal(source.includes(".innerHTML"), false, file);
    assert.equal(source.includes("eval("), false, file);
    assert.equal(/rehype-raw|allowDangerousHtml/.test(source), false, file);
  }
});
test("ETag cache cannot be refilled by responses after the token changes", async () => {
  let token = "one";
  let done: ((response: Response) => void) | undefined;
  const api = createApi({
    getToken: () => token,
    fetchImpl: () =>
      new Promise((r) => {
        done = r;
      }),
  });
  const read = api.summary();
  token = "";
  api.clear();
  assert.ok(done);
  done(new Response('{"private":"fixture"}'));
  await assert.rejects(read, /session_changed/);
});
