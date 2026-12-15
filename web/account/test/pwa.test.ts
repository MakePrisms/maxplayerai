import { test } from "node:test";
import assert from "node:assert/strict";
import { Window as TestWindow } from "happy-dom";
import { installButton } from "../src/pwa.ts";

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
  dialog.querySelector("button")!.click();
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
  assert.match(dialog.textContent, /Share, then Add to Home Screen/);
  assert.ok(dialog.querySelector("button")!.hidden);
});
