import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { runInNewContext } from "node:vm";

const source = process.env.NYAACORD_TEST_BUNDLE
  ? JSON.parse(readFileSync(process.env.NYAACORD_TEST_BUNDLE, "utf8"))["no-quest-ads"]
  : readFileSync(new URL("./index.ts", import.meta.url), "utf8");

test("only the Quest bar is hidden until unload", () => {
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
  assert.deepEqual([...hidden], ["quests.bar"]);
  unload();
  assert.equal(hidden.size, 0);
});
