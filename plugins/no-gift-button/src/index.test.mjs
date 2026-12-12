import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import { runInNewContext } from "node:vm";

const source = stripTypeScriptTypes(readFileSync(new URL("./index.ts", import.meta.url), "utf8"));

test("hides only the gift button and releases it on unload", () => {
  const hidden = new Set();
  let unload;
  const phoenix = {
    ui: { hide(id) {
      hidden.add(id);
      return () => hidden.delete(id);
    } },
    onUnload(fn) { unload = fn; },
  };
  runInNewContext(source, { phoenix });
  assert.deepEqual([...hidden], ["composer.gift"]);
  unload();
  assert.equal(hidden.size, 0);
});
