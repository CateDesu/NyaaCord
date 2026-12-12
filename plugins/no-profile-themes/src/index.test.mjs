import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import { runInNewContext } from "node:vm";

const source = stripTypeScriptTypes(readFileSync(new URL("./index.ts", import.meta.url), "utf8"));

test("own member decorations survive partial messages and a late account lookup", async () => {
  let receive, ready, answer;
  const phoenix = {
    gateway: { messageCreate: "messageCreate", ready: "ready" },
    unchanged: Symbol(),
    settings: { define: () => ({ keepOwn: true }) },
    hook: (_, { before }) => { receive = before; },
    on: (_, handler) => { ready = handler; },
    discord: { me: () => new Promise(resolve => { answer = resolve; }), onResponse() {} },
  };
  runInNewContext(source, { phoenix });
  const message = user => ({ id: "message", author: { id: user }, member: { avatar_decoration_data: { asset: "fixture" } } });
  const own = message("current");
  assert.equal(receive(own), phoenix.unchanged);
  ready({ user: { id: "current" } });
  answer({ id: "previous" });
  await setImmediate();
  assert.equal(receive(own), phoenix.unchanged);
  assert.equal(own.member.avatar_decoration_data.asset, "fixture");
  const other = message("previous");
  receive(other);
  assert.equal("avatar_decoration_data" in other.member, false);
});

test("a supplemental ready without a full ready protects the new account while its lookup runs", async () => {
  const hooks = new Map();
  const after = new Map();
  const reads = [];
  const phoenix = {
    gateway: { readySupplemental: "supplemental", messageCreate: "message" },
    unchanged: Symbol(),
    settings: { define: () => ({ keepOwn: true }) },
    hook: (event, handlers) => hooks.set(event, handlers),
    on: (event, handler) => after.set(event, handler),
    discord: { me: () => new Promise(resolve => reads.push(resolve)), onResponse() {} },
  };
  runInNewContext(source, { phoenix });
  reads.shift()({ id: "old" });
  await setImmediate();

  const profile = () => ({ user: { id: "new" }, theme_colors: [1] });
  const incoming = profile();
  const supplemental = hooks.get("supplemental");
  supplemental.before(incoming);
  assert.deepEqual(incoming.theme_colors, [1]);
  supplemental.after?.();
  after.get("supplemental")?.();
  const message = hooks.get("message");
  assert.equal(message.before(profile()), phoenix.unchanged);
  reads.shift()({ id: "new" });
  await setImmediate();
  assert.equal(message.before(profile()), phoenix.unchanged);
  const other = { user: { id: "old" }, theme_colors: [2] };
  message.before(other);
  assert.equal("theme_colors" in other, false);
});
