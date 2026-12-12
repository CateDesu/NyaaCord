import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import { runInNewContext } from "node:vm";

const source = stripTypeScriptTypes(readFileSync(new URL("./index.ts", import.meta.url), "utf8"));

test("the raw viewer handles cached and uncached messages and copies the selected field", async () => {
  let action, page, copied;
  const message = { id: "77", content: "**hello**", author: { username: "Fixture" } };
  const phoenix = {
    ui: {
      addMessageAction(spec) { action = spec; },
      openPage(spec) { page = spec; },
      copy(value) { copied = value; },
      toast() {},
    },
    discord: { get: async () => ({ ok: true, json: () => [{ id: "76" }, message] }) },
  };
  runInNewContext(source, { phoenix });
  action.onPress({ message });
  const buttons = page.sections[0].buttons;
  buttons[0].onPress();
  assert.equal(copied, message.content);
  buttons[1].onPress();
  assert.deepEqual(JSON.parse(copied), message);
  buttons[2].onPress();
  assert.equal(copied, message.id);
  page = null;
  action.onPress({ channelId: "31", messageId: message.id });
  await setImmediate();
  assert.equal(page.sections[1].text, message.content);
});
