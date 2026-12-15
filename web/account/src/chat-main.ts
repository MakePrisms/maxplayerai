/**
 * Entry for account.maxplayer.ai/chat (spec §5). The same key store as the account page; first-team setup
 * uses the signup service and the browser signer.
 */
import type { WindowNostr } from "nostr-tools/nip07";
import { ChatPage } from "./chat.ts";
import { INVITE_PUBKEY_OVERRIDE, RELAY_URL } from "./config.ts";
import { browserMedia } from "./media-browser.ts";
import { wireMenu } from "./menu.ts";

wireMenu();

const root = document.getElementById("app");
if (root) {
  // iOS Safari shrinks only the visual viewport when its keyboard opens.
  // Leave pinch zoom alone and never constrain the account/error screens.
  const viewport = window.visualViewport;
  if (viewport) {
    const fit = () => {
      if (viewport.scale !== 1) return;
      root.style.setProperty("--chat-height", viewport.height + "px");
      root.style.setProperty("--chat-offset", viewport.offsetTop + "px");
    };
    fit();
    viewport.addEventListener("resize", fit);
    viewport.addEventListener("scroll", fit);
  }
  const page = new ChatPage({
    doc: document,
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
