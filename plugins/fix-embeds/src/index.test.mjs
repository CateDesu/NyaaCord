import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import { runInNewContext } from "node:vm";

const source = stripTypeScriptTypes(readFileSync(new URL("./index.ts", import.meta.url), "utf8"));

test("rewrites supported hosts once and picks up new custom rules", () => {
  let send, rules;
  const phoenix = {
    settings: { define(spec) {
      rules = spec.customRules.onChange;
      return Object.fromEntries(Object.entries(spec).map(([key, value]) => [key, value.default]));
    } },
    messages: { onSend(fn) { send = fn; } },
  };
  runInNewContext(source, { phoenix });
  const result = send("https://x.com/a https://instagram.com/b https://vm.tiktok.com/c");
  assert.equal(result, "https://fixupx.com/a https://kkinstagram.com/b https://vm.tnktok.com/c");
  assert.equal(send(result), undefined);
  assert.equal(send("https://x.com.example.org/post"), undefined);
  rules("example.org=mirror.example");
  assert.equal(send("https://example.org/a?k=v"), "https://mirror.example/a?k=v");
});
