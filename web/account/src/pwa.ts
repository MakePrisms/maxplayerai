import { h } from "./dom.ts";

interface InstallEvent extends Event {
  prompt(): Promise<{ outcome: "accepted" | "dismissed" }>;
}

export function installButton(win: Window): HTMLButtonElement {
  const doc = win.document;
  const nav = win.navigator;
  const ios = /iPhone|iPad|iPod/.test(nav.userAgent) || (nav.platform === "MacIntel" && nav.maxTouchPoints > 1);
  const iosOther = ios && /CriOS|FxiOS|EdgiOS|OPiOS/.test(nav.userAgent);
  const safari = /Macintosh.*Version\/.*Safari/.test(nav.userAgent);
  let pending: InstallEvent | undefined;
  const button = h(doc, "button", { type: "button", class: "btn sm", hidden: !ios && !safari }, "Install app");
  win.addEventListener("beforeinstallprompt", event => {
    event.preventDefault();
    pending = event as InstallEvent;
    button.hidden = false;
  });
  win.addEventListener("appinstalled", () => {
    pending = undefined;
    button.hidden = true;
    dialog.close();
  });
  const install = h(doc, "button", { type: "button", class: "btn primary" }, "Install");
  const dialog = h(doc, "dialog", { class: "install-guide", "aria-labelledby": "install-title" },
    h(doc, "h2", { id: "install-title" }, "Install Maxplayer Chat"),
    h(doc, "p", {}, "Back up your key first in My account → Settings. You may need to sign in again, especially on iPhone or iPad. Never share your secret key."),
    h(doc, "a", { href: "/account" }, "My account"),
    h(doc, "p", {}, ios ?
      (iosOther ? "Open this page in Safari first. " : "") +
      "In Safari, tap Share, then Add to Home Screen. Turn on Open as Web App if shown, then tap Add." :
      safari ? "In Safari, choose File → Add to Dock." : "Select Install to continue in your browser."),
    h(doc, "div", { class: "row" }, install, h(doc, "button", { type: "button", class: "btn", onclick: () => dialog.close() }, "Close")));
  if (ios) {
    const diagram = doc.querySelector<HTMLTemplateElement>("#ios-steps");
    if (diagram) dialog.insertBefore(diagram.content.cloneNode(true), dialog.lastChild);
  }
  doc.body.appendChild(dialog);
  button.onclick = () => {
    install.hidden = !pending;
    dialog.showModal();
  };
  install.onclick = async () => {
    if (!pending) return;
    const event = pending;
    pending = undefined;
    button.hidden = true;
    dialog.close();
    try { await event.prompt(); } catch { /* A deferred prompt can expire. */ }
  };
  return button;
}

export async function registerChatWorker(win: Window, standalone: boolean): Promise<void> {
  const sw = win.navigator.serviceWorker;
  if (!sw) return;
  const registration = await sw.register("/chat-worker.js", { scope: "/chat", updateViaCache: "none" });
  const doc = win.document;
  let notice: HTMLElement | undefined;
  function offer(worker: ServiceWorker) {
    if (!registration.active || worker.state !== "installed") return;
    // The worker serves a cached shell. Make the next navigation fresh without
    // interrupting drafts or uploads in this tab (or reloading any other client).
    if (!standalone) {
      worker.postMessage("activate");
      return;
    }
    notice?.remove();
    const reload = h(doc, "button", { type: "button", class: "btn sm primary" }, "Reload");
    notice = h(doc, "div", { class: "chat-update", role: "status" }, "Update available", reload,
      h(doc, "button", { type: "button", class: "btn sm", onclick: () => notice?.remove() }, "Later"));
    doc.body.appendChild(notice);
    reload.onclick = () => {
      reload.disabled = true;
      // Other tabs may be composing or uploading. Only reload the requesting tab.
      const apply = () => {
        if (worker.state === "activated" || worker.state === "redundant") win.location.reload();
      };
      worker.addEventListener("statechange", apply);
      if (worker.state === "installed") worker.postMessage("activate");
      apply();
    };
  }
  function watch() {
    const worker = registration.installing;
    worker?.addEventListener("statechange", () => offer(worker));
  }
  registration.addEventListener("updatefound", watch);
  watch();
  if (registration.waiting) offer(registration.waiting);
  doc.addEventListener("visibilitychange", () => {
    if (doc.visibilityState !== "visible") return;
    // Later dismisses for this visit, not for the lifetime of a long-running tab.
    if (!notice?.isConnected && registration.waiting) offer(registration.waiting);
    void registration.update().catch(() => {});
  });
}
