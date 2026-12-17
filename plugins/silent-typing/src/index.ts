// @description Prevents Discord from sending typing indicators
// @version 2.3.0
// @author mantikafasi
// @permissions discord-write messages

const KEY = "enabled";
const ACTIVE_TINT = 0xff5865f2;
const KEYBOARD = `<path fill-rule="evenodd" d="M3 6h7a10 10 0 0 0 12 6v7a2 2 0 0 1-2 2H3a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2Z
  M4 9h2v2H4z M8 9h2v2H8z
  M4 13h2v2H4z M8 13h2v2H8z M12 13h2v2h-2z M16 13h3v2h-3z
  M6 17h11v2H6z"/>`;
const OPEN_EYE = `<path d="M12 6Q17.5-1.5 23 6Q17.5 13.5 12 6Z"/>
  <circle cx="17.5" cy="6" r="1.8" fill="black" stroke="none"/>`;
const CLOSED_EYE = `<path d="M12 5Q17.5 10.5 23 5M14 6.6l-1 1.5M17.5 7.8v1.7M13.5 1.5l8.5 8.5"/>`;

function keyboardIcon(on: boolean): string {
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" width="24" height="24">
    ${KEYBOARD}
    <g fill="none" stroke="black" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
      ${on ? OPEN_EYE : CLOSED_EYE}
    </g>
  </svg>`;
}

const stored = phoenix.storage.get<boolean>(KEY);
let enabled = typeof stored === "boolean" ? stored : true;

let stopTyping: Phoenix.Remover | null = null;
let stopRequest: Phoenix.Remover | null = null;
let button: Phoenix.ButtonRemover | null = null;

function buttonOptions(on: boolean) {
  return {
    icon: keyboardIcon(on),
    label: on ? "Silent Typing: On" : "Silent Typing: Off",
    tooltip: on
      ? "Silent Typing is on. Click to show when you type."
      : "Silent Typing is off. Click to hide when you type.",
  };
}

function syncHooks(on: boolean) {
  if (on) {
    if (!stopTyping) {
      stopTyping = phoenix.messages?.suppressTyping?.() ?? null;
    }
    if (!stopRequest) {
      stopRequest = phoenix.discord.onRequest(
        { method: "POST", pathPrefix: "/channels/", pathSuffix: "/typing" },
        () => false,
      );
    }
  } else {
    stopTyping?.();
    stopTyping = null;
    stopRequest?.();
    stopRequest = null;
  }
}

function apply(next: boolean, syncSetting: boolean) {
  enabled = next;
  phoenix.storage.set(KEY, enabled);
  if (syncSetting) {
    settings.enabled = enabled;
  }
  syncHooks(enabled);
  button?.update({
    ...buttonOptions(enabled),
    tint: enabled ? ACTIVE_TINT : null,
  });
}

const settings = phoenix.settings.define({
  enabled: {
    type: "switch",
    title: "Silent typing",
    description: "Hide local typing dots and block outgoing typing requests",
    default: enabled,
    onChange(value) {
      apply(value, false);
    },
  },
});

enabled = settings.enabled;
if (stored !== enabled) {
  phoenix.storage.set(KEY, enabled);
}
syncHooks(enabled);

button = phoenix.ui.addComposerButton({
  ...buttonOptions(enabled),
  tint: enabled ? ACTIVE_TINT : undefined,
  onPress() {
    apply(!enabled, true);
  },
});

phoenix.onUnload(() => {
  button?.();
  button = null;
  syncHooks(false);
});
