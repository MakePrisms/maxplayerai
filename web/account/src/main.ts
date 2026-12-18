import { retryPushCleanup } from "./store.ts";
/**
 * Entry for app.maxplayer.ai/. The invite fragment is taken (and removed from the address bar)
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
retryPushCleanup();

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
          if (navigator.clipboard && window.isSecureContext) {
            await navigator.clipboard.writeText(text);
            return true;
          }
        } catch {
          // fall through to the copy command
        }
        // As www does (web/app src/site/market.js copyText): the copy command on a selection in an unseen element,
        // for a browser without the clipboard API or one that refused it.
        const el = document.createElement("span");
        el.className = "copysrc";
        el.textContent = text;
        const sel = getSelection();
        try {
          document.body.appendChild(el);
          const range = document.createRange();
          range.selectNodeContents(el);
          sel?.removeAllRanges();
          sel?.addRange(range);
          return document.execCommand("copy");
        } catch {
          return false;
        } finally {
          // The text may be the nsec: never leave it in the page, whatever threw.
          sel?.removeAllRanges();
          el.remove();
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
