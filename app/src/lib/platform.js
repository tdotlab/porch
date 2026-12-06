// The few places where the desktop/phone app and a plain browser differ.

export const isTauri = "__TAURI_INTERNALS__" in window;

const ALLOWED_EXTERNAL_PROTOCOLS = new Set(["http:", "https:", "mailto:"]);

export async function openExternal(url) {
  let parsed;
  try {
    parsed = new URL(url);
  } catch {
    return;
  }
  if (!ALLOWED_EXTERNAL_PROTOCOLS.has(parsed.protocol)) return;
  if (isTauri) {
    const { openUrl } = await import("@tauri-apps/plugin-opener");
    await openUrl(parsed.toString());
  } else {
    window.open(parsed.toString(), "_blank", "noopener,noreferrer");
  }
}

let permission = null;

async function canNotify() {
  if (isTauri) {
    const n = await import("@tauri-apps/plugin-notification");
    if (await n.isPermissionGranted()) return true;
    return (await n.requestPermission()) === "granted";
  }
  if (!("Notification" in window)) return false;
  if (Notification.permission === "granted") return true;
  if (Notification.permission === "denied") return false;
  return (await Notification.requestPermission()) === "granted";
}

/** Ask once, early, from a user gesture (browsers require that). */
export function primeNotifications() {
  permission ??= canNotify().catch(() => false);
}

export async function notify(title, body) {
  permission ??= canNotify().catch(() => false);
  if (!(await permission)) return;
  if (isTauri) {
    const n = await import("@tauri-apps/plugin-notification");
    n.sendNotification({ title, body });
  } else {
    new Notification(title, { body, silent: false });
  }
}

export function appIsVisible() {
  return document.visibilityState === "visible" && document.hasFocus();
}
