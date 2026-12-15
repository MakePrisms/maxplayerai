import { test } from "node:test";
import assert from "node:assert/strict";
import { Window as TestWindow } from "happy-dom";
import { installButton, registerChatWorker } from "../src/pwa.ts";

test("install waits for browser support and a separate confirmation after backup guidance", () => {
  const win = new TestWindow();
  const button = installButton(win as unknown as Window);
  win.document.body.appendChild(button as never);
  assert.ok(button.hidden);
  let prompts = 0;
  const event = Object.assign(new win.Event("beforeinstallprompt", { cancelable: true }), {
    prompt: async () => { prompts++; },
  });
  win.dispatchEvent(event);
  assert.ok(event.defaultPrevented);
  assert.ok(!button.hidden);
  button.click();
  const dialog = win.document.querySelector("dialog")!;
  assert.ok(dialog.open);
  assert.match(dialog.textContent, /Back up your key/);
  assert.equal(prompts, 0);
  assert.equal(dialog.querySelector("a")!.getAttribute("href"), "/account");
  assert.ok(dialog.querySelector(".install-steps")!.hasAttribute("hidden"));
  dialog.querySelector("button:last-child")!.dispatchEvent(new win.Event("click"));
  assert.equal(prompts, 1);
  win.dispatchEvent(new win.Event("appinstalled"));
  assert.ok(button.hidden);
  assert.ok(!dialog.open);
});

test("iPhone gets manual steps, not a dead Install confirmation", () => {
  const win = new TestWindow();
  Object.defineProperty(win.navigator, "userAgent", { value: "iPhone" });
  const button = installButton(win as unknown as Window);
  assert.ok(!button.hidden);
  button.click();
  const dialog = win.document.querySelector("dialog")!;
  assert.deepEqual([...dialog.querySelectorAll("li")].map(li => li.textContent), ["Tap Share", "Add to Home Screen"]);
  assert.match(dialog.textContent, /sign in again/);
  assert.ok(dialog.querySelector("button:last-child")!.hasAttribute("hidden"));
  dialog.querySelector("button")!.click();
  assert.ok(!dialog.open);
});

test("a browser tab stages waiting and newly installed updates without a prompt or reload", async () => {
  const win = new TestWindow();
  const messages: string[] = [];
  let reloads = 0;
  const worker = (state: string) => Object.assign(new win.EventTarget(), {
    state, postMessage(data: string) { messages.push(data); },
  });
  const reg = Object.assign(new win.EventTarget(), {
    active: {}, waiting: worker("installed"), installing: worker("installing"), update: async () => {},
  });
  const doc = win.document;
  await registerChatWorker({
    document: doc, location: { reload: () => reloads++ },
    navigator: { serviceWorker: { register: async () => reg } },
  } as unknown as Window, false);
  assert.ok(!doc.querySelector(".chat-update"));
  assert.deepEqual(messages, ["activate"]);
  reg.waiting.state = "activated";
  reg.waiting.dispatchEvent(new win.Event("statechange"));
  reg.installing.state = "installed";
  reg.waiting = reg.installing;
  reg.installing.dispatchEvent(new win.Event("statechange"));
  assert.deepEqual(messages, ["activate", "activate"]);
  Object.defineProperty(doc, "visibilityState", { value: "visible" });
  doc.dispatchEvent(new win.Event("visibilitychange"));
  assert.ok(!doc.querySelector(".chat-update"));
  assert.equal(reloads, 0);
});

test("Later defers until foreground; reload waits for activation", async () => {
  const win = new TestWindow();
  let updates = 0, reloads = 0, messages = 0;
  const worker = Object.assign(new win.EventTarget(), {
    state: "installing",
    postMessage(data: string) { assert.equal(data, "activate"); messages++; },
  });
  const reg = Object.assign(new win.EventTarget(), {
    active: {}, installing: worker, waiting: null as typeof worker | null,
    update: async () => { updates++; },
  });
  await registerChatWorker({
    document: win.document, location: { reload: () => reloads++ },
    navigator: { serviceWorker: { register: async () => reg } },
  } as unknown as Window, true);
  const doc = win.document;
  reg.waiting = worker;
  worker.state = "installed";
  worker.dispatchEvent(new win.Event("statechange"));
  doc.querySelector(".chat-update button:last-child")!.dispatchEvent(new win.Event("click"));
  assert.ok(!doc.querySelector(".chat-update"));
  Object.defineProperty(doc, "visibilityState", { value: "visible" });
  doc.dispatchEvent(new win.Event("visibilitychange"));
  assert.equal(updates, 1);
  doc.querySelector(".chat-update button")!.dispatchEvent(new win.Event("click"));
  assert.equal(messages, 1);
  assert.equal(reloads, 0);
  worker.state = "activated";
  worker.dispatchEvent(new win.Event("statechange"));
  assert.equal(reloads, 1);
});

test("non-Safari iPhone users get an explicit handoff", () => {
  const win = new TestWindow();
  Object.defineProperty(win.navigator, "userAgent", { value: "iPhone CriOS/120" });
  installButton(win as unknown as Window).click();
  assert.match(win.document.querySelector("dialog")!.textContent, /Open this page in Safari first/);
});

test("Mac Safari shows only the Dock instructions", () => {
  const win = new TestWindow();
  Object.defineProperty(win.navigator, "userAgent", { value: "Macintosh Version/18.0 Safari/605.1.15" });
  installButton(win as unknown as Window).click();
  const dialog = win.document.querySelector("dialog")!;
  assert.match(dialog.textContent, /File → Add to Dock/);
  assert.doesNotMatch(dialog.textContent, /Home Screen|iPhone|iPad/);
  assert.ok(dialog.querySelector("button:last-child")!.hasAttribute("hidden"));
});
