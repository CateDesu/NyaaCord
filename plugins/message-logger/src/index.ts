// @description Keeps deleted messages and edit history
// @version 0.3.3
// @author amaanq
// @permissions gateway discord-write

const { gateway, unchanged } = phoenix;

const parseIds = (list: string) => new Set(list.split(/[\s,]+/).filter(Boolean));

let keepDeleted = true;
let keepEdits = true;
let keepAttachments = true;
let ignoreBots = true;
let ignoredUsers = new Set<string>();
let ignoredChannels = new Set<string>();
let ignoredGuilds = new Set<string>();

const settings = phoenix.settings.define({
  keepDeleted: {
    type: "switch",
    title: "Keep deleted messages",
    description: "Keep deleted messages, in red",
    default: true,
    onChange(value) {
      keepDeleted = value;
    },
  },
  keepEdits: {
    type: "switch",
    title: "Keep edit history",
    description: "Show earlier versions under edited messages",
    default: true,
    onChange(value) {
      keepEdits = value;
      history.update?.();
    },
  },
  keepAttachments: {
    type: "switch",
    title: "Keep removed attachments",
    description: "Leave attachments an edit took off the message in place",
    default: true,
    onChange(value) {
      keepAttachments = value;
    },
  },
  clearHistory: {
    type: "button",
    title: "Clear history",
    description: "Message history\nForget deleted messages, earlier edits and removed attachments from this session.",
    async onPress() {
      const choice = await phoenix.ui.choose({
        title: "Clear Message Logger history?",
        message: "Clear local history across all channels for this session? This cannot be undone. Logging will continue.",
        options: [{ label: "Clear history", danger: true }, "Cancel"],
      });
      if (choice === 0) clearHistory();
    },
  },
  ignoreBots: {
    type: "switch",
    title: "Ignore bots",
    description: "Skip messages sent by bots",
    default: true,
    onChange(value) {
      ignoreBots = value;
      refreshFilters();
    },
  },
  ignoreUsers: {
    type: "text",
    title: "Ignored users",
    description: "User IDs separated by commas or spaces",
    default: "",
    onChange(value) {
      ignoredUsers = parseIds(value);
      refreshFilters();
    },
  },
  ignoreChannels: {
    type: "text",
    title: "Ignored channels",
    description: "Channel IDs separated by commas or spaces",
    default: "",
    onChange(value) {
      ignoredChannels = parseIds(value);
      refreshFilters();
    },
  },
  ignoreGuilds: {
    type: "text",
    title: "Ignored servers",
    description: "Server IDs separated by commas or spaces",
    default: "",
    onChange(value) {
      ignoredGuilds = parseIds(value);
      refreshFilters();
    },
  },
});

keepDeleted = settings.keepDeleted;
keepEdits = settings.keepEdits;
keepAttachments = settings.keepAttachments;
ignoreBots = settings.ignoreBots;
ignoredUsers = parseIds(settings.ignoreUsers);
ignoredChannels = parseIds(settings.ignoreChannels);
ignoredGuilds = parseIds(settings.ignoreGuilds);

// Keep all message render and schema fields while omitting nonce and gateway metadata.
const SNAPSHOT_KEYS = [
  "id",
  "channel_id",
  "lobby_id",
  "author",
  "content",
  "timestamp",
  "edited_timestamp",
  "tts",
  "mention_everyone",
  "mentions",
  "mention_roles",
  "mention_channels",
  "attachments",
  "embeds",
  "reactions",
  "pinned",
  "webhook_id",
  "type",
  "activity",
  "application",
  "application_id",
  "flags",
  "message_reference",
  "referenced_message",
  "message_snapshots",
  "call",
  "interaction",
  "interaction_metadata",
  "resolved",
  "thread",
  "role_subscription_data",
  "purchase_notification",
  "gift_info",
  "components",
  "sticker_items",
  "stickers",
  "poll",
  "changelog_id",
  "soundboard_sounds",
  "potions",
  "shared_client_theme",
  "channel_type",
  "guild_id",
  "member",
] as const;

type SnapshotKey = (typeof SNAPSHOT_KEYS)[number];
type MessageSnapshot = Partial<Pick<Phoenix.GatewayMessage, SnapshotKey>>;

interface Change {
  /// The text before an edit, or the attachments an edit removed.
  text: string;
  removed: boolean;
  at: number;
}

interface Seen {
  origin: Origin;
  content: string;
  attachments: Phoenix.Attachment[];
  retained?: Set<string>;
  changes: Change[];
  deletedAt?: number;
  repainted?: boolean;
  /// Kept in place by desktop's optimistic delete hook, so DELETE does not reinsert it.
  kept?: boolean;
  /// Slim render snapshot on desktop, to put back a message this client deleted.
  message?: MessageSnapshot;
}

const EPHEMERAL = 64;
const RED = 0xfff23f43;
const limit = 8192;
const seen = new Map<string, Seen>();
interface Origin {
  flags?: number;
  bot?: boolean;
  user?: string;
  channel?: string;
  guild?: string;
}
const skipped = new Map<string, Origin>();

