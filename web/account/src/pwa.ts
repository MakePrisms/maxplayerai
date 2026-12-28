import { h } from "./dom.ts";

interface InstallEvent extends Event {
  prompt(): Promise<{ outcome: "accepted" | "dismissed" }>;
}

const dismissedKey = "maxplayer.chat.installDismissed";

export function installControls(win: Window) {
  const doc = win.document;
  const nav = win.navigator;
  const ios = /iPhone|iPad|iPod/.test(nav.userAgent) || (nav.platform === "MacIntel" && nav.maxTouchPoints > 1);
  const android = /Android/.test(nav.userAgent);
  const iosOther = ios && /CriOS|FxiOS|EdgiOS|OPiOS/.test(nav.userAgent);
  const safari = /Macintosh.*Version\/.*Safari/.test(nav.userAgent);
  let pending: InstallEvent | undefined;
  const button = h(doc, "button", { type: "button", class: "btn sm", hidden: !ios && !android && !safari }, "Install app");
  const tip = ios || android ? h(doc, "div", { class: "install-tip" },
    h(doc, "button", { type: "button", onclick: () => button.click(), "aria-haspopup": "dialog" },
      h(doc, "img", { src: "/app-192.png", alt: "", width: 28, height: 28 }), "Add to Home Screen"),
    h(doc, "button", { type: "button", "aria-label": "Dismiss install guide", onclick: dismiss }, "×")) : undefined;
  if (tip) {
    try { tip.hidden = win.localStorage.getItem(dismissedKey) === "1"; } catch { /* Storage unavailable. */ }
  }
  function dismiss() {
    if (!tip || tip.hidden) return;
    tip.hidden = true;
    try { win.localStorage.setItem(dismissedKey, "1"); } catch { /* Dismiss for this visit. */ }
  }
  win.addEventListener("beforeinstallprompt", event => {
    event.preventDefault();
    pending = event as InstallEvent;
    button.hidden = false;
  });
  win.addEventListener("appinstalled", () => {
    pending = undefined;
    button.hidden = true;
    dismiss();
    dialog.close();
  });
  const install = h(doc, "button", { type: "button", class: "btn primary" }, "Install");
  const steps = h(doc, "div", { class: "install-steps" });
  if (ios) {
    if (iosOther) steps.append(h(doc, "p", {}, "Open this page in Safari first."));
    const icons = doc.querySelector<HTMLTemplateElement>("#ios-steps")?.content.querySelectorAll("svg");
    steps.append(
      h(doc, "ol", {},
        h(doc, "li", {}, icons?.[0]?.cloneNode(true), "Tap Share"),
        h(doc, "li", {}, icons?.[1]?.cloneNode(true), "Add to Home Screen")),
      h(doc, "p", {}, "Turn on Open as Web App if shown. Tap Add."));
  } else if (android) {
    steps.append(
      h(doc, "p", {}, "Open your browser menu. Look for ", h(doc, "strong", {}, "Install"), ", Install app, or ", h(doc, "strong", {}, "Add to Home screen"), "."),
      h(doc, "p", {}, "If you see Add page to, choose Home screen. Follow the prompts to install the app or create a shortcut."));
  } else if (safari) {
    steps.append(h(doc, "p", {}, "In Safari, choose ", h(doc, "strong", {}, "File → Add to Dock"), "."));
  }
  const close = h(doc, "button", { type: "button", class: "btn", onclick: () => dialog.close() }, "Close");
  const dialog = h(doc, "dialog", { class: "install-guide", "aria-labelledby": "install-title", "aria-describedby": "install-backup" },
    h(doc, "h2", { id: "install-title" }, h(doc, "img", { src: "/app-192.png", alt: "", width: 44, height: 44 }), "Install Maxplayer Chat"),
    h(doc, "p", { id: "install-backup" }, "Back up your key in ",
      h(doc, "a", { href: "/account" }, "My account"), " → Settings.",
      h(doc, "span", {}, ios ? "You may need it to sign in again. Never share it." : "Never share your secret key.")),
    steps, h(doc, "div", { class: "install-actions" }, close, install));
  dialog.addEventListener("close", dismiss);
  doc.body.appendChild(dialog);
  button.onclick = () => {
    install.hidden = !pending;
    steps.hidden = !!pending || !steps.childElementCount;
    close.textContent = pending ? "Cancel" : "Got it";
    close.className = pending ? "btn" : "btn primary";
    dialog.showModal();
  };
  install.onclick = async () => {
    if (!pending) return;
    const event = pending;
    pending = undefined;
    button.hidden = !android;
    dialog.close();
    try { await event.prompt(); } catch { /* A deferred prompt can expire. */ }
  };
  return { button, tip };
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
