import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import { runInNewContext } from "node:vm";

const source = stripTypeScriptTypes(readFileSync(new URL("./index.ts", import.meta.url), "utf8"));

function load() {
  const hooks = new Map();
  const gateway = { messageCreate: {}, messageUpdate: {}, messageDelete: {}, messageDeleteBulk: {} };
  let history, schema, hydrate;
  const phoenix = {
    gateway, unchanged: Symbol(),
    dispatch() {},
    hook(event, { before }) { hooks.set(event, before); },
    discord: { onResponse(filter, handler) { if (filter.method === "GET") hydrate = handler; } },
    ui: { addMessageAccessory(spec) { if (spec.priority === 1) history = spec.render; return {}; } },
    settings: {
      define(settings) {
        schema = settings;
        return Object.fromEntries(Object.entries(settings).map(([k, s]) => [k, s.default]));
      },
    },
  };
  runInNewContext(source, { phoenix });
  return { hooks, gateway, history, schema, hydrate, unchanged: phoenix.unchanged };
}

test("partial edits only record attachment removals reported by the gateway", () => {
  const { hooks, gateway, history, unchanged } = load();
  const attachment = { id: "1", filename: "fixture.txt" };
  const message = { id: "2", channel_id: "3" };
  hooks.get(gateway.messageCreate)({ ...message, content: "initial", attachments: [attachment] });
  const update = hooks.get(gateway.messageUpdate);
  const historyText = () => history({ messageId: "2" });
  const edit = { ...message, content: "edited" };
  assert.equal(update(edit), unchanged);
  assert.equal("attachments" in edit, false);
  assert.doesNotMatch(historyText(), /Removed/);
  const withoutFile = { ...message, attachments: [] };
  assert.equal(update(withoutFile), undefined);
  assert.equal(withoutFile.attachments[0].filename, "fixture.txt");
  assert.match(historyText(), /Removed fixture.txt/);
  update({ ...message, attachments: [] });
  assert.equal(historyText().match(/Removed fixture.txt/g).length, 1);
});

test("channel history without a guild keeps the gateway's ignore decision", () => {
  const { hooks, gateway, schema, hydrate, unchanged } = load();
  schema.ignoreGuilds.onChange("4");
  const message = { id: "2", channel_id: "3", content: "fixture" };
  hooks.get(gateway.messageCreate)({ ...message, guild_id: "4" });
  hydrate({ status: 200, json: () => [message] });
  assert.equal(hooks.get(gateway.messageDelete)(message), unchanged);
  schema.ignoreGuilds.onChange("");
  hydrate({ status: 200, json: () => [message] });
  assert.equal(hooks.get(gateway.messageDelete)(message), false);
});

test("applies updated user filters to cached edits and deletes", () => {
  const { hooks, gateway, history, schema, unchanged } = load();
  const message = { id: "2", channel_id: "3" };
  hooks.get(gateway.messageCreate)({ ...message, content: "first", author: {id: "4"} });
  hooks.get(gateway.messageUpdate)({ ...message, content: "second" });
  assert.match(history({ messageId: "2" }), /first/);
  schema.ignoreUsers.onChange("4");
  assert.equal(history({ messageId: "2" }), null);
  assert.equal(hooks.get(gateway.messageDelete)(message), unchanged);
});

test("ignored bot and ephemeral messages stay excluded from partial edits and deletes", () => {
  const { hooks, gateway, unchanged } = load();
  for (const [id, extra] of [["1", { author: { bot: true } }], ["2", { flags: 64 }]]) {
    const message = { id, channel_id: "3" };
    hooks.get(gateway.messageCreate)({ ...message, content: "fixture", ...extra });
    assert.equal(hooks.get(gateway.messageUpdate)({ ...message, content: "edited" }), unchanged);
    assert.equal(hooks.get(gateway.messageDelete)(message), unchanged);
  }
  const bulk = { ids: ["1", "2", "4"], channel_id: "3" };
  hooks.get(gateway.messageDeleteBulk)(bulk);
  assert.equal(bulk.ids.join(","), "1,2");
});
