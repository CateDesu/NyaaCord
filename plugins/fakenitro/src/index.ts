// @description Sends custom and animated emojis as links, and renders fake emojis, stickers, and GIFs as real ones
// @version 0.4.4
// @author mantikafasi

const { gateway, unchanged } = phoenix;

let emojiSize = "48";
let useHyperLinks = true;
let hyperLinkText = "{{NAME}}";
let renderFakeEmojis = true;
let renderFakeStickers = true;
let renderFakeGifs = true;
let renderOwnMessages = false;
let forceFake = false;

const settings = phoenix.settings.define({
  emojiSize: {
    type: "select",
    title: "Emoji size",
    options: [
      { value: "48" },
      { value: "32" },
      { value: "64" },
      { value: "96" },
      { value: "128" },
      { value: "160" },
    ],
    onChange(v) {
      emojiSize = v;
    },
  },
  useHyperLinks: {
    type: "switch",
    title: "Hide links behind the name",
    description: "Send [name](link) instead of the bare link",
    default: true,
    onChange(v) {
      useHyperLinks = v;
    },
  },
  hyperLinkText: {
    type: "text",
    title: "Link text",
    description: "{{NAME}} is replaced with the emoji's name",
    default: "{{NAME}}",
    onChange(v) {
      hyperLinkText = v;
    },
  },
  renderFakeEmojis: {
    type: "switch",
    title: "Render fake emojis",
    description: "Display fake Nitro emoji links as real custom emojis",
    default: true,
    onChange(v) {
      renderFakeEmojis = v;
    },
  },
  renderFakeStickers: {
    type: "switch",
    title: "Render fake stickers",
    description: "Display fake Nitro sticker links as real stickers",
    default: true,
    onChange(v) {
      renderFakeStickers = v;
    },
  },
  renderFakeGifs: {
    type: "switch",
    title: "Render fake GIFs",
    description: "Display hyperlinked GIFs as clean native GIF embeds",
    default: true,
    onChange(v) {
      renderFakeGifs = v;
    },
  },
  renderOwnMessages: {
    type: "switch",
    title: "Include your own messages",
    description: "Also render fake emojis, stickers, and GIFs in your own messages",
    default: false,
    onChange(v) {
      renderOwnMessages = v;
    },
  },
  forceFake: {
    type: "switch",
    title: "Always spoof emojis",
    description: "Send external and animated emojis as links even when you have Nitro (useful when external emojis are blocked)",
    default: false,
    onChange(v) {
      forceFake = v;
    },
  },
});

emojiSize = settings.emojiSize;
useHyperLinks = settings.useHyperLinks;
hyperLinkText = settings.hyperLinkText;
renderFakeEmojis = settings.renderFakeEmojis;
renderFakeStickers = settings.renderFakeStickers;
renderFakeGifs = settings.renderFakeGifs;
renderOwnMessages = settings.renderOwnMessages;
forceFake = settings.forceFake;

interface Emoji {
  id: string;
  name: string;
  animated: boolean;
  available: boolean;
  guild: string;
}

interface CachedSticker {
  id: string;
  name: string;
  format_type: number;
}

const emojis = new Map<string, Emoji>();
const byName = new Map<string, Emoji[]>();
const stickers = new Map<string, CachedSticker>();
const channelGuild = new Map<string, string>();
// The emoji last picked for each name, which `:name:` in the message box means.
const picked = new Map<string, Emoji>();
// The emoji and sticker ids of messages we rewrote, so delayed embed-only
// MESSAGE_UPDATE frames drop their fake embeds too.
const transformed = new Map<string, Set<string>>();
const TRANSFORMED_LIMIT = 2048;
// The real tier and user id, before any spoofing, from the app's cache. Null until
// the account has synced there once.
let premiumType: number | null = null;
let currentUserId: string | null = null;

const addEmojis = (guild: string, list: Phoenix.Emoji[] | undefined) => {
  for (const e of list ?? []) {
    if (!e.id || !e.name || emojis.has(e.id)) continue;
    const emoji = { id: e.id, name: e.name, animated: !!e.animated, available: e.available !== false, guild };
    emojis.set(e.id, emoji);
    const existing = byName.get(e.name);
    if (existing) existing.push(emoji);
    else byName.set(e.name, [emoji]);
  }
};

