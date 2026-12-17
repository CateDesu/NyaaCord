import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import { runInNewContext } from "node:vm";

const source = process.env.NYAACORD_TEST_BUNDLE
  ? JSON.parse(readFileSync(process.env.NYAACORD_TEST_BUNDLE, "utf8"))["spoiler-mode"]
  : stripTypeScriptTypes(readFileSync(new URL("./index.ts", import.meta.url), "utf8"));

test("composer toggles agree with saved settings after reload", () => {
  const storage = new Map();
  const saved = { enabled: true };
  function load() {
    let button, send;
    const phoenix = {
      storage,
      settings: { define() { return saved; } },
      ui: { addComposerButton(options) {
        button = options;
        return { update(patch) { Object.assign(button, patch); } };
      }, toast() {} },
      messages: { onSend(callback) { send = callback; } },
      discord: { onRequest() {} },
    };
    runInNewContext(source, { phoenix });
    return { button, send };
  }
  const plugin = load();
  assert.equal(plugin.send("fixture"), "||fixture||");
  assert.match(plugin.button.tooltip, /Spoiler Mode is on/);
  plugin.button.onPress();
  assert.match(plugin.button.tooltip, /Spoiler Mode is off/);
  assert.equal(plugin.send("fixture"), undefined);
  assert.equal(saved.enabled, false);
  const reloaded = load();
  assert.equal(reloaded.send("fixture"), undefined);
  assert.match(reloaded.button.tooltip, /Spoiler Mode is off/);
});

test("legacy storage migrates and non-boolean storage falls back cleanly", () => {
  for (const [stored, saved, expectedDefault, expectedSend] of [
    [true, undefined, true, "||msg||"],
    [true, false, true, undefined],
    ["bad", undefined, false, undefined],
  ]) {
    const storage = new Map([["enabled", stored]]);
    let send;
    let passedDefault;
    const phoenix = {
      storage,
      settings: {
        define(def) {
          passedDefault = def.enabled.default;
          return { enabled: saved !== undefined ? saved : def.enabled.default };
        },
      },
      ui: { addComposerButton() { return { update() {} }; }, toast() {} },
      messages: { onSend(callback) { send = callback; } },
      discord: { onRequest() {} },
    };
    runInNewContext(source, { phoenix });
    assert.equal(passedDefault, expectedDefault);
    assert.equal(send("msg"), expectedSend);
    assert.equal(storage.get("enabled"), saved ?? expectedDefault);
  }
});
