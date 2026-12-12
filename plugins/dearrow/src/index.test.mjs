import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import { runInNewContext } from "node:vm";

const source = stripTypeScriptTypes(readFileSync(new URL("./index.ts", import.meta.url), "utf8"));

test("only current embeds receive a delayed title", async () => {
  const gateway = Object.fromEntries(["messageCreate", "messageUpdate", "messageDelete", "messageDeleteBulk"].map(k => [k, k]));
  const handlers = new Map();
  const requests = [];
  const updates = [];
  const phoenix = {
    gateway, on: (event, handler) => handlers.set(event, handler),
    settings: { define: () => ({ titles: true, thumbnails: true }) },
    discord: { onResponse() {} }, log: { warn() {} },
    fetch: () => new Promise(resolve => requests.push(resolve)),
    enqueue: (event, data) => updates.push(data),
  };
  runInNewContext(source, { phoenix });
  for (const id of ["edited", "deleted", "bulk", "unchanged", "replaced"]) {
    handlers.get("messageCreate")({ id, channel_id: "ch", embeds: [null, {url:"https://youtu.be/aaaaaaaaaaa"}] });
  }
  handlers.get("messageUpdate")({ id:"edited", channel_id:"ch", content:"a new link", embeds:[] });
  handlers.get("messageDelete")({ id:"deleted" });
  handlers.get("messageDeleteBulk")({ ids:["bulk"] });
  handlers.get("messageUpdate")({ id:"unchanged", channel_id:"ch", pinned:true });
  handlers.get("messageUpdate")({ id:"replaced", channel_id:"ch", embeds:[{url:"https://youtu.be/bbbbbbbbbbb"}] });
  assert.equal(requests.length, 2);
  const response = title => ({ ok:true, json: () => ({ titles:[{title, votes:1}], thumbnails:[] }) });
  requests[1](response("Newest"));
  requests[0](response("Original"));
  await setImmediate();
  assert.deepEqual(updates.map(m => [m.id, m.embeds.at(-1).title]).sort(), [["replaced","Newest"], ["unchanged","Original"]]);
});