const ignored = (origin: Origin) =>
  ((origin.flags ?? 0) & EPHEMERAL) !== 0 ||
  (ignoreBots && origin.bot === true) ||
  (origin.user !== undefined && ignoredUsers.has(origin.user)) ||
  (origin.channel !== undefined && ignoredChannels.has(origin.channel)) ||
  (origin.guild !== undefined && ignoredGuilds.has(origin.guild));

function observe(message: MessageSnapshot & { id: string }): Origin | undefined {
  const entry = seen.get(message.id);
  const previous = entry?.origin ?? skipped.get(message.id);
  const origin = {
    flags: message.flags ?? previous?.flags,
    bot: message.author?.bot ?? previous?.bot,
    user: message.author?.id ?? previous?.user,
    channel: message.channel_id ?? previous?.channel,
    guild: message.guild_id ?? previous?.guild,
  };
  if (ignored(origin)) {
    if (seen.delete(message.id)) {
      history.update?.(message.id);
      deleted.update?.(message.id);
    }
    skipped.set(message.id, origin);
    if (skipped.size > limit) skipped.delete(skipped.keys().next().value!);
    return;
  }
  skipped.delete(message.id);
  if (entry) entry.origin = origin;
  return origin;
}

const pickSnapshot = (
  source: Record<string, unknown>,
  prev?: MessageSnapshot,
  slimReferenced = true,
): MessageSnapshot => {
  const out: Record<string, unknown> = prev ? { ...prev } : {};
  for (const key of SNAPSHOT_KEYS) {
    const value = source[key];
    if (value === undefined) continue;
    if (key === "referenced_message") {
      if (!slimReferenced) continue;
      out[key] =
        value !== null && typeof value === "object"
          ? pickSnapshot(value as Record<string, unknown>, undefined, false)
          : value;
    } else {
      out[key] = value;
    }
  }
  return out as MessageSnapshot;
};

const remember = (message: Phoenix.GatewayMessage, origin: Origin) => {
  let entry = seen.get(message.id);
  if (!entry) {
    entry = { origin, content: message.content, attachments: [], changes: [] };
    seen.set(message.id, entry);
    if (seen.size > limit) seen.delete(seen.keys().next().value!);
  }
  if (typeof message.content === "string") entry.content = message.content;
  entry.attachments = message.attachments ?? entry.attachments;
  entry.message = pickSnapshot(message as unknown as Record<string, unknown>, entry.message);
  return entry;
};

const pad = (n: number) => String(n).padStart(2, "0");
const clock = (at: number) => {
  const date = new Date(at);
  return `${pad(date.getHours())}:${pad(date.getMinutes())}`;
};

// Earlier versions under the message, oldest first, in the accessory's muted style.
const history = phoenix.ui.addMessageAccessory({
  priority: 1,
  render({ messageId }) {
    const entry = seen.get(messageId);
    if (!keepEdits || !entry?.changes.length || ignored(entry.origin)) return null;
    const text = entry.changes
      .map((change) =>
        change.removed
          ? `Removed ${change.text} · ${clock(change.at)}`
          : `${change.text || "(empty)"} · edited ${clock(change.at)}`,
      )
      .join("\n");
    // Red with the rest of a deleted message.
    return entry.deletedAt === undefined ? text : { text, color: RED };
  },
});

const deleted = phoenix.ui.addMessageAccessory({
  render({ messageId }) {
    const entry = seen.get(messageId);
    if (entry?.deletedAt === undefined || ignored(entry.origin)) return null;
    return { text: `Deleted · ${clock(entry.deletedAt)}`, color: RED, tint: RED };
  },
});

function refreshFilters() {
  history.update?.();
  deleted.update?.();
}

function clearHistory() {
  // Replay only locally suppressed events. No requests go to Discord.
  let failed = false;
  for (const [id, entry] of seen) {
    const { channel, guild } = entry.origin;
    const target = { id, channel_id: channel, ...(guild ? { guild_id: guild } : {}) };
    try {
      if (entry.deletedAt !== undefined) {
        if (channel) phoenix.enqueue(gateway.messageDelete, target);
        seen.delete(id);
        continue;
      }
      entry.changes = [];
      if (entry.retained) {
        const attachments = entry.attachments.filter(file => !entry.retained?.has(file.id));
        if (channel) phoenix.enqueue(gateway.messageUpdate, { ...target, attachments });
        entry.attachments = attachments;
        if (entry.message) entry.message.attachments = attachments;
        entry.retained = undefined;
      }
    } catch {
      failed = true;
    }
  }
  refreshFilters();
  phoenix.ui.notify({ title: failed ? "Some history could not be cleared. Try again." : "Message history cleared" });
}

// Hydrate seen messages from channel history fetches on desktop so edits and
// deletes of messages sent before startup are also captured cleanly.
phoenix.discord.onResponse(
  { method: "GET", pathPrefix: "/channels/", pathSuffix: "/messages" },
  (res) => {
    if (res.status < 200 || res.status >= 300) return;
    const list = res.json<unknown>();
    if (!Array.isArray(list)) return;
    for (const item of list) {
      const msg = item as Phoenix.GatewayMessage;
      if (!msg?.id) continue;
      const origin = observe(msg);
      if (origin && typeof msg.content === "string" && !seen.has(msg.id)) remember(msg, origin);
    }
  },
);

