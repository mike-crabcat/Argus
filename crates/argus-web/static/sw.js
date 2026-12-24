// Argus service worker: shows push notifications and opens the viewer at
// what a tapped one said. The only thing kept is the list of notifications
// shown lately (see shown.js), for iPhones, which don't always say when
// one is tapped.
importScripts("/shown.js");

self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (e) => e.waitUntil(self.clients.claim()));

self.addEventListener("push", (e) => {
  let d = {};
  try {
    d = e.data ? e.data.json() : {};
  } catch (_) {
    d = { body: e.data ? e.data.text() : "" };
  }
  e.waitUntil(
    (async () => {
      // Never let the list hold up or lose the notification itself.
      if (d.id) await argusShown.add({ id: d.id, tag: d.tag || "", at: Date.now() }).catch(() => {});
      await self.registration.showNotification(d.title || "Argus", {
        body: d.body || "",
        tag: d.tag || undefined,
        data: { url: d.url || "/", id: d.id || "" },
        icon: "/icons/icon-192.png",
        badge: "/icons/badge-96.png",
      });
    })(),
  );
});

self.addEventListener("notificationclose", (e) => {
  const id = e.notification.data && e.notification.data.id;
  if (id) e.waitUntil(argusShown.remove([id]).catch(() => {}));
});

self.addEventListener("notificationclick", (e) => {
  e.notification.close();
  const d = e.notification.data || {};
  const url = new URL(d.url || "/", self.location.origin).href;
  e.waitUntil(
    (async () => {
      if (d.id) await argusShown.remove([d.id]).catch(() => {});
      const windows = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
      for (const w of windows) {
        // Already open: tell it what to show, without reloading it.
        try {
          if (d.id) w.postMessage({ argusOpen: d.id });
          else await w.navigate(url);
          return await w.focus();
        } catch (_) {
          // A window that can't be used: try the next, or open one.
        }
      }
      return self.clients.openWindow(url);
    })(),
  );
});
