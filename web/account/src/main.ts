/**
 * Entry for account.maxplayer.ai/. The invite fragment is taken (and removed from the address bar)
 * before anything else, so no request ever starts while the token is still in the URL.
 */
import type { WindowNostr } from "nostr-tools/nip07";
import { App } from "./app.ts";
import { LEGAL_VERSIONS_URL, REGISTRATION_URL, RELAY_URL } from "./config.ts";
import { takeJoinToken } from "./invite.ts";
import { wireMenu } from "./menu.ts";

// First statement: imported modules only define functions, so nothing has run before this.
const join = takeJoinToken(location, history);
wireMenu();

const root = document.getElementById("app");
if (root) {
  const app = new App(
    {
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
      copy: async (text) => {
        try {
          await navigator.clipboard.writeText(text);
          return true;
        } catch {
          return false;
        }
      },
      download: (name, text) => {
        const url = URL.createObjectURL(new Blob([text], { type: "text/plain" }));
        const a = document.createElement("a");
        a.href = url;
        a.download = name;
        document.body.appendChild(a);
        a.click();
        a.remove();
        setTimeout(() => URL.revokeObjectURL(url), 10_000);
      },
      storeCredential: async (id, password) => {
        // Chromium only; other browsers rely on the form submit alone.
        const PC = (window as unknown as { PasswordCredential?: new (d: { id: string; password: string; name: string }) => Credential }).PasswordCredential;
        if (PC && navigator.credentials?.store) await navigator.credentials.store(new PC({ id, password, name: "Maxplayer key" }));
      },
      sleep: (ms) => new Promise((r) => setTimeout(r, ms)),
      now: () => Date.now(),
      confirm: (q) => window.confirm(q),
      navigate: (path) => location.assign(path),
      relayUrl: RELAY_URL,
      registrationUrl: REGISTRATION_URL,
      versionsUrl: LEGAL_VERSIONS_URL,
    },
    join,
  );
  void app.start();
}
