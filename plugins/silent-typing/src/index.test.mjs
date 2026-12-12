import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import { runInNewContext } from "node:vm";

const source = stripTypeScriptTypes(readFileSync(new URL("./index.ts", import.meta.url), "utf8"));

for (const local of [true, false]) {
  test(local ? "typing follows the toggle and unload" : "requests stay blocked without local support", () => {
    let holds = 0;
    const handlers = new Set();
    let button, unload;
    const phoenix = {
      messages: local ? { suppressTyping() {
        holds++;
        return () => holds--;
      } } : undefined,
      storage: new Map(),
      settings: { define: ({ enabled }) => ({ enabled: enabled.default }) },
      ui: { addComposerButton(options) {
        button = options;
        return Object.assign(() => {}, { update() {} });
      } },
      discord: { onRequest(filter, callback) {
        assert.deepEqual({ ...filter }, { method: "POST", pathPrefix: "/channels/", pathSuffix: "/typing" });
        handlers.add(callback);
        return () => handlers.delete(callback);
      } },
      onUnload(fn) { unload = fn; },
    };

    runInNewContext(source, { phoenix });
    assert.equal(holds, Number(local));
    assert.equal(handlers.size, 1);
    assert.equal([...handlers][0](), false);
    button.onPress();
    assert.equal(holds, 0);
    assert.equal(handlers.size, 0);
    button.onPress();
    assert.equal(holds, Number(local));
    assert.equal(handlers.size, 1);
    unload();
    assert.equal(holds, 0);
    assert.equal(handlers.size, 0);
  });
}
