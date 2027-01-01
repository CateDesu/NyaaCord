import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import { runInNewContext } from "node:vm";

const source = stripTypeScriptTypes(readFileSync(new URL("./index.ts", import.meta.url), "utf8"));

function load({ stored, saved }) {
  const storage = new Map();
  if (stored !== undefined) storage.set("rules", stored);
  let send;
  let schema;
  const phoenix = {
    storage,
    settings: {
      define(def) {
        schema = def;
        return {
          rules: saved !== undefined ? saved : def.rules.default,
        };
      },
    },
    ui: { toast() {} },
    messages: {
      onSend(callback) {
        send = callback;
      },
    },
  };
  runInNewContext(source, { phoenix });
  return { send, schema, storage };
}

test("saved settings take precedence over stale storage on load and sync storage", () => {
  const { send, storage } = load({
    stored: "old=>legacy",
    saved: "hi=>hello\r\n/world/i=>nyaa",
  });
  assert.equal(send("hi WORLD"), "hello nyaa");
  assert.equal(send("old"), undefined);
  assert.equal(storage.get("rules"), "hi=>hello\r\n/world/i=>nyaa");
});

test("legacy storage migrates when no saved setting exists and invalid types fall back cleanly", () => {
  const migrated = load({ stored: "cat=>neko", saved: undefined });
  assert.equal(migrated.schema.rules.default, "cat=>neko");
  assert.equal(migrated.send("cat"), "neko");

  const corrupt = load({ stored: 42, saved: undefined });
  assert.equal(corrupt.schema.rules.default, "");
  assert.equal(corrupt.send("anything"), undefined);
  assert.equal(corrupt.storage.get("rules"), "");
});

test("only regex replacements expand control escapes and preserve Markdown", () => {
  const { send } = load({ saved: "/(one)/=>$1\\n\\t\\r\\\\n\\*\\_\ntwo=>\\n" });
  assert.equal(send("one two"), "one\n\t\r\\n\\*\\_ \\n");
});
