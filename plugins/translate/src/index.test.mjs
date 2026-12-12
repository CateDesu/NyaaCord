import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import { runInNewContext } from "node:vm";

const source = stripTypeScriptTypes(readFileSync(new URL("./index.ts", import.meta.url), "utf8"));

test("translates the original text and replaces the previous note", async () => {
  let action;
  const updates = [];
  const queries = [];
  const phoenix = {
    gateway: { messageCreate: {}, messageUpdate: {} },
    settings: { define: () => ({ channels: "", target: "en", service: "google" }) },
    fetch: async url => {
      if (url.includes("supportedLanguages")) {
        return { ok: true, json: () => ({ sourceLanguages: [{ language: "es", name: "Spanish" }] }) };
      }
      queries.push(new URL(url).searchParams.get("query.text"));
      return { ok: true, json: () => ({ translation: "hello", sourceLanguage: "es" }) };
    },
    ui: { addMessageAction(spec) { action = spec; } },
    on() {},
    enqueue(event, data) { updates.push(data); },
  };
  runInNewContext(source, { phoenix });
  const message = { id: "1", channel_id: "2", content: "hola" };
  assert.equal(action.visible({ message }), true);
  assert.equal(action.visible({ message: null }), false);
  action.onPress({ message });
  await setImmediate();
  assert.equal(updates[0].content, "hola\n-# hello (Spanish)");
  action.onPress({ message: updates[0] });
  await setImmediate();
  assert.equal(updates[1].content, updates[0].content);
  assert.deepEqual(queries, ["hola", "hola"]);
});
