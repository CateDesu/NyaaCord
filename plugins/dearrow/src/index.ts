// @description Replaces YouTube titles and thumbnails in embeds using DeArrow
// @version 0.2.2
// @author amaanq
// @permissions gateway discord-write http

const { gateway } = phoenix;

let replaceTitles = true;
let replaceThumbnails = true;

const settings = phoenix.settings.define({
  titles: {
    type: "switch",
    title: "Replace titles",
    description: "Use crowdsourced titles from DeArrow",
    default: true,
    onChange(value) {
      replaceTitles = value;
    },
  },
  thumbnails: {
    type: "switch",
    title: "Replace thumbnails",
    description: "Use crowdsourced thumbnails from DeArrow",
    default: true,
    onChange(value) {
      replaceThumbnails = value;
    },
  },
});

replaceTitles = settings.titles;
replaceThumbnails = settings.thumbnails;

interface Branding {
  titles: { title: string; original: boolean; votes: number; locked: boolean }[];
  thumbnails: { timestamp: number | null; original: boolean; votes: number; locked: boolean }[];
}

interface Replacement {
  title?: string;
  thumbnail?: string;
}

interface EmbedTarget {
  embed: Phoenix.Embed;
  id: string;
}

const MAX_CACHE = 512;
const YOUTUBE_URL_RE = /(?:youtube\.com\/(?:watch\?(?:.*&)?v=|shorts\/)|youtu\.be\/)([\w-]{11})/i;
const resolved = new Map<string, Replacement>();
const inFlight = new Map<string, Promise<Replacement>>();

const videoId = (url: string | undefined) => url?.match(YOUTUBE_URL_RE)?.[1];

const trusted = (entry: { original: boolean; votes: number; locked: boolean }) =>
  !entry.original && (entry.votes >= 0 || entry.locked);

const remember = (id: string, value: Replacement) => {
  if (resolved.size >= MAX_CACHE && !resolved.has(id)) {
    const oldest = resolved.keys().next().value;
    if (oldest !== undefined) resolved.delete(oldest);
  }
  resolved.set(id, value);
};

const lookup = (id: string): Promise<Replacement> => {
  const cached = resolved.get(id);
  if (cached !== undefined) return Promise.resolve(cached);
  const existing = inFlight.get(id);
  if (existing !== undefined) return existing;
  const pending = phoenix
    .fetch(`https://sponsor.ajay.app/api/branding?videoID=${id}`)
    .then((response) => {
      if (!response.ok) {
        if (response.status === 404) remember(id, {});
        return {};
      }
      const branding = response.json<Branding>();
      const title = branding.titles?.find(trusted)?.title.replace(/(^|\s)>(\S)/g, "$1$2");
      const thumbnail = branding.thumbnails?.find(trusted);
      const value: Replacement = {
        title,
        thumbnail:
          thumbnail?.timestamp == null
            ? undefined
            : `https://dearrow-thumb.ajay.app/api/v1/getThumbnail?videoID=${id}&time=${thumbnail.timestamp}`,
      };
      remember(id, value);
      return value;
    })
    .catch((err) => {
      phoenix.log.warn(`dearrow ${id}: ${err}`);
      return {};
    })
    .finally(() => {
      inFlight.delete(id);
    });
  inFlight.set(id, pending);
  return pending;
};

const collectTargets = (embeds: Phoenix.Embed[] | undefined, out: EmbedTarget[]) => {
  if (!embeds?.length) return;
  for (const embed of embeds) {
    const id = videoId(embed?.url);
    if (id) out.push({ embed, id });
  }
};

const applyTargets = (targets: EmbedTarget[], entries: ReadonlyMap<string, Replacement>) => {
  let changed = false;
  for (const { embed, id } of targets) {
    const entry = entries.get(id);
    if (!entry) continue;
    const { title, thumbnail } = entry;
    if (title && replaceTitles && embed.title !== title) {
      embed.title = title;
      changed = true;
    }
    if (thumbnail && replaceThumbnails && embed.thumbnail && embed.thumbnail.url !== thumbnail) {
      embed.thumbnail = { ...embed.thumbnail, url: thumbnail, proxy_url: thumbnail };
      changed = true;
    }
  }
  return changed;
};

// Rewrites YouTube embeds in place and reports whether any changed.
const apply = async (embeds: Phoenix.Embed[] | undefined) => {
  if (!replaceTitles && !replaceThumbnails) return false;
  const targets: EmbedTarget[] = [];
  collectTargets(embeds, targets);
  if (!targets.length) return false;
  const missing = new Set<string>();
  const fetched = new Map<string, Replacement>();
  for (const { id } of targets) {
    const cached = resolved.get(id);
    if (cached !== undefined) fetched.set(id, cached);
    else missing.add(id);
  }
  if (missing.size) {
    await Promise.all(
      Array.from(missing, async (id) => {
        fetched.set(id, await lookup(id));
      }),
    );
  }
  return applyTargets(targets, fetched);
};

const pendingEmbeds = new Map<string, Phoenix.Embed[]>();

const rebrand = (message: Phoenix.GatewayMessage) => {
  if (!message?.id || !message.channel_id) return;
  const embeds = message.embeds;
  if (embeds === undefined && message.content === undefined) return;
  pendingEmbeds.delete(message.id);
  if (!embeds?.length || (!replaceTitles && !replaceThumbnails)) return;
  pendingEmbeds.set(message.id, embeds);
  void apply(embeds).then((changed) => {
    if (pendingEmbeds.get(message.id) !== embeds || !changed) return;
    phoenix.enqueue(gateway.messageUpdate, {
      id: message.id,
      channel_id: message.channel_id,
      ...(message.guild_id ? { guild_id: message.guild_id } : {}),
      embeds,
    });
  }).catch((err) => phoenix.log.warn(`dearrow: ${err}`)).finally(() => {
    if (pendingEmbeds.get(message.id) === embeds) pendingEmbeds.delete(message.id);
  });
};

phoenix.on(gateway.messageCreate, rebrand);
phoenix.on(gateway.messageUpdate, rebrand);
if (gateway.messageDelete) phoenix.on(gateway.messageDelete, ({ id }) => pendingEmbeds.delete(id));
if (gateway.messageDeleteBulk) phoenix.on(gateway.messageDeleteBulk, ({ ids }) => {
  for (const id of ids) pendingEmbeds.delete(id);
});

// Desktop loads message history over HTTP, past the gateway.
phoenix.discord.onResponse({ method: "GET", pathPrefix: "/channels/", pathSuffix: "/messages" }, (res) => {
  if (res.status !== 200 || (!replaceTitles && !replaceThumbnails) || !/youtu\.?be/i.test(res.body)) return;
  const messages = res.json<Phoenix.GatewayMessage[]>();
  if (!Array.isArray(messages)) return;
  const targets: EmbedTarget[] = [];
  for (const message of messages) {
    collectTargets(message?.embeds, targets);
  }
  if (!targets.length) return;
  const missing = new Set<string>();
  const fetched = new Map<string, Replacement>();
  for (const { id } of targets) {
    const cached = resolved.get(id);
    if (cached !== undefined) fetched.set(id, cached);
    else missing.add(id);
  }
  if (!missing.size) {
    return applyTargets(targets, fetched) ? { body: JSON.stringify(messages) } : undefined;
  }
  return Promise.all(
    Array.from(missing, async (id) => {
      fetched.set(id, await lookup(id));
    }),
  ).then(() => (applyTargets(targets, fetched) ? { body: JSON.stringify(messages) } : undefined));
});
