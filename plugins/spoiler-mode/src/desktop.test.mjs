import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import { runInNewContext } from "node:vm";

test("desktop send hooks preserve each other's edits to a reply with an attachment", async () => {
  const sends = [];
  const posts = [];
  const gateway = { guildCreate: {} };
  let addGuild;
  const bundle = process.env.NYAACORD_TEST_BUNDLE
    ? JSON.parse(readFileSync(process.env.NYAACORD_TEST_BUNDLE, "utf8"))
    : null;

  for (const name of ["clear-urls", "fakenitro", "fix-embeds", "no-reply-mention", "silent-typing", "spoiler-mode", "text-replace"]) {
    const path = new URL("../../" + name + "/src/index.ts", import.meta.url);
    const code = bundle ? bundle[name] : stripTypeScriptTypes(readFileSync(path, "utf8"));
    const phoenix = {
      gateway,
      on(event, fn) { if (event === gateway.guildCreate) addGuild = fn; },
      hook() {},
      onUnload() {},
      settings: { define(spec) {
        const values = Object.fromEntries(Object.entries(spec).map(([key, item]) => [key, item.default ?? item.options[0].value]));
        if (name === "spoiler-mode") values.enabled = true;
        if (name === "text-replace") values.rules = "hi=>hello";
        return values;
      } },
      storage: new Map(),
      stores: { sql: async () => [] },
      log: { info() {}, warn() {} },
      messages: {
        onSend(fn) { sends.push(fn); },
        onEmojiPick() {},
        suppressTyping() { return () => {}; },
      },
      discord: {
        me: async () => ({ id: "1", premium_type: 0 }),
        onResponse() {},
        onRequest(filter, fn) {
          if (filter.method === "POST" && filter.pathSuffix === "/messages") posts.push(fn);
          return () => {};
        },
      },
      ui: { addComposerButton() { return { update() {} }; }, toast() {} },
    };
    runInNewContext(code, { phoenix });
  }
  await setImmediate();
  addGuild({ id: "44", emojis: [{ id: "123456789012345678", name: "wave", animated: true }] });
  const ctx = { channelId: "31", currentUserId: null };
  const reply = { message_id: "15" };
  let payload = {
    content: "hi :wave: https://x.com/example/status/5?s=20",
    message_reference: reply,
    allowed_mentions: { users: ["2"] },
    attachments: [{ filename: "file.png" }],
  };
  // Desktop runs text handlers first, then passes each result to the next request handler.
  for (const send of sends) payload.content = send(payload.content, ctx) ?? payload.content;
  for (const post of posts) {
    const body = JSON.stringify(payload);
    const result = post({ method: "POST", path: "/channels/31/messages", body, json: () => JSON.parse(body) });
    assert.notEqual(result, false);
    payload = result?.body ?? payload;
  }
  assert.equal(payload.content,
    "||hello [wave](https://cdn.discordapp.com/emojis/123456789012345678.gif?size=48&name=wave&lossless=true) https://fixupx.com/example/status/5||");
  assert.equal(payload.attachments[0].filename, "SPOILER_file.png");
  assert.deepEqual(payload.message_reference, reply);
  assert.equal(payload.allowed_mentions.replied_user, false);
  assert.deepEqual(payload.allowed_mentions.users, ["2"]);
});
