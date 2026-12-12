import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import { runInNewContext } from "node:vm";

const source = stripTypeScriptTypes(readFileSync(new URL("./index.ts", import.meta.url), "utf8"));

test("merges community badges with existing ones and leaves the personal editor alone", async () => {
  const hooks = new Map();
  const badge = { mod: "vencord", tooltip: "Donor", badge: "https://example.org/badge.png" };
  const users = { "24": [badge, badge, { ...badge, mod: "discord", badge: "https://example.org/b.png" }] };
  const phoenix = {
    settings: { define: () => ({ showCustom: true, badgeVault: false }) },
    storage: new Map(),
    fetch: async () => ({ ok: true, json: () => ({ users }) }),
    discord: { onResponse(filter, fn) { hooks.set(filter.pathSuffix, fn); } },
  };
  runInNewContext(source, { phoenix });
  await setImmediate();
  const profile = hooks.get("/profile")({
    path: "/users/24/profile?guild_id=12", status: 200, json: () => ({ badges: [{ id: "1" }] }),
  });
  assert.equal(profile.body.badges.length, 2);
  assert.equal(profile.body.badges[0].description, "Vencord Donor");
  assert.equal(profile.body.badges[1].id, "1");
  const directory = hooks.get("/badges");
  assert.equal(directory({ path: "/users/@me/badges", status: 200 }), undefined);
  assert.equal(directory({ path: "/users/24/badges", status: 404 }).status, 200);
});