const addStickers = (list: Phoenix.Sticker[] | undefined) => {
  for (const s of list ?? []) {
    if (!s.id || !s.name) continue;
    stickers.set(s.id, { id: s.id, name: s.name, format_type: s.format_type });
  }
};

// Phoenix loads guilds lazily and never hands READY to plugins: guilds and their
// emojis/stickers live in its cache. Ids in keys are zero-padded to 20 digits.
const BOOTSTRAP_GAP_MS = 5000;
const BOOTSTRAP_WINDOW_MS = 30_000;
const missingTables = new Set<string>();
let lastLoad = 0;
let loading = false;
let pendingForce = false;
let lastGuilds = 0;
let bootstrapUntil = Date.now() + BOOTSTRAP_WINDOW_MS;
let stableLoads = 0;

const unpad = (id: string) => id.replace(/^0+/, "");
const load = async () => {
  loading = true;
  lastLoad = Date.now();
  try {
    const prevEmojis = emojis.size;
    const prevStickers = stickers.size;
    const prevChannels = channelGuild.size;
    const prevGuilds = lastGuilds;
    let guildCount = 0;
    let schemaReady = false;
    try {
      const guilds = await phoenix.stores.sql<{ g: string; e: string | null; s: string | null }>(
        "SELECT k AS g, json_extract(CAST(v AS TEXT), '$.emojis') AS e," +
          " json_extract(CAST(v AS TEXT), '$.stickers') AS s FROM guilds",
      );
      schemaReady = true;
      guildCount = guilds.length;
      for (const { g, e, s } of guilds) {
        if (e) addEmojis(unpad(g), JSON.parse(e));
        if (s) addStickers(JSON.parse(s));
      }
    } catch {
      // Older Android SQLite builds lack json_extract, so parse the rows in JS.
      try {
        const guilds = await phoenix.stores.sql<{ g: string; v: string | null }>(
          "SELECT k AS g, CAST(v AS TEXT) AS v FROM guilds",
        );
        schemaReady = true;
        guildCount = guilds.length;
        for (const { g, v } of guilds) {
          if (!v) continue;
          try {
            const parsed = JSON.parse(v) as { emojis?: Phoenix.Emoji[]; stickers?: Phoenix.Sticker[] };
            addEmojis(unpad(g), parsed.emojis);
            addStickers(parsed.stickers);
          } catch {}
        }
      } catch {}
    }
    if (guildCount > lastGuilds) {
      lastGuilds = guildCount;
    }
    // `guild:channel` keys: Android keeps them in `channel_stubs`, Desktop in
    // `channels`. One row per guild keeps this under the 10000-row limit.
    for (const table of ["channel_stubs", "channels"]) {
      if (missingTables.has(table)) continue;
      try {
        const channels = await phoenix.stores.sql<{ g: string; c: string | null }>(
          `SELECT substr(k, 1, 20) AS g, group_concat(substr(k, 22)) AS c FROM ${table}` +
            " WHERE k NOT LIKE '00000000000000000000:%' GROUP BY 1",
        );
        for (const { g, c } of channels) {
          if (!c) continue;
          for (const id of c.split(",")) channelGuild.set(unpad(id), unpad(g));
        }
      } catch (err) {
        if (schemaReady && /no such table/i.test(String(err))) missingTables.add(table);
      }
    }
    const grew =
      guildCount !== prevGuilds ||
      emojis.size !== prevEmojis ||
      stickers.size !== prevStickers ||
      channelGuild.size !== prevChannels;
    if (guildCount > 0 && !grew) {
      stableLoads += 1;
      bootstrapUntil = 0;
    } else if (grew) {
      stableLoads = 0;
    }
    if (prevGuilds === 0 || grew) {
      phoenix.log.info(
        `${emojis.size} emojis, ${stickers.size} stickers in ${guildCount} servers, ${channelGuild.size} channels`,
      );
    }
  } finally {
    loading = false;
    if (pendingForce) {
      pendingForce = false;
      reload();
    }
  }
};
const reload = () => load().catch((err) => phoenix.log.warn(`reading the cache: ${err}`));
const needsBootstrap = () => lastGuilds === 0 || (stableLoads === 0 && Date.now() < bootstrapUntil);
const refreshCache = (force = false) => {
  if (loading) {
    if (force) pendingForce = true;
    return;
  }
  if (!force) {
    if (!needsBootstrap()) return;
    if (Date.now() - lastLoad < BOOTSTRAP_GAP_MS) return;
  }
  reload();
};
refreshCache(true);

