import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import { runInNewContext } from "node:vm";

const source = stripTypeScriptTypes(readFileSync(new URL("./index.ts", import.meta.url), "utf8"));

test("a delayed message only gets a note when it carries content", () => {
  let before;
  const phoenix = {
    unchanged: Symbol(), gateway:{messageCreate:{}},
    settings:{ define: () => ({ threshold:2, showBots:false }) },
    hook: (_, hook) => { before = hook.before; },
  };
  runInNewContext(source, { phoenix });
  const partial = { id:"1500000012582912000", nonce:"1500000000000000000" };
  assert.equal(before(partial), phoenix.unchanged);
  assert.equal("content" in partial, false);
  const full = { ...partial, content:"Hello" };
  before(full);
  assert.equal(full.content, "Hello\n-# took 3.0s to send");
});