phoenix.hook(gateway.messageCreate, {
  before(message) {
    if (!message.id) return unchanged;
    const origin = observe(message);
    if (!origin || typeof message.content !== "string") return unchanged;
    // A create whose nonce names an existing message replaces that message in
    // place, which would erase it without a delete event.
    const nonce = message.nonce === undefined ? undefined : String(message.nonce);
    let mutated = false;
    if (nonce && nonce !== message.id && seen.has(nonce)) {
      delete message.nonce;
      mutated = true;
    }
    remember(message, origin);
    if (!mutated) return unchanged;
  },
});

phoenix.hook(gateway.messageUpdate, {
  before(message) {
    if (!message.id || !message.channel_id) return unchanged;
    const origin = observe(message);
    if (!origin) return unchanged;
    const old = seen.get(message.id);
    const hasContent = typeof message.content === "string";
    if (!hasContent && !old) return unchanged;
    const at = message.edited_timestamp ? Date.parse(message.edited_timestamp) : Date.now();
    const changes = old?.changes ?? [];
    if (old && hasContent && old.content !== message.content) {
      changes.push({ text: old.content, removed: false, at });
    }
    let mutated = false;
    if (old && Array.isArray(message.attachments)) {
      const current = new Set(message.attachments.map((attachment) => attachment.id));
      const missing = keepAttachments ? old.attachments.filter((attachment) => !current.has(attachment.id)) : [];
      const removed = missing.filter((attachment) => !old.retained?.has(attachment.id));
      if (removed.length) {
        changes.push({ text: removed.map((attachment) => attachment.filename).join(", "), removed: true, at });
      }
      old.retained = missing.length ? new Set(missing.map((attachment) => attachment.id)) : undefined;
      if (missing.length) {
        message.attachments = [...message.attachments, ...missing];
        mutated = true;
      }
    }
    remember(message, origin).changes = changes;
    if (old && (hasContent || mutated)) history.update?.(message.id);
    if (!mutated) return unchanged;
  },
});

// Keep deleted messages marked. On desktop, also handle messages loaded from
// local cache before startup (absent from `seen`) as long as their channel and
// server aren't ignored, and trigger a content-free MESSAGE_UPDATE so GPUI
// repaints the row immediately with its native accessory.
const markDeleted = (id: string, channelId?: string, guildId?: string) => {
  const origin = observe({ id, channel_id: channelId, guild_id: guildId });
  if (!origin) return false;
  let entry = seen.get(id);
  if (!entry) {
    entry = { origin, content: "", attachments: [], changes: [] };
    seen.set(id, entry);
    if (seen.size > limit) seen.delete(seen.keys().next().value!);
  }
  if (entry.deletedAt === undefined) {
    entry.deletedAt = Date.now();
    deleted.update?.(id);
    if (entry.changes.length) history.update?.(id);
  }
  if (channelId && !entry.repainted) {
    try {
      phoenix.dispatch(gateway.messageUpdate, {
        id,
        channel_id: channelId,
        ...(guildId ? { guild_id: guildId } : {}),
      });
      entry.repainted = true;
    } catch {
      // Runs outside a gateway hook during same-client optimistic delete;
      // the follow-up MESSAGE_DELETE gateway event will trigger the repaint.
      entry.kept = true;
    }
  }
  return true;
};

phoenix.hook(gateway.messageDelete, {
  before(message) {
    if (keepDeleted && markDeleted(message.id, message.channel_id, message.guild_id)) {
      return false;
    }
    return unchanged;
  },
});

// Desktop drops a message this client deletes before any gateway event, so
// once Discord confirms the delete, the message goes back in and is marked.
phoenix.discord.onResponse({ method: "DELETE", pathPrefix: "/channels/", pathIncludes: "/messages/" }, (res) => {
  const [root, channelId, resource, id, rest] = res.path.split(/[?#]/, 1)[0].split("/").slice(1);
  if (
    res.status < 200 ||
    res.status >= 300 ||
    root !== "channels" ||
    resource !== "messages" ||
    !channelId ||
    !id ||
    rest !== undefined ||
    !keepDeleted
  ) {
    return;
  }
  const entry = seen.get(id);
  const message = entry?.message;
  if (!message || entry.kept || message.channel_id !== channelId || !markDeleted(id)) return;
  phoenix.enqueue(gateway.messageCreate, message);
});

phoenix.hook(gateway.messageDeleteBulk, {
  before(bulk) {
    if (!keepDeleted) return unchanged;
    const kept = bulk.ids.filter((id) => !markDeleted(id, bulk.channel_id, bulk.guild_id));
    if (kept.length === bulk.ids.length) return unchanged;
    bulk.ids = kept;
    if (!bulk.ids.length) return false;
  },
});
