import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import { runInNewContext } from "node:vm";

const source = stripTypeScriptTypes(readFileSync(new URL("./index.ts", import.meta.url), "utf8"));

test("replies stay silent without changing explicit user and role mentions", () => {
  let handle;
  const phoenix = { discord: { onRequest(filter, fn) {
    assert.deepEqual({ ...filter }, { method: "POST", pathPrefix: "/channels/", pathSuffix: "/messages" });
    handle = body => fn({ json: () => body })?.body;
  } } };
  runInNewContext(source, { phoenix });
  const reply = { message_reference: { message_id: "12" } };
  assert.equal(handle({ ...reply }).allowed_mentions.replied_user, false);
  const mentions = { users: ["1"], roles: ["2"], replied_user: true };
  const muted = handle({ ...reply, allowed_mentions: mentions });
  assert.deepEqual({ ...muted.allowed_mentions }, { ...mentions, replied_user: false });
  assert.equal(handle(muted), undefined);
  assert.equal(handle({ content: "ordinary message" }), undefined);
});
