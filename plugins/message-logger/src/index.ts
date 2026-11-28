// @description Keeps deleted messages and edit history
// @version 0.3.1
// @author amaanq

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
  ignoreBots: {
    type: "switch",
    title: "Ignore bots",
    description: "Skip messages sent by bots",
    default: true,
    onChange(value) {
      ignoreBots = value;
    },
  },
  ignoreUsers: {
    type: "text",
    title: "Ignored users",
    description: "User IDs separated by commas or spaces",
    default: "",
    onChange(value) {
      ignoredUsers = parseIds(value);
    },
  },
  ignoreChannels: {
    type: "text",
    title: "Ignored channels",
    description: "Channel IDs separated by commas or spaces",
    default: "",
    onChange(value) {
      ignoredChannels = parseIds(value);
    },
  },
  ignoreGuilds: {
    type: "text",
    title: "Ignored servers",
    description: "Server IDs separated by commas or spaces",
    default: "",
    onChange(value) {
      ignoredGuilds = parseIds(value);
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
  content: string;
  attachments: Phoenix.Attachment[];
  changes: Change[];
  deletedAt?: number;
  repainted?: boolean;
  /// Kept in place by desktop's optimistic delete hook, so DELETE does not reinsert it.
  kept?: boolean;
  /// Slim render snapshot on desktop, to put back a message this client deleted.
  message?: MessageSnapshot;
}

const isDesktop = typeof (phoenix as { bridge?: unknown }).bridge === "undefined";

const EPHEMERAL = 64;
const RED = 0xfff23f43;
const limit = 8192;
const seen = new Map<string, Seen>();

const ignored = (message: Phoenix.GatewayMessage) =>
  (message.flags & EPHEMERAL) !== 0 ||
  (ignoreBots && message.author?.bot === true) ||
  (ignoredUsers.size > 0 && message.author?.id !== undefined && ignoredUsers.has(message.author.id)) ||
  (ignoredChannels.size > 0 && ignoredChannels.has(message.channel_id)) ||
  (ignoredGuilds.size > 0 && message.guild_id !== undefined && ignoredGuilds.has(message.guild_id));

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

const remember = (message: Phoenix.GatewayMessage) => {
  let entry = seen.get(message.id);
  if (!entry) {
    entry = { content: message.content, attachments: [], changes: [] };
    seen.set(message.id, entry);
    if (seen.size > limit) seen.delete(seen.keys().next().value!);
  }
  entry.content = message.content;
  entry.attachments = message.attachments ?? entry.attachments;
  if (isDesktop) {
    entry.message = pickSnapshot(message as unknown as Record<string, unknown>, entry.message);
  }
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
    if (!keepEdits || !entry?.changes.length) return null;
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
    const at = seen.get(messageId)?.deletedAt;
    return at === undefined ? null : { text: `Deleted · ${clock(at)}`, color: RED, tint: RED };
  },
});

// Hydrate seen messages from channel history fetches on desktop so edits and
// deletes of messages sent before startup are also captured cleanly.
if (isDesktop) {
  phoenix.discord.onResponse(
    { method: "GET", pathPrefix: "/channels/", pathSuffix: "/messages" },
    (res) => {
      if (res.status < 200 || res.status >= 300) return;
      const list = res.json<unknown>();
      if (!Array.isArray(list)) return;
      for (const item of list) {
        const msg = item as Phoenix.GatewayMessage;
        if (!msg?.id || typeof msg.content !== "string" || ignored(msg)) continue;
        if (!seen.has(msg.id)) remember(msg);
      }
    },
  );
}

phoenix.hook(gateway.messageCreate, {
  before(message) {
    if (!message.id || typeof message.content !== "string" || ignored(message)) return unchanged;
    // A create whose nonce names an existing message replaces that message in
    // place, which would erase it without a delete event.
    const nonce = message.nonce === undefined ? undefined : String(message.nonce);
    let mutated = false;
    if (nonce && nonce !== message.id && seen.has(nonce)) {
      delete message.nonce;
      mutated = true;
    }
    remember(message);
    if (!mutated) return unchanged;
  },
});

phoenix.hook(gateway.messageUpdate, {
  before(message) {
    // Embed-only updates carry no content.
    if (!message.id || !message.channel_id) return unchanged;
    if (typeof message.content !== "string") {
      if (isDesktop) {
        const prev = seen.get(message.id);
        if (prev?.message) {
          prev.message = pickSnapshot(message as unknown as Record<string, unknown>, prev.message);
        }
      }
      return unchanged;
    }
    if (ignored(message)) return unchanged;
    const old = seen.get(message.id);
    const at = message.edited_timestamp ? Date.parse(message.edited_timestamp) : Date.now();
    const removed = old?.attachments.filter(
      (attachment) => !message.attachments?.some((kept) => kept.id === attachment.id),
    ) ?? [];
    const changes = old?.changes ?? [];
    if (old && old.content !== message.content) changes.push({ text: old.content, removed: false, at });
    let mutated = false;
    if (removed.length && keepAttachments) {
      message.attachments = [...(message.attachments ?? []), ...removed];
      changes.push({ text: removed.map((attachment) => attachment.filename).join(", "), removed: true, at });
      mutated = true;
    }
    remember(message).changes = changes;
    if (old) history.update?.(message.id);
    if (!mutated) return unchanged;
  },
});

// Keep deleted messages marked. On desktop, also handle messages loaded from
// local cache before startup (absent from `seen`) as long as their channel and
// server aren't ignored, and trigger a content-free MESSAGE_UPDATE so GPUI
// repaints the row immediately with its native accessory.
const markDeleted = (id: string, channelId?: string, guildId?: string) => {
  let entry = seen.get(id);
  if (!entry) {
    if (!isDesktop) return false;
    if (
      (channelId && ignoredChannels.size > 0 && ignoredChannels.has(channelId)) ||
      (guildId && ignoredGuilds.size > 0 && ignoredGuilds.has(guildId))
    ) {
      return false;
    }
    entry = { content: "", attachments: [], changes: [] };
    seen.set(id, entry);
    if (seen.size > limit) seen.delete(seen.keys().next().value!);
  }
  if (entry.deletedAt === undefined) {
    entry.deletedAt = Date.now();
    deleted.update?.(id);
    if (entry.changes.length) history.update?.(id);
  }
  if (isDesktop && channelId && !entry.repainted) {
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
if (isDesktop) {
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
}

phoenix.hook(gateway.messageDeleteBulk, {
  before(bulk) {
    if (!keepDeleted) return unchanged;
    const kept = bulk.ids.filter((id) => !markDeleted(id, bulk.channel_id, bulk.guild_id));
    if (kept.length === bulk.ids.length) return unchanged;
    bulk.ids = kept;
    if (!bulk.ids.length) return false;
  },
});
