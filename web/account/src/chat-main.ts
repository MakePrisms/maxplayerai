/**
 * Entry for account.maxplayer.ai/chat (spec §5). The same key store as the account page; this page
 * never talks to the signup service.
 */
import type { WindowNostr } from "nostr-tools/nip07";
import { ChatPage } from "./chat.ts";
import { INVITE_PUBKEY_OVERRIDE, RELAY_URL } from "./config.ts";

const root = document.getElementById("app");
if (root) {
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
  });
  window.addEventListener("hashchange", () => {
    const team = location.hash.replace(/^#/, "");
    if (team) page.open(team.toLowerCase());
  });
  void page.start();
}