type GuildPayload = {
  id?: string;
  emojis?: Phoenix.Emoji[];
  stickers?: Phoenix.Sticker[];
  channels?: Phoenix.Channel[];
  properties?: { id?: string };
  guild?: GuildPayload;
};

const ingestGuild = (raw: unknown) => {
  const payload = raw as GuildPayload | null | undefined;
  const guild = payload?.guild ?? payload;
  const id = guild?.id ?? guild?.properties?.id;
  if (!id) return false;
  let saw = false;
  if (guild?.emojis?.length) {
    addEmojis(id, guild.emojis);
    saw = true;
  }
  if (guild?.stickers?.length) {
    addStickers(guild.stickers);
    saw = true;
  }
  if (guild?.channels?.length) {
    for (const channel of guild.channels) {
      if (channel?.id) channelGuild.set(channel.id, id);
    }
    saw = true;
  }
  return saw;
};

if (gateway.guildCreate) {
  phoenix.on(gateway.guildCreate, (guild) => {
    ingestGuild(guild);
  });
}
if (gateway.initialGuild) {
  phoenix.on(gateway.initialGuild, (guild) => {
    if (!ingestGuild(guild) && needsBootstrap()) refreshCache();
  });
}
if (gateway.channelCreate) {
  phoenix.on(gateway.channelCreate, (channel) => {
    const c = channel as Phoenix.Channel;
    if (c?.id && c.guild_id) channelGuild.set(c.id, c.guild_id);
  });
}
if (gateway.guildEmojisUpdate) {
  phoenix.on(gateway.guildEmojisUpdate, (update) => addEmojis(update.guild_id, update.emojis));
}
if (gateway.guildStickersUpdate) {
  phoenix.on(gateway.guildStickersUpdate, (update) => {
    const payload = update as { stickers?: Phoenix.Sticker[] };
    addStickers(payload.stickers);
  });
}

const applyUser = (user: { id?: string; premium_type?: number } | null | undefined): boolean => {
  if (!user?.id) return false;
  premiumType = user.premium_type ?? 0;
  // Desktop switches accounts without reloading plugins.
  let switched = false;
  if (currentUserId !== null && currentUserId !== user.id) {
    switched = true;
    for (const map of [emojis, byName, stickers, channelGuild, picked, transformed] as Map<string, unknown>[]) {
      map.clear();
    }
    missingTables.clear();
    lastGuilds = 0;
    stableLoads = 0;
    bootstrapUntil = Date.now() + BOOTSTRAP_WINDOW_MS;
    refreshCache(true);
  }
  currentUserId = user.id;
  return switched;
};

let fetchingMe = false;
let pendingFetchMeForce = false;
const fetchMeFallback = (force = false) => {
  if (!force && premiumType !== null) return;
  if (fetchingMe) {
    if (force) pendingFetchMeForce = true;
    return;
  }
  fetchingMe = true;
  phoenix.discord
    .get("/users/@me")
    .then((res) => {
      if (res.ok) applyUser(res.json<Phoenix.CurrentUser>());
    })
    .catch(() => {})
    .finally(() => {
      fetchingMe = false;
      if (pendingFetchMeForce) {
        pendingFetchMeForce = false;
        fetchMeFallback(true);
      }
    });
};

