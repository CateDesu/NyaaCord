import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import { runInNewContext } from "node:vm";

const source = process.env.NYAACORD_TEST_BUNDLE
  ? JSON.parse(readFileSync(process.env.NYAACORD_TEST_BUNDLE, "utf8"))["silent-typing"]
  : stripTypeScriptTypes(readFileSync(new URL("./index.ts", import.meta.url), "utf8"));

for (const local of [true, false]) {
  test(local ? "typing follows the toggle and unload" : "requests stay blocked without local support", () => {
    let holds = 0;
    const handlers = new Set();
    let button, unload, changeSetting;
    const phoenix = {
      messages: local ? { suppressTyping() {
        holds++;
        return () => holds--;
      } } : undefined,
      storage: new Map(),
      settings: { define({ enabled }) {
        changeSetting = enabled.onChange;
        return { enabled: enabled.default };
      } },
      ui: { addComposerButton(options) {
        button = options;
        return Object.assign(() => { button = null; }, {
          update(patch) { Object.assign(button, patch); },
        });
      } },
      discord: { onRequest(filter, callback) {
        assert.deepEqual({ ...filter }, { method: "POST", pathPrefix: "/channels/", pathSuffix: "/typing" });
        handlers.add(callback);
        return () => handlers.delete(callback);
      } },
      onUnload(fn) { unload = fn; },
    };

    runInNewContext(source, { phoenix });
    const closed = button.icon;
    assert.match(closed, /^<svg/);
    assert.doesNotMatch(closed, /<circle/);
    assert.equal(button.tint, 0xff3b9eff);
    assert.match(button.tooltip, /Silent Typing is on.*hidden/);
    assert.equal(button.label, "Silent Typing: On");
    assert.equal(holds, Number(local));
    assert.equal(handlers.size, 1);
    assert.equal([...handlers][0](), false);
    button.onPress();
    const open = button.icon;
    assert.match(open, /^<svg/);
    assert.match(open, /<circle/);
    assert.match(button.tooltip, /Silent Typing is off.*see/);
    assert.equal(button.label, "Silent Typing: Off");
    assert.equal(button.tint, null);
    assert.equal(holds, 0);
    assert.equal(handlers.size, 0);
    button.onPress();
    assert.equal(button.icon, closed);
    assert.match(button.tooltip, /Silent Typing is on/);
    assert.equal(button.label, "Silent Typing: On");
    assert.equal(button.tint, 0xff3b9eff);
    assert.equal(holds, Number(local));
    assert.equal(handlers.size, 1);
    changeSetting(false);
    assert.equal(button.icon, open);
    assert.match(button.tooltip, /Silent Typing is off/);
    assert.equal(phoenix.storage.get("enabled"), false);
    unload();
    runInNewContext(source, { phoenix });
    assert.equal(button.icon, open);
    assert.match(button.tooltip, /Silent Typing is off/);
    changeSetting(true);
    assert.equal(button.icon, closed);
    assert.equal(handlers.size, 1);
    unload();
    assert.equal(button, null);
    assert.equal(holds, 0);
    assert.equal(handlers.size, 0);
  });
}
