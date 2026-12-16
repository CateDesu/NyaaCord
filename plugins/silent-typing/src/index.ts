// @description Prevents Discord from sending typing indicators
// @version 2.2.1
// @author mantikafasi
// @permissions discord-write messages

const KEY = "enabled";
const ACTIVE_TINT = 0xff5865f2;
const ICON = "res://ic_mana_chat_eye";

const stored = phoenix.storage.get<boolean>(KEY);
let enabled = typeof stored === "boolean" ? stored : true;

let stopTyping: Phoenix.Remover | null = null;
let stopRequest: Phoenix.Remover | null = null;
let button: Phoenix.ButtonRemover | null = null;

function buttonLabel(on: boolean): string {
  return on ? "Silent Typing: On" : "Silent Typing: Off";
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
    icon: ICON,
    label: buttonLabel(enabled),
    tooltip: buttonLabel(enabled),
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
  placement: "start",
  icon: ICON,
  label: buttonLabel(enabled),
  tooltip: buttonLabel(enabled),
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