let readingTier = false;
let pendingTierForce = false;
const readTier = (force = false) => {
  if (!force && premiumType !== null) return;
  if (readingTier) {
    if (force) pendingTierForce = true;
    return;
  }
  readingTier = true;
  phoenix.discord
    .me()
    .then((user) => {
      if (user) applyUser(user);
      else fetchMeFallback(force);
    })
    .catch((err) => {
      phoenix.log.warn(`reading the account: ${err}`);
      fetchMeFallback(force);
    })
    .finally(() => {
      readingTier = false;
      if (pendingTierForce) {
        pendingTierForce = false;
        readTier(true);
      }
    });
};
readTier(true);
// READY skips the event registry on mobile, so this only fires on Desktop.
if (gateway.ready) {
  phoenix.on(gateway.ready, (ready) => {
    const switched = applyUser(ready.user);
    const guilds = (ready as Phoenix.Ready & { guilds?: unknown[] }).guilds;
    if (Array.isArray(guilds)) {
      for (const guild of guilds) ingestGuild(guild);
    }
    stableLoads = 0;
    bootstrapUntil = Date.now() + BOOTSTRAP_WINDOW_MS;
    if (!switched && lastGuilds === 0) refreshCache(true);
  });
}
if (gateway.userUpdate) {
  phoenix.on(gateway.userUpdate, (user) => applyUser(user));
}
// A first login fills the cache by now.
// ponytail: a tier bought or lost mid-session shows on the next sync.
if (gateway.readySupplemental) {
  phoenix.on(gateway.readySupplemental, () => {
    stableLoads = 0;
    bootstrapUntil = Date.now() + BOOTSTRAP_WINDOW_MS;
    readTier(true);
    refreshCache(true);
  });
}

// What Discord lets a non-Nitro user send: the server's own static emojis.
// With Nitro, anything (external emoji permission is not checked). While the
// tier is unknown, emojis go out untouched rather than as links for Nitro users.
const usable = (emoji: Emoji, guild: string | undefined) =>
  emoji.available &&
  ((!forceFake && (premiumType ?? 1) > 0) || (!emoji.animated && emoji.guild === guild));

const link = (emoji: Emoji) => {
  const name = encodeURIComponent(emoji.name);
  const url = `https://cdn.discordapp.com/emojis/${emoji.id}.${emoji.animated ? "gif" : "webp"}?size=${emojiSize}&name=${name}&lossless=true`;
  if (!useHyperLinks) return url;
  return `[${hyperLinkText.replaceAll("{{NAME}}", emoji.name)}](${url})`;
};

