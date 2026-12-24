// Web Push for the Argus viewer (called from the wasm app as
// window.argusPush). Subscriptions are sent with the viewer's token, so
// each phone's are its own.
function b64ToBytes(s) {
  const pad = "=".repeat((4 - (s.length % 4)) % 4);
  const raw = atob((s + pad).replace(/-/g, "+").replace(/_/g, "/"));
  return Uint8Array.from(raw, (c) => c.charCodeAt(0));
}

const isIos = () => /iphone|ipad|ipod/i.test(navigator.userAgent) ||
  (navigator.platform === "MacIntel" && navigator.maxTouchPoints > 1);
const standalone = () => window.matchMedia("(display-mode: standalone)").matches || navigator.standalone === true;

async function registration() {
  return navigator.serviceWorker.register("/sw.js", { scope: "/" }).then(() => navigator.serviceWorker.ready);
}

// Which notification to show in full: the app takes it with takeOpened().
let opened = "";
if ("serviceWorker" in navigator) {
  navigator.serviceWorker.addEventListener("message", (e) => {
    if (e.data && e.data.argusOpen) opened = e.data.argusOpen;
  });
}

// iOS doesn't say which notification brought a running app to the front,
// so work it out (see shown.js). Older ones are left alone: the app was
// probably just opened.
const TAP_WITHIN_MS = 60 * 60 * 1000;
async function findTapped() {
  const reg = await navigator.serviceWorker.getRegistration("/");
  if (!reg || document.visibilityState !== "visible") return;
  const present = (await reg.getNotifications()).map((n) => (n.data && n.data.id) || "");
  const list = await argusShown.read();
  const id = argusShown.tapped(list, present, Date.now() - TAP_WITHIN_MS);
  if (!id) return;
  // Everything gone from Notification Center has now been dealt with.
  await argusShown.remove(list.filter((x) => !present.includes(x.id)).map((x) => x.id));
  opened = id;
}
if (isIos() && standalone() && "serviceWorker" in navigator) {
  const look = () => {
    // iOS may take a moment to remove the tapped one.
    for (const ms of [0, 400, 1500]) setTimeout(() => findTapped().catch(() => {}), ms);
  };
  document.addEventListener("visibilitychange", look);
  look();
}

window.argusPush = {
  takeOpened() {
    const id = opened;
    opened = "";
    return id;
  },
  // The app shows this one already.
  seen(id) {
    argusShown.remove([id]).catch(() => {});
  },
  // "unsupported", "ios-needs-home-screen", "denied", "off" or "on".
  async state() {
    if (!("serviceWorker" in navigator) || !("PushManager" in window) || !("Notification" in window)) {
      return isIos() && !standalone() ? "ios-needs-home-screen" : "unsupported";
    }
    if (Notification.permission === "denied") return "denied";
    const reg = await navigator.serviceWorker.getRegistration("/");
    const sub = reg && (await reg.pushManager.getSubscription());
    return sub ? "on" : "off";
  },
  async enable(token) {
    if (isIos() && !standalone()) return "ios-needs-home-screen";
    const perm = await Notification.requestPermission();
    if (perm !== "granted") return "denied";
    const auth = token ? { Authorization: "Bearer " + token } : {};
    const key = (await (await fetch("/api/push/key", { headers: auth })).json()).public_key;
    const reg = await registration();
    let sub = await reg.pushManager.getSubscription();
    if (!sub) sub = await reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: b64ToBytes(key) });
    const r = await fetch("/api/push/subscribe", {
      method: "POST",
      headers: { ...auth, "Content-Type": "application/json" },
      body: JSON.stringify(sub.toJSON()),
    });
    if (!r.ok) throw new Error("subscribe: HTTP " + r.status);
    return "on";
  },
  async disable(token) {
    const reg = await navigator.serviceWorker.getRegistration("/");
    const sub = reg && (await reg.pushManager.getSubscription());
    if (sub) {
      await fetch("/api/push/subscribe", {
        method: "DELETE",
        headers: { Authorization: "Bearer " + token, "Content-Type": "application/json" },
        body: JSON.stringify({ endpoint: sub.endpoint }),
      });
      await sub.unsubscribe();
    }
    return "off";
  },
  async test(token) {
    const r = await fetch("/api/push/test", { method: "POST", headers: { Authorization: "Bearer " + token } });
    return r.ok ? "sent" : "failed";
  },
};
