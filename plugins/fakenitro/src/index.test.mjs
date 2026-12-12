import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import { runInNewContext } from "node:vm";

const source = stripTypeScriptTypes(readFileSync(new URL("./index.ts", import.meta.url), "utf8"));

test("custom emoji links round trip without duplicating links or changing usable emojis", async () => {
  const gateway = { guildCreate: {}, messageCreate: {}, messageUpdate: {} };
  let send, receive, guild, request;
  const phoenix = {
    gateway,
    settings: { define(spec) {
      return Object.fromEntries(Object.entries(spec).map(([key, value]) => [key, value.default ?? value.options[0].value]));
    } },
    discord: {
      me: async () => ({ id: "1", premium_type: 0 }),
      onRequest(filter, fn) { if (filter.method === "POST") request = fn; },
      onResponse() {},
    },
    stores: { sql: async () => [] },
    messages: { onEmojiPick() {}, onSend(fn) { send = fn; } },
    on(event, fn) { if (event === gateway.guildCreate) guild = fn; },
    hook(event, fn) { if (event === gateway.messageCreate) receive = fn.before; },
    log: { info() {}, warn() {} },
  };
  runInNewContext(source, { phoenix });
  await setImmediate();
  const id = "123456789012345678";
  guild({ id: "44", emojis: [{ id, name: "wave" }], channels: [{ id: "31" }] });
  const token = "<:wave:123456789012345678>";
  assert.equal(send(token, { channelId: "31" }), undefined);
  const link = send(token, { channelId: "32" });
  assert.match(link, /emojis\/123456789012345678\.webp\?size=48/);
  const body = JSON.stringify({ content: link });
  assert.equal(request({ path: "/channels/32/messages", body, json: () => JSON.parse(body) }), undefined);
  const message = { id: "3", author: { id: "2" }, content: link };
  receive(message);
  assert.equal(message.content, token);
});
