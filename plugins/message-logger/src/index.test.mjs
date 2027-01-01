import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import { runInNewContext } from "node:vm";

const source = stripTypeScriptTypes(readFileSync(new URL("./index.ts", import.meta.url), "utf8"));

function load(choice = 0) {
  const queued = [], refreshed = [];
  const hooks = new Map();
  const gateway = { messageCreate: {}, messageUpdate: {}, messageDelete: {}, messageDeleteBulk: {} };
  let history, deleted, schema, hydrate;
  const phoenix = {
    gateway, unchanged: Symbol(),
    dispatch() {},
    enqueue(event, data) { queued.push({ event, data }); },
    hook(event, { before }) { hooks.set(event, before); },
    discord: { onResponse(filter, handler) { if (filter.method === "GET") hydrate = handler; } },
    ui: {
      async choose() { return choice; },
      notify() {},
      addMessageAccessory(spec) {
        if (spec.priority === 1) history = spec.render;
        else deleted = spec.render;
        return { update(id) { if (!id) refreshed.push(spec.render); } };
      },
    },
    settings: {
      define(settings) {
        schema = settings;
        return Object.fromEntries(Object.entries(settings).map(([k, s]) => [k, s.default]));
      },
    },
  };
  runInNewContext(source, { phoenix });
  return { hooks, gateway, history, deleted, queued, refreshed, schema, hydrate, unchanged: phoenix.unchanged };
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

test("clearing history removes local deletions and edits while keeping the current version", async () => {
  const { hooks, gateway, history, deleted, queued, refreshed, schema } = load();
  const live = { id: "23", channel_id: "8" };
  const gone = { id: "41", channel_id: "9", guild_id: "18" };
  const file = { id: "11", filename: "keep.txt" };
  hooks.get(gateway.messageCreate)({ ...live, content: "before", attachments: [file, { id: "12", filename: "old.txt" }] });
  const edit = hooks.get(gateway.messageUpdate);
  edit({ ...live, content: "current", attachments: [file] });
  hooks.get(gateway.messageDelete)(gone);
  assert.match(history({ messageId: live.id }), /old.txt/);
  assert.ok(deleted({ messageId: gone.id }));
  await schema.clearHistory.onPress();
  assert.equal(history({ messageId: live.id }), null);
  assert.equal(deleted({ messageId: gone.id }), null);
  assert.deepEqual(refreshed, [history, deleted]);
  assert.equal(queued.length, 2);
  assert.equal(queued[0].event, gateway.messageUpdate);
  assert.deepEqual(JSON.parse(JSON.stringify(queued[0].data)), { ...live, attachments: [file] });
  assert.equal(queued[1].event, gateway.messageDelete);
  assert.deepEqual({ ...queued[1].data }, gone);
  await schema.clearHistory.onPress();
  assert.equal(queued.length, 2);
  edit({ ...live, content: "after", attachments: [file] });
  assert.match(history({ messageId: live.id }), /current/);
  assert.doesNotMatch(history({ messageId: live.id }), /before|old.txt/);
});

test("cancel and dismiss leave retained messages in place", async () => {
  for (const choice of [1, -1]) {
    const { hooks, gateway, schema, deleted, queued } = load(choice);
    hooks.get(gateway.messageDelete)({ id: "71", channel_id: "9" });
    await schema.clearHistory.onPress();
    assert.ok(deleted({ messageId: "71" }));
    assert.equal(queued.length, 0);
  }
});
