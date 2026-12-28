import { retryPushCleanup } from "./store.ts";
/**
 * Entry for app.maxplayer.ai/chat (spec §5). The same key store as the account page; first-team setup
 * uses the signup service and the browser signer.
 */
import type { WindowNostr } from "nostr-tools/nip07";
import { ChatPush } from "./chat-push.ts";
import { WEB_CHAT_PUSH } from "./config.ts";
import { ChatPage } from "./chat.ts";
import { INVITE_PUBKEY_OVERRIDE, RELAY_URL } from "./config.ts";
import { browserMedia } from "./media-browser.ts";
import { installControls, registerChatWorker } from "./pwa.ts";
import { wireMenu } from "./menu.ts";

wireMenu();
retryPushCleanup();

const root = document.getElementById("app");
if (root) {
  const standalone = matchMedia("(display-mode: standalone)").matches || (navigator as Navigator & { standalone?: boolean }).standalone === true;
  void registerChatWorker(window, standalone).catch(() => { /* Online chat still works without a worker. */ });
  const page = new ChatPage({
    doc: document,
    standalone,
    push: WEB_CHAT_PUSH ? ctx => new ChatPush(ctx) : undefined,
    install: standalone ? undefined : installControls(window),
    root,
    location,
    history,
    session: sessionStorage,
    local: localStorage,
    idb: indexedDB,
    fetch: (u, i) => fetch(u, i),
    socket: (u) => new WebSocket(u) as never,
    nostr: () => (window as unknown as { nostr?: WindowNostr }).nostr,
    timers: { setTimeout: (f, ms) => setTimeout(f, ms), clearTimeout: (t) => clearTimeout(t as number) },
    sleep: (ms) => new Promise((r) => setTimeout(r, ms)),
    confirm: (q) => window.confirm(q),
    navigate: (path) => location.assign(path),
    now: () => Date.now(),
    relayUrl: RELAY_URL,
    inviteKey: INVITE_PUBKEY_OVERRIDE ?? undefined,
    media: browserMedia(window),
  });
  window.addEventListener("hashchange", () => page.openHash());
  void page.start();
}
