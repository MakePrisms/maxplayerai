import { pushState, readPushState } from "../src/store.ts";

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

// A share is not a cache entry. Keep it in memory only until the redirected
// chat claims its random fragment, or until the launch times out.
const shares = new Map();
async function receiveShare(request, done) {
  const redirect = id => Response.redirect(new URL("/chat#share=" + id, self.location.origin), 303);
  try {
    const data = await request.formData();
    const files = data.getAll("images");
    if (files.length && files.length <= 4 && shares.size < 4 &&
        files.every(f => f instanceof File && f.type.startsWith("image/") && f.size <= 50 * 1024 * 1024)) {
      const id = crypto.randomUUID();
      const release = () => {
        clearTimeout(timer);
        shares.delete(id);
        done();
      };
      const timer = setTimeout(release, 60000);
      shares.set(id, { files, release });
      return redirect(id);
    }
  } catch { /* A malformed share must not fall through to the network. */ }
  done();
  return redirect("failed");
}

self.addEventListener("message", event => {
  if (event.data === "activate") event.waitUntil(self.skipWaiting());
  if (event.data === "chat-push-client") event.ports[0]?.postMessage(event.source?.id);
  if (event.data?.type !== "take-share" || !event.ports[0] || !event.source || !chatClient(event.source)) return;
  const share = shares.get(event.data.id);
  event.ports[0].postMessage(share?.files ?? []);
  share?.release();
});

self.addEventListener("fetch", event => {
  const request = event.request;
  if (request.method === "POST" && request.url === self.location.origin + "/chat/share") {
    let done;
    event.waitUntil(new Promise(resolve => { done = resolve; }));
    event.respondWith(receiveShare(request, done));
    return;
  }
  if (request.method !== "GET" || !urls.has(request.url) ||
      request.headers.has("authorization") || request.headers.has("range")) return;
  // Serve the HTML and its stamped assets together until the next version activates.
  event.respondWith(caches.open(name).then(cache => cache.match(request))
    .catch(() => undefined).then(hit => hit ?? fetch(request)));
});

const uuid = value => typeof value === "string" && /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(value);
const hex = value => typeof value === "string" && /^[a-f0-9]{64}$/.test(value);
const messages = new Map([
  ["mention", "You were mentioned"],
  ["reply", "Someone replied to you"],
  ["message", "New message"],
]);

function chatClient(client) {
  const url = new URL(client.url);
  return url.origin === self.location.origin && url.pathname === "/chat";
}

const title = "Maxplayer";

function previewCopy(preview, reason) {
  const safe = (value, max) => typeof value === "string" && value.length <= max &&
    !/[\p{Cc}\p{Zl}\p{Zp}\u061c\u200b\u200e\u200f\u202a-\u202e\u2066-\u2069\ufeff]/u.test(value);
  if (!safe(preview?.team, 97) || !preview.team.trim() ||
      !safe(preview.sender, 65) || !preview.sender.trim() || !safe(preview.text, 241)) return;
  const context = reason === "mention" ? " · Mention" : reason === "reply" ? " · Reply" : "";
  return {
    title: preview.team + context,
    body: preview.sender + ": " + (preview.text.trim() || messages.get(reason)),
  };
}

function neutral() {
  return self.registration.showNotification(title, { body: "Open Maxplayer", tag: "chat", renotify: false });
}

async function setupConfirmed(installation, generation) {
  // Show one banner only. The page installs active only after signed /confirm.
  let timer;
  const check = async () => {
    for (let attempt = 0; attempt < 8; attempt++) {
      await new Promise(resolve => setTimeout(resolve, 200));
      const state = await readPushState(indexedDB);
      if (state?.active?.generation === generation) return true;
      if (state?.pending?.installation !== installation) return false;
    }
    return false;
  };
  try {
    return await Promise.race([check(), new Promise(resolve => {
      timer = setTimeout(() => resolve(false), 2000);
    })]);
  } finally { clearTimeout(timer); }
}

async function display(data) {
  if (data?.v !== 1 || !uuid(data.generation)) return neutral();
  const { generation, team, event, reason, installation, challenge } = data;
  if (reason === "confirm" && uuid(installation) && typeof challenge === "string" && challenge.length && challenge.length <= 256) {
    // Commit before touching the window: it can be suspended or absent from
    // clients.get() even when the push itself reached the installed app.
    const id = await pushState(indexedDB, s => {
      const p = s.pending;
      if (!p || p.installation !== installation || p.expires <= Date.now()) return;
      p.proof = { generation, challenge };
      return p.client;
    });
    if (!id) return neutral();
    // Deliver the proof first. Never hold the required visible notification
    // open for a slow signer, a suspended page or a stalled client lookup.
    const notifyClient = async () => {
      const client = await self.clients.get(id);
      if (client && chatClient(client)) client.postMessage({ type: "chat-confirm", installation, generation, challenge });
    };
    void notifyClient().catch(() => {}); // pending proof remains available
    const enabled = await setupConfirmed(installation, generation);
    await self.registration.showNotification(title, {
      body: enabled ? "Notifications now enabled!" : "Finish setup in the app.",
      tag: "chat-confirm", renotify: false,
    });
    return;
  }
  const state = await pushState(indexedDB, s => s);
  if (state.active?.generation !== generation) return neutral();
  if (reason === "test") return self.registration.showNotification(title, {
    body: "Test notification", tag: "chat-test", renotify: false,
  });
  if (!messages.has(reason) || !uuid(team) || !hex(event)) return neutral();
  const hash = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(generation + ":" + team));
  const tag = Array.from(new Uint8Array(hash), x => x.toString(16).padStart(2, "0")).join("");
  const preview = state.active.previewSetting?.enabled === true && previewCopy(data.preview, reason);
  return self.registration.showNotification(preview?.title ?? title, {
    body: preview?.body ?? messages.get(reason), tag, renotify: false, data: { generation, team, event },
  });
}

self.addEventListener("push", event => {
  event.waitUntil(Promise.resolve().then(() => display(event.data?.json())).catch(neutral));
});

async function navigate(data, tag) {
  const url = new URL("/chat", self.location.origin);
  const clients = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
  const client = clients.filter(chatClient).sort((a, b) => Number(b.focused) - Number(a.focused))[0];
  if (tag === "chat-confirm" && client) {
    // Opening a second page loses the in-flight registration's listener.
    try { await client.focus(); } catch { /* Already visible on some platforms. */ }
    return;
  }
  if (uuid(data?.generation) && uuid(data.team) && hex(data.event)) {
    const { generation, team, event } = data;
    const valid = await pushState(indexedDB, s => {
      if (s.active?.generation !== generation) return false;
      s.target = { generation, team, event, expires: Date.now() + 60000 };
      return true;
    }).catch(() => false);
    if (valid) {
      if (client) {
        try {
          await client.focus();
          client.postMessage({ type: "chat-navigate", generation, team });
          return;
        } catch { /* The tab closed between matchAll and focus. */ }
      }
      url.hash = team;
    }
  }
  await self.clients.openWindow(url.href);
}

self.addEventListener("notificationclick", event => {
  event.notification.close();
  event.waitUntil(navigate(event.notification.data, event.notification.tag));
});
