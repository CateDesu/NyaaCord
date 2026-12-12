import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { runInNewContext } from "node:vm";

const source = readFileSync(new URL("./index.ts", import.meta.url), "utf8");

test("favorite star follows the plugin lifetime", () => {
  let enabled = false;
  let unload;
  const phoenix = {
    ui: { favoriteMedia() {
      enabled = true;
      return () => { enabled = false; };
    } },
    onUnload(callback) { unload = callback; },
  };

  runInNewContext(source, { phoenix });
  assert.equal(enabled, true);
  unload();
  assert.equal(enabled, false);
});

test("other clients can omit favorite media", () => {
  runInNewContext(source, { phoenix: { ui: {} } });
});
