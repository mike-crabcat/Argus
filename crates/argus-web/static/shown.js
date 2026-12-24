// The notifications shown on this device lately: {id, tag, at} newest
// last, kept in the Cache API because the service worker and the page can
// both reach it.
//
// Why: when a Home Screen app is already running, iOS brings it to the
// front on a tap without telling it (or the service worker) which
// notification was tapped. But a tapped one leaves Notification Center, so
// one we showed that is no longer there was tapped (or swiped away).
self.argusShown = (() => {
  const CACHE = "argus-shown";
  const KEY = "/argus-shown.json";
  const KEEP = 20;
  // One change at a time within a page or worker.
  let queue = Promise.resolve();

  async function read() {
    const r = await (await caches.open(CACHE)).match(KEY);
    return r ? r.json() : [];
  }
  function change(f) {
    const next = queue.then(async () => {
      const list = f(await read()).slice(-KEEP);
      await (await caches.open(CACHE)).put(KEY, new Response(JSON.stringify(list)));
    });
    queue = next.catch(() => {});
    return next;
  }

  return {
    read,
    // A newer one with the same tag replaces the older on screen.
    add: (n) => change((l) => [...l.filter((x) => !n.tag || x.tag !== n.tag), n]),
    remove: (ids) => change((l) => l.filter((x) => !ids.includes(x.id))),
    // Which of `list` was tapped: the newest, shown since `since`, that is
    // no longer among `present` (the ids still in Notification Center).
    tapped(list, present, since) {
      const gone = list.filter((x) => x.at >= since && !present.includes(x.id));
      return gone.length ? gone[gone.length - 1].id : "";
    },
  };
})();
