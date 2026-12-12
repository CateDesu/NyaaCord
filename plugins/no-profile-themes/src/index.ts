// @description Strips profile themes, effects, avatar decorations, and name styles
// @version 0.2.2
// @author amaanq
// @permissions gateway discord

const { gateway, unchanged } = phoenix;

let keepOwn = true;
const settings = phoenix.settings.define({
  keepOwn: {
    type: "switch",
    title: "Keep my own",
    description: "Leave your own profile theming in place",
    default: true,
    onChange(value) {
      keepOwn = value;
    },
  },
});
keepOwn = settings.keepOwn;

const THEMING = [
  "avatar_decoration_data",
  "collectibles",
  "display_name_styles",
  "theme_colors",
  "profile_effect",
];
const THEMING_SET = new Set(THEMING);

let self: string | undefined;
let accountRevision = 0;
let nextRead = 0;
let sawReadyUser = false;

type Node = Record<string, unknown>;

// A profile keeps its `theme_colors` in `user_profile`, beside the `user` that
// owns it, so nodes without an owner take their parent's.
const strip = (value: unknown, parent?: unknown): boolean => {
  if (Array.isArray(value)) {
    let changed = false;
    for (const item of value) {
      if (strip(item, parent)) changed = true;
    }
    return changed;
  }
  if (typeof value !== "object" || value === null) return false;
  const node = value as Node;
  const owner = (node.user as Node | undefined)?.id ?? (node.author as Node | undefined)?.id ??
    node.user_id ?? node.id ?? parent;
  const keep = keepOwn && self !== undefined && owner === self;
  let changed = false;
  for (const key in node) {
    if (!keep && THEMING_SET.has(key)) {
      delete node[key];
      changed = true;
    } else if (strip(node[key], owner)) {
      changed = true;
    }
  }
  return changed;
};

const readSelf = () => {
  const revision = ++accountRevision;
  nextRead = Date.now() + 30_000;
  return phoenix.discord.me()
    .then((user) => {
      if (accountRevision === revision && user?.id) self = user.id;
    })
    .catch((err) => phoenix.log.warn(`reading the account: ${err}`));
};
const observeSelf = (id: string | undefined) => {
  if (id) {
    ++accountRevision;
    self = id;
  }
};
readSelf();
if (gateway.ready) phoenix.on(gateway.ready, (ready) => {
  sawReadyUser = Boolean(ready?.user?.id);
  observeSelf(ready?.user?.id);
});
if (gateway.userUpdate) phoenix.on(gateway.userUpdate, (user) => observeSelf(user?.id));
if (gateway.readySupplemental) phoenix.hook(gateway.readySupplemental, {
  before(payload) {
    // Some clients apply READY outside the hook registry.
    if (!sawReadyUser) {
      ++accountRevision;
      self = undefined;
    }
    sawReadyUser = false;
    if ((keepOwn && !self) || !strip(payload)) return unchanged;
  },
  after() {
    if (!self) void readSelf();
  },
});

const awaitingAccount = () => {
  if (!keepOwn || self) return false;
  if (Date.now() >= nextRead) void readSelf();
  return true;
};

const events = [
  gateway.initialGuild,
  gateway.guildCreate,
  gateway.messageCreate,
  gateway.messageUpdate,
  gateway.guildMemberAdd,
  gateway.guildMemberUpdate,
  gateway.guildMembersChunk,
  gateway.guildMemberListUpdate,
  gateway.presenceUpdate,
  gateway.presencesReplace,
  gateway.threadMembersUpdate,
  gateway.channelCreate,
  gateway.relationshipAdd,
  gateway.relationshipUpdate,
];
for (const sig of events) {
  if (sig) {
    phoenix.hook(sig, {
      before: (payload) => {
        if (awaitingAccount() || !strip(payload)) return unchanged;
      },
    });
  }
}

// Desktop fetches profiles and message history over HTTP, past the gateway.
const fromResponse = (res: Phoenix.InterceptedResponse) => {
  if (awaitingAccount()) return;
  if (res.status < 200 || res.status >= 300 || !THEMING.some((key) => res.body.includes(key))) return;
  const body = res.json();
  if (body === null || !strip(body)) return;
  return { body: JSON.stringify(body) };
};
phoenix.discord.onResponse({ method: "GET", pathPrefix: "/users/", pathSuffix: "/profile" }, fromResponse);
phoenix.discord.onResponse({ method: "GET", pathPrefix: "/channels/", pathSuffix: "/messages" }, fromResponse);