// Rewrites `<a:name:id>` tokens the sender can't use into links, and `:name:`
// shortcodes into links when no usable emoji matches so Phoenix expands usable
// shortcodes itself. Links need whitespace around them to embed, one space
// between adjacent ones.
// ponytail: a `:name:` shared by several servers picks the first one we saw
// when none of them is usable here.
// Skip already-rewritten CDN emoji links so `hyperLinkText` values like
// `:{{NAME}}:` are not rewritten again by `onRequest` or on message edit.
const REWRITE_RE =
  /\[[^\]\n]*\]\(https?:\/\/(?:cdn\.discordapp\.com|media\.discordapp\.net)\/emojis\/\d+\.(?:png|jpe?g|webp|gif)(?:[?#][^\s)<>]*)?\)|(?<!\\)<a?:(\w+):(\d+)>|(?<![\\<]):(\w+):(?!\d)/g;

const rewrite = (text: string, guild: string | undefined) => {
  let linked = -1;
  return text.replace(REWRITE_RE, (match, _n, id, name, offset: number, whole: string) => {
    if (!id && !name) return match;
    let emoji: Emoji | undefined;
    if (id) {
      emoji = emojis.get(id);
      if (!emoji || usable(emoji, guild)) return match;
    } else {
      const found = picked.has(name) ? [picked.get(name)!] : (byName.get(name) ?? []);
      if (found.some((e) => usable(e, guild))) return match;
      emoji = found.find((e) => e.available);
      if (!emoji) return match;
    }
    const end = offset + match.length;
    const before = offset > 0 && offset !== linked && !/\s/.test(whole[offset - 1]) ? " " : "";
    const after = end < whole.length && !/\s/.test(whole[end]) ? " " : "";
    linked = end;
    return before + link(emoji) + after;
  });
};

const guildOf = (ctx: Phoenix.UiContext) => (ctx.channelId ? channelGuild.get(ctx.channelId) : undefined);

// Phoenix answers a press on a locked emoji with a Nitro ad. Put `:name:` in
// the message box instead, like an unlocked pick, and remember which emoji it
// was, since several servers can have one by that name.
phoenix.messages.onEmojiPick((id, ctx) => {
  const emoji = emojis.get(id);
  if (!emoji) {
    refreshCache();
    return;
  }
  if (usable(emoji, guildOf(ctx))) return;
  picked.set(emoji.name, emoji);
  return `:${emoji.name}: `;
});

phoenix.messages.onSend((text, ctx) => {
  if (ctx.currentUserId && currentUserId !== null && ctx.currentUserId !== currentUserId) {
    premiumType = null;
    readTier(true);
  } else if (premiumType === null) {
    readTier(true);
  }
  if (needsBootstrap()) refreshCache();
  if (!text.includes(":")) return;
  const result = rewrite(text, guildOf(ctx));
  return result === text ? undefined : result;
});

const sendChannelId = (path: string) => {
  const clean = path.split(/[?#]/, 1)[0];
  const match = /^\/channels\/(\d+)\/messages(?:\/\d+)?$/.exec(clean);
  return match ? match[1] : undefined;
};

// Sends and edits the composer hook missed, like a picked emoji the mirror
// didn't see. Text onSend already rewrote comes through unchanged.
const rewriteRequest = (req: Phoenix.InterceptedRequest): Phoenix.RequestHookResult => {
  if (premiumType === null) readTier();
  if (needsBootstrap()) refreshCache();
  if (!req.body.includes(":")) return;
  const channelId = sendChannelId(req.path);
  if (!channelId) return;
  const body = req.json<{ content?: unknown }>();
  if (!body || typeof body.content !== "string" || !body.content.includes(":")) return;
  const result = rewrite(body.content, channelGuild.get(channelId));
  if (result === body.content) return;
  return { body: { ...body, content: result } };
};

phoenix.discord.onRequest({ method: "POST", pathPrefix: "/channels/", pathSuffix: "/messages" }, rewriteRequest);
phoenix.discord.onRequest({ method: "PATCH", pathPrefix: "/channels/", pathIncludes: "/messages/" }, rewriteRequest);

// --- Incoming rendering: turn fake Nitro emojis, stickers, and GIFs into real ones ---

const CODE_SPLIT = /(```[\s\S]*?```|`[^`\n]+`)/g;
// `[label](url)` or a bare url (not inside `<...>`, `(...)` or `[...]`) to a CDN asset.
const cdnLinks = (path: string, exts: string) => {
  const url = `https?:\\/\\/(?:cdn\\.discordapp\\.com|media\\.discordapp\\.net)\\/${path}\\/\\d{15,22}\\.(?:${exts})(?:[?#][^\\s)<>]*)?`;
  return new RegExp(`\\[([^\\]\\n]*)\\]\\((${url})\\)|(?<![<(\\[])(${url})`, "gi");
};
const EMOJI_LINK_RE = cdnLinks("emojis", "png|jpe?g|webp|gif");
const STICKER_LINK_RE = cdnLinks("stickers", "png|webp|gif|apng|json");
// The id and extension of a CDN asset url, or of an embed's.
const ASSET_RE = /\/(emojis|stickers)\/(\d{15,22})\.(\w+)/i;
const GIF_HYPERLINK_RE = /\[([^\]\n]*)\]\((https?:\/\/[^\s)<>]+)\)/g;
const GIF_URL_RE =
  /^https?:\/\/(?:(?:www\.)?(?:tenor\.com\/view\/|giphy\.com\/gifs\/|klipy\.com\/gifs\/)|(?:media\d*|c|i)\.tenor\.com\/|(?:media\d*|i)\.giphy\.com\/|static\.klipy\.com\/|[^\s?#]+\.gif(?:[?#]|$))/i;
const INVISIBLE_LABEL_RE = /^[\s​-‏⁠⠀﻿._-]*$/;

const safeDecode = (s: string) => {
  try {
    return decodeURIComponent(s.replaceAll("+", " "));
  } catch {
    return s;
  }
};

// QuickJS has no URLSearchParams.
const parseQuery = (url: string) => {
  const out = new Map<string, string>();
  const q = url.indexOf("?");
  if (q === -1) return out;
  const hash = url.indexOf("#", q);
  for (const part of url.slice(q + 1, hash === -1 ? url.length : hash).split("&")) {
    if (!part) continue;
    const eq = part.indexOf("=");
    const key = eq === -1 ? part : part.slice(0, eq);
    out.set(safeDecode(key).toLowerCase(), eq === -1 ? "" : safeDecode(part.slice(eq + 1)));
  }
  return out;
};

const emojiName = (raw: string | undefined) => {
  const cleaned = (raw ?? "").replace(/^:+|:+$/g, "").replace(/[^a-zA-Z0-9_]/g, "");
  return cleaned.length >= 2 ? cleaned.slice(0, 32) : "";
};

const stickerName = (raw: string | undefined) =>
  (raw ?? "").replace(/[​-‏⁠⠀﻿]/g, "").trim().slice(0, 32);

// Sticker format types: 1 PNG, 2 APNG, 3 Lottie, 4 GIF.
const stickerFormat = (id: string, ext: string, params: Map<string, string>) => {
  const cached = stickers.get(id);
  if (cached) return cached.format_type;
  if (ext === "gif") return 4;
  if (ext === "json") return 3;
  if (ext === "apng" || params.get("animated")?.toLowerCase() === "true") return 2;
  return 1;
};

const rememberTransformed = (id: string, ids: Set<string>) => {
  transformed.set(id, ids);
  if (transformed.size > TRANSFORMED_LIMIT) {
    const oldest = transformed.keys().next().value;
    if (oldest !== undefined) transformed.delete(oldest);
  }
};

// Drops the image embeds Discord made for links we turned into emojis or stickers.
const stripFakeEmbeds = (embeds: Phoenix.Embed[] | undefined, ids: Set<string>) => {
  if (!embeds?.length || !ids.size) return false;
  const kept = embeds.filter(
    (embed) =>
      ![embed.url, embed.image?.url, embed.thumbnail?.url].some((url) => {
        const asset = url && ASSET_RE.exec(url);
        return !!asset && ids.has(asset[2]);
      }),
  );
  if (kept.length === embeds.length) return false;
  embeds.splice(0, embeds.length, ...kept);
  return true;
};

type TransformableMessage = {
  id?: string;
  author?: { id?: string };
  content?: string;
  embeds?: Phoenix.Embed[];
  sticker_items?: Phoenix.StickerItem[];
  referenced_message?: TransformableMessage | null;
  message_snapshots?: { message?: TransformableMessage }[];
};

const rendering = () => renderFakeEmojis || renderFakeStickers || renderFakeGifs;

// Rewrites fake emoji and sticker links outside code into real ones, and
// unwraps hyperlinked GIFs.
const renderContent = (content: string, ids: Set<string>, found: Phoenix.StickerItem[]) => {
  const fakeEmojis = renderFakeEmojis;
  const fakeStickers = renderFakeStickers;
  const fakeGifs = renderFakeGifs;
  const parts = content.split(CODE_SPLIT);
  for (let i = 0; i < parts.length; i += 2) {
    if (!parts[i].includes("http")) continue;
    if (fakeEmojis) {
      parts[i] = parts[i].replace(EMOJI_LINK_RE, (_m, label, mdUrl, bareUrl) => {
        const url: string = mdUrl ?? bareUrl;
        const [, , id, ext] = ASSET_RE.exec(url)!;
        const params = parseQuery(url);
        const flag = params.get("animated")?.toLowerCase();
        const animated =
          ext.toLowerCase() === "gif" || flag === "true" || flag === "1" || (flag !== "false" && !!emojis.get(id)?.animated);
        ids.add(id);
        const name = emojiName(params.get("name")) || emojis.get(id)?.name || emojiName(label) || "emoji";
        return `<${animated ? "a" : ""}:${name}:${id}>`;
      });
    }
    if (fakeStickers) {
      parts[i] = parts[i].replace(STICKER_LINK_RE, (_m, label, mdUrl, bareUrl) => {
        const url: string = mdUrl ?? bareUrl;
        const [, , id, ext] = ASSET_RE.exec(url)!;
        const params = parseQuery(url);
        ids.add(id);
        if (!found.some((s) => s.id === id)) {
          const name = stickers.get(id)?.name || stickerName(params.get("name")) || stickerName(label) || "Sticker";
          found.push({ id, name, format_type: stickerFormat(id, ext.toLowerCase(), params) });
        }
        return "";
      });
    }
  }
  let text = parts.join("");
  if (found.length) text = text.replace(/[ \t]{2,}/g, " ").trim();

  if (fakeGifs && text.includes("](")) {
    // A message that is only a hyperlinked GIF shows as the GIF alone when the link is bare.
    const alone = /^\[[^\]\n]*\]\((https?:\/\/[^\s)<>]+)\)$/.exec(text.trim());
    if (alone && GIF_URL_RE.test(alone[1])) return alone[1];
    // Invisible-label GIF links beside text only hide the GIF's url; its embed stays.
    const gifParts = text.split(CODE_SPLIT);
    for (let i = 0; i < gifParts.length; i += 2) {
      gifParts[i] = gifParts[i].replace(GIF_HYPERLINK_RE, (match, label: string, url: string) =>
        GIF_URL_RE.test(url) && INVISIBLE_LABEL_RE.test(label) ? "" : match,
      );
    }
    const unwrapped = gifParts.join("");
    if (unwrapped !== text) text = unwrapped.replace(/[ \t]{2,}/g, " ").trim();
  }
  return text;
};

const transformSingle = (message: TransformableMessage): boolean => {
  if (!rendering()) return false;
  if (!renderOwnMessages && currentUserId && message.author?.id === currentUserId) return false;

  // Embed-only MESSAGE_UPDATE frames carry no `content`; strip fake embeds we already converted.
  if (typeof message.content !== "string") {
    const prev = message.id && transformed.get(message.id);
    return !!prev && stripFakeEmbeds(message.embeds, prev);
  }
  if (!message.content.includes("http")) return false;

  const ids = new Set<string>();
  const found: Phoenix.StickerItem[] = [];
  const content = renderContent(message.content, ids, found);
  let changed = content !== message.content;
  message.content = content;

  const existing = message.sticker_items ?? [];
  const added = found.filter((s) => !existing.some((e) => e.id === s.id));
  if (added.length) {
    message.sticker_items = [...existing, ...added];
    changed = true;
  }
  if (ids.size) {
    if (message.id) rememberTransformed(message.id, ids);
    if (stripFakeEmbeds(message.embeds, ids)) changed = true;
  }
  return changed;
};

const transformMessage = (message: TransformableMessage | null | undefined): boolean => {
  if (!message || typeof message !== "object") return false;
  let changed = transformSingle(message);
  if (transformMessage(message.referenced_message)) changed = true;
  for (const snap of message.message_snapshots ?? []) {
    if (transformMessage(snap?.message)) changed = true;
  }
  return changed;
};

for (const event of [gateway.messageCreate, gateway.messageUpdate]) {
  if (event) {
    phoenix.hook(event, {
      before(message) {
        if (needsBootstrap()) refreshCache();
        if (!transformMessage(message)) return unchanged;
      },
    });
  }
}

// History loads pass through here on every channel open, so pages with
// nothing to render are left unparsed.
const worthParsing = (res: Phoenix.InterceptedResponse) =>
  res.status >= 200 &&
  res.status < 300 &&
  rendering() &&
  (res.body.includes("/emojis/") || res.body.includes("/stickers/") || res.body.includes("]("));

// A single message (POST/PATCH), a message list, the pins' `{ items: [{ message }] }`,
// or search's `{ messages: [[message]] }`.
const transformResponse = (res: Phoenix.InterceptedResponse) => {
  if (!worthParsing(res)) return;
  const data = res.json<
    | TransformableMessage
    | TransformableMessage[]
    | { items?: { message?: TransformableMessage }[]; messages?: TransformableMessage[][] }
  >();
  if (!data) return;
  const list: (TransformableMessage | undefined)[] = Array.isArray(data)
    ? data
    : "items" in data || "messages" in data
      ? [...(data.items ?? []).map((entry) => entry?.message), ...(data.messages ?? []).flat()]
      : [data as TransformableMessage];
  let changed = false;
  for (const message of list) {
    if (transformMessage(message)) changed = true;
  }
  return changed ? { body: data } : undefined;
};

for (const [method, pathPrefix, pathSuffix] of [
  ["GET", "/channels/", "/messages"],
  ["POST", "/channels/", "/messages"],
  ["GET", "/channels/", "/pins"],
  ["GET", "/channels/", "/messages/search"],
  ["GET", "/guilds/", "/messages/search"],
] as const) {
  phoenix.discord.onResponse({ method, pathPrefix, pathSuffix }, transformResponse);
}
phoenix.discord.onResponse(
  { method: "PATCH", pathPrefix: "/channels/", pathIncludes: "/messages/" },
  transformResponse,
);
