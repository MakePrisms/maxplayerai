// The build injects only static files and their digests. No runtime cache writes.
const shell = __CHAT_SHELL__;
const prefix = "maxplayer-chat-shell-";
const name = prefix + shell.version;
const urls = new Set(Object.keys(shell.files).map(path => new URL(path, self.location.origin).href));

self.addEventListener("install", event => {
  // Atomic, and fail closed if a deploy switches halfway through installation.
  event.waitUntil(caches.open(name).then(cache => cache.addAll(
    Object.entries(shell.files).map(([path, integrity]) =>
      new Request(path, { integrity, cache: "reload", credentials: "omit", redirect: "error" }))
  )));
});

self.addEventListener("activate", event => {
  event.waitUntil(caches.keys().then(keys => Promise.all(
    keys.filter(key => key.startsWith(prefix) && key !== name).map(key => caches.delete(key))
  )));
});

self.addEventListener("message", event => {
  if (event.data === "activate") event.waitUntil(self.skipWaiting());
});

self.addEventListener("fetch", event => {
  const request = event.request;
  if (request.method !== "GET" || !urls.has(request.url) ||
      request.headers.has("authorization") || request.headers.has("range")) return;
  // Serve the HTML and its stamped assets together until the next version activates.
  event.respondWith(caches.open(name).then(cache => cache.match(request))
    .catch(() => undefined).then(hit => hit ?? fetch(request)));
});
