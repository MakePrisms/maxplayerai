/**
 * The account page end to end on a happy-dom window, against the fake service and relay in
 * fakes.ts (spec §7, PR 2a's tests: keys, saving, signup, invite links, the save form).
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { IDBFactory } from "fake-indexeddb";
import { generateSecretKey, getPublicKey, finalizeEvent } from "nostr-tools/pure";
import * as nip19 from "nostr-tools/nip19";
import { App, BUZZ_EXPLAINER_SEEN } from "../src/app.ts";
import { RETURN_KEY } from "../src/config.ts";
import { takeJoinToken } from "../src/invite.ts";
import { KeyStore } from "../src/store.ts";
import { CHANNEL, TOKEN, harness, submit, type, type Harness } from "./fakes.ts";

async function start(h: Harness, join: ReturnType<typeof takeJoinToken> = null): Promise<App> {
  const app = new App(h.env, join);
  await app.start();
  return app;
}

async function storedKey(h: Harness): Promise<Uint8Array> {
  const k = await new KeyStore(h.idb).load();
  assert.ok(k?.type === "local");
  return (k as { secretKey: Uint8Array }).secretKey;
}

/** Create → save (download) → confirm → Continue. Ends on the signup form. */
async function createAndSave(h: Harness): Promise<Uint8Array> {
  await h.until(() => h.screen() === "Your Maxplayer account", "welcome");
  h.button("Create a new key").click();
  await h.until(() => h.screen() === "Save your key", "save screen");
  const sk = await storedKey(h);
  h.qa("button").find((b) => b.textContent!.startsWith("Download "))!.dispatchEvent(new (h.window as any).MouseEvent("click"));
  const confirm = h.q<HTMLInputElement>("#saved-confirm");
  confirm.checked = true;
  confirm.dispatchEvent(new (h.window as any).Event("change"));
  h.button("Continue").click();
  await h.until(() => h.screen() === "Link your email", "signup form");
  return sk;
}

async function signUp(h: Harness, label = "Ada", email = "ada@example.com"): Promise<void> {
  type(h.q("#su-name"), "  " + label + " ");
  type(h.q("#su-email"), email);
  h.q<HTMLInputElement>("#su-terms").checked = true;
  submit(h.q("form"));
  await h.until(() => h.screen() === "Check your email", "code screen");
  type(h.q("#su-code"), "482 913");
  submit(h.q("form"));
}

test("first visit: Continue stays disabled until a save action AND the confirmation", async () => {
  const h = harness();
  await start(h);
  h.button("Create a new key").click();
  await h.until(() => h.screen() === "Save your key", "save screen");
  const cont = h.button("Continue");
  const confirm = h.q<HTMLInputElement>("#saved-confirm");
  confirm.checked = true;
  confirm.dispatchEvent(new (h.window as any).Event("change"));
  assert.equal(cont.disabled, true, "confirming alone is not enough");
  confirm.checked = false;
  confirm.dispatchEvent(new (h.window as any).Event("change"));
  h.button("Show nsec").click();
  assert.equal(cont.disabled, true, "a save action alone is not enough");
  confirm.checked = true;
  confirm.dispatchEvent(new (h.window as any).Event("change"));
  assert.equal(cont.disabled, false);
  assert.equal((await new KeyStore(h.idb).load() as { savedAt: number | null }).savedAt, null, "not marked saved before Continue");
});

test("Show nsec reveals exactly the stored key's nsec, and leaving the screen hides it", async () => {
  const h = harness();
  await start(h);
  h.button("Create a new key").click();
  await h.until(() => h.screen() === "Save your key", "save screen");
  const sk = await storedKey(h);
  const nsec = nip19.nsecEncode(sk);
  assert.equal(h.qa("#nsec-field").length, 0, "hidden until asked");
  h.button("Show nsec").click();
  assert.equal(h.q<HTMLInputElement>("#nsec-field").value, nsec);
  h.button("Copy").click();
  await h.until(() => h.copied.length === 1, "copy");
  assert.equal(h.copied[0], nsec);
  // Leave the screen: Continue (after confirming) goes to signup.
  const confirm = h.q<HTMLInputElement>("#saved-confirm");
  confirm.checked = true;
  confirm.dispatchEvent(new (h.window as any).Event("change"));
  h.button("Continue").click();
  await h.until(() => h.screen() === "Link your email", "signup");
  assert.equal(h.qa("#nsec-field").length, 0);
  assert.ok(!(h.root.textContent ?? "").includes(nsec));
  assert.ok(!h.root.outerHTML.includes(nsec), "not left in any attribute either");
});

test("the save-to-password-manager form never navigates and the nsec never reaches the address", async () => {
  const h = harness();
  await start(h);
  h.button("Create a new key").click();
  await h.until(() => h.screen() === "Save your key", "save screen");
  const sk = await storedKey(h);
  const form = h.q<HTMLFormElement>("#pm-form");
  assert.equal(form.getAttribute("action"), null);
  assert.equal(form.getAttribute("method"), "post");
  assert.equal(h.q<HTMLInputElement>("#pm-pass").getAttribute("autocomplete"), "new-password");
  assert.equal(h.q<HTMLInputElement>("#pm-user").getAttribute("autocomplete"), "username");
  const before = h.window.location.href;
  const ev = submit(form);
  assert.equal(ev.defaultPrevented, true);
  assert.equal(h.window.location.href, before);
  assert.ok(!h.window.location.href.includes("nsec"));
  assert.equal(h.qa("#pm-form").length, 0, "removed after the submit");
  assert.deepEqual(h.credentials, [{ id: nip19.npubEncode(getPublicKey(sk)), password: nip19.nsecEncode(sk) }]);
});

test("signup: name, email, Terms versions from versions.json, code entered by a human, then the relay add; the label becomes kind 0 name", async () => {
  const h = harness();
  await start(h);
  const sk = await createAndSave(h);
  const pk = getPublicKey(sk);
  await signUp(h);
  await h.until(() => h.screen().startsWith("You're set"), "open panel");
  const req = h.service.calls.find((c) => c.path === "/account/link/request")!;
  assert.deepEqual(req.body, { email: "ada@example.com", label: "Ada", terms_version: "20261123", privacy_version: "20261123" });
  assert.equal(req.pubkey, pk);
  const conf = h.service.calls.find((c) => c.path === "/account/link/confirm")!;
  assert.deepEqual(conf.body, { code: "482913", entered_by: "human" });
  const kind0 = h.relay.published.filter((e) => e.kind === 0);
  assert.equal(kind0.length, 1);
  assert.equal(kind0[0]!.pubkey, pk);
  assert.deepEqual(JSON.parse(kind0[0]!.content), { name: "Ada" });
  assert.equal(h.screen(), "You're set, Ada");
});

test("the page refuses a bad label before any request", async () => {
  const h = harness();
  await start(h);
  await createAndSave(h);
  const before = h.service.calls.length;
  type(h.q("#su-name"), "Zoë <3");
  type(h.q("#su-email"), "ada@example.com");
  h.q<HTMLInputElement>("#su-terms").checked = true;
  submit(h.q("form"));
  await h.until(() => !h.q(".error").hidden, "error");
  assert.match(h.q(".error").textContent!, /letters, digits/);
  assert.equal(h.service.calls.length, before);
});

test("a wrong code shows the service's message and the tries left", async () => {
  const h = harness();
  await start(h);
  await createAndSave(h);
  type(h.q("#su-name"), "Ada");
  type(h.q("#su-email"), "ada@example.com");
  h.q<HTMLInputElement>("#su-terms").checked = true;
  submit(h.q("form"));
  await h.until(() => h.screen() === "Check your email", "code");
  type(h.q("#su-code"), "000000");
  submit(h.q("form"));
  await h.until(() => !h.q(".error").hidden, "error");
  assert.equal(h.q(".error").textContent, "that code is not right 4 tries left.");
});

test("a profile made elsewhere keeps its name: no kind 0 is published", async () => {
  const sk = generateSecretKey();
  const pk = getPublicKey(sk);
  const idb = new IDBFactory();
  await new KeyStore(idb).save({ type: "local", secretKey: sk, savedAt: 1 });
  const h = harness({ idb });
  h.relay.events.push(finalizeEvent({ kind: 0, created_at: 100, tags: [], content: JSON.stringify({ name: "Buzz Ada" }) }, sk));
  h.service.linked.set(pk, { label: "Ada", email: "a@example.com", member: "added" });
  h.relay.members.add(pk);
  await start(h);
  await h.until(() => h.screen().startsWith("You're set"), "open panel");
  assert.equal(h.relay.published.length, 0);
});

test("an already-linked key skips the form and lands on the Open panel, with Open web chat first", async () => {
  const sk = generateSecretKey();
  const pk = getPublicKey(sk);
  const idb = new IDBFactory();
  await new KeyStore(idb).save({ type: "local", secretKey: sk, savedAt: 1 });
  const h = harness({ idb });
  h.service.linked.set(pk, { label: "Ada", email: "a@example.com", member: "added" });
  h.relay.members.add(pk);
  await start(h);
  await h.until(() => h.screen() === "You're set, Ada", "open panel");
  assert.deepEqual(h.service.calls.map((c) => c.path), ["/account/status"]);
  const opts = h.qa(".opt h2").map((e) => e.textContent);
  assert.deepEqual(opts.slice(0, 3), ["Open web chat", "Open in Buzz", "Use another Nostr app"]);
  assert.equal(h.q<HTMLAnchorElement>("#open-chat").getAttribute("href"), "/chat");
  assert.ok(h.text().includes(nip19.npubEncode(pk)), "npub shown for maxplayer team invite");
  assert.deepEqual(h.navigated, [], "no return to /chat was asked for");
});

test("sent here by /chat: once the key is linked, the account page goes back to /chat (this tab only)", async () => {
  const sk = generateSecretKey();
  const pk = getPublicKey(sk);
  const idb = new IDBFactory();
  await new KeyStore(idb).save({ type: "local", secretKey: sk, savedAt: 1 });
  const h = harness({ idb });
  h.env.session.setItem(RETURN_KEY, "/chat");
  h.service.linked.set(pk, { label: "Ada", email: "a@example.com", member: "added" });
  h.relay.members.add(pk);
  await start(h);
  await h.until(() => h.navigated.length > 0, "navigation");
  assert.deepEqual(h.navigated, ["/chat"]);
  assert.equal(h.env.session.getItem(RETURN_KEY), null, "asked once, then forgotten");
});

test("a new key made on / after /chat sent the person there: signup, then back to /chat", async () => {
  const h = harness();
  h.env.session.setItem(RETURN_KEY, "/chat");
  await start(h);
  await createAndSave(h);
  await signUp(h);
  await h.until(() => h.navigated.length > 0, "navigation to /chat", 5000);
  assert.deepEqual(h.navigated, ["/chat"]);
});

test("the public key's copy box copies the npub, says Copied, then Copy again; a refused copy says so", async () => {
  const sk = generateSecretKey();
  const pk = getPublicKey(sk);
  const idb = new IDBFactory();
  await new KeyStore(idb).save({ type: "local", secretKey: sk, savedAt: 1 });
  const h = harness({ idb });
  h.service.linked.set(pk, { label: "Ada", email: "a@example.com", member: "added" });
  h.relay.members.add(pk);
  await start(h);
  await h.until(() => h.screen() === "You're set, Ada", "open panel");
  // Hold the "Copied" moment until the test lets it go.
  const timers: Array<() => void> = [];
  const release = () => timers.shift()!();
  const env = h.env as { sleep: (ms: number) => Promise<void>; copy: (t: string) => Promise<boolean> };
  env.sleep = () => new Promise<void>((r) => timers.push(r));
  const box = h.q("#npub").closest(".copy")!;
  const btn = box.querySelector<HTMLButtonElement>("button.copy-btn")!;
  assert.equal(btn.textContent, "Copy");
  btn.click();
  await h.until(() => h.copied.length === 1, "copy");
  assert.equal(h.copied[0], nip19.npubEncode(pk));
  await h.until(() => btn.textContent === "Copied", "Copied");
  assert.ok(btn.classList.contains("ok"));
  release();
  await h.until(() => btn.textContent === "Copy" && !btn.classList.contains("ok"), "back to Copy");
  env.copy = async () => false;
  btn.click();
  await h.until(() => btn.textContent === "Select and copy", "refused");
  assert.ok(!btn.classList.contains("ok"));
  // A second click before the first one's moment is over: the first timer must not reset the label early.
  env.copy = async () => true;
  btn.click();
  await h.until(() => btn.textContent === "Copied" && timers.length === 2, "second click");
  release();
  await new Promise((r) => setTimeout(r, 20));
  assert.equal(btn.textContent, "Copied");
  release();
  await h.until(() => btn.textContent === "Copy", "back to Copy after the last click");
  // Settings is an ordinary button, like the others on the card.
  assert.equal(h.button("Settings").className, "btn");
});

test("Open in Buzz: the explainer comes first, then a plain buzz://connect link to our relay", async () => {
  const sk = generateSecretKey();
  const pk = getPublicKey(sk);
  const idb = new IDBFactory();
  await new KeyStore(idb).save({ type: "local", secretKey: sk, savedAt: 1 });
  const h = harness({ idb });
  h.service.linked.set(pk, { label: "Ada", email: "a@example.com", member: "added" });
  h.relay.members.add(pk);
  await start(h);
  await h.until(() => h.screen() === "You're set, Ada", "open panel");
  assert.equal(h.qa('a[href^="buzz://"]').length, 0, "no direct link before the explainer");
  h.button("Open in Buzz").click();
  assert.equal(h.screen(), "Buzz must use the same key");
  h.button("Show nsec").click();
  assert.equal(h.q<HTMLInputElement>("#nsec-field").value, nip19.nsecEncode(sk));
  const go = h.q<HTMLAnchorElement>("#buzz-go");
  assert.equal(go.getAttribute("href"), "buzz://connect?relay=wss%3A%2F%2Frelay.maxplayer.ai");
  go.dispatchEvent(new (h.window as any).MouseEvent("click", { cancelable: true }));
  assert.equal(h.env.local.getItem(BUZZ_EXPLAINER_SEEN), "1");
  h.button("Back").click();
  assert.equal(h.q<HTMLAnchorElement>('a[href^="buzz://"]').getAttribute("href"), "buzz://connect?relay=wss%3A%2F%2Frelay.maxplayer.ai");
});

test("invite link: #join= is gone from the address before the first request, signup runs, then the team is joined and named", async () => {
  const h = harness({ url: "https://account.maxplayer.ai/#join=" + TOKEN });
  const join = takeJoinToken(h.window.location as never, h.window.history as never);
  assert.equal(h.window.location.hash, "");
  const app = new App(h.env, join);
  // The team's name, signed by the relay key named in NIP-11, and a newer one signed by another key.
  const relaySk = generateSecretKey();
  h.service.relaySelf = getPublicKey(relaySk);
  h.relay.events.push(finalizeEvent({ kind: 39000, created_at: 5, tags: [["d", CHANNEL], ["name", "Launch crew"], ["private"]], content: "" }, relaySk));
  h.relay.events.push(finalizeEvent({ kind: 39000, created_at: 9, tags: [["d", CHANNEL], ["name", "Fake name"], ["private"]], content: "" }, generateSecretKey()));
  await app.start();
  await createAndSave(h);
  assert.match(h.text(), /joining a team/);
  await signUp(h);
  await h.until(() => h.screen().startsWith("You're set"), "open panel");
  for (const c of h.service.calls) assert.ok(!c.href.includes("join="), "token still in the address at " + c.path);
  const joinCall = h.service.calls.find((c) => c.path === "/account/team/join")!;
  assert.deepEqual(joinCall.body, { token: TOKEN });
  assert.match(h.text(), /You joined Launch crew/, "the name the relay key signed, not the newer fake");
  assert.equal(h.env.session.getItem("maxplayer-account.pending-join"), null);
});

test("a refused invite shows the service's text and keeps the account usable", async () => {
  const h = harness({ url: "https://account.maxplayer.ai/#join=" + TOKEN });
  const join = takeJoinToken(h.window.location as never, h.window.history as never);
  h.service.joinError = { status: 410, error: "invite_expired", message: "this invite link has expired" };
  await new App(h.env, join).start();
  await createAndSave(h);
  await signUp(h);
  await h.until(() => h.screen().startsWith("You're set"), "open panel");
  assert.match(h.text(), /Joining the team did not work: this invite link has expired/);
  assert.equal(h.env.session.getItem("maxplayer-account.pending-join"), null, "an expired link is not retried");
});

test("signup wait: unknown with sign-in refused ends in 'Setup did not finish' with the npub", async () => {
  const h = harness();
  h.service.memberAfterConfirm = ["unknown"];
  await start(h);
  const sk = await createAndSave(h);
  await signUp(h);
  await h.until(() => h.screen() === "Setup did not finish", "stuck state", 5000);
  assert.ok(h.text().includes(nip19.npubEncode(getPublicKey(sk))));
});

test("an extension key whose extension is gone is never replaced by a new key", async () => {
  const idb = new IDBFactory();
  const pk = "a".repeat(64);
  await new KeyStore(idb).save({ type: "extension", pubkey: pk });
  const h = harness({ idb });
  await start(h);
  await h.until(() => h.screen() === "Your Nostr extension is needed", "extension screen");
  assert.deepEqual(await new KeyStore(idb).load(), { type: "extension", pubkey: pk });
  assert.equal(h.service.calls.length, 0);
});

test("sign out is disabled until a save action in this session, then deletes the key", async () => {
  const sk = generateSecretKey();
  const pk = getPublicKey(sk);
  const idb = new IDBFactory();
  await new KeyStore(idb).save({ type: "local", secretKey: sk, savedAt: 1 });
  const h = harness({ idb });
  h.service.linked.set(pk, { label: "Ada", email: "a@example.com", member: "added" });
  h.relay.members.add(pk);
  await start(h);
  await h.until(() => h.screen() === "You're set, Ada", "open panel");
  h.button("Settings").click();
  assert.equal(h.q<HTMLButtonElement>("#sign-out").disabled, true);
  h.button("Show nsec").click();
  assert.equal(h.q<HTMLButtonElement>("#sign-out").disabled, false);
  h.button("Back").click();
  h.button("Settings").click();
  assert.equal(h.q<HTMLButtonElement>("#sign-out").disabled, false, "still allowed later in this session");
  h.confirmAnswer.value = false;
  h.q<HTMLButtonElement>("#sign-out").click();
  assert.ok(await new KeyStore(idb).load(), "a declined confirmation keeps the key");
  h.confirmAnswer.value = true;
  h.q<HTMLButtonElement>("#sign-out").click();
  await h.until(() => h.screen() === "Your Maxplayer account", "welcome");
  assert.equal(await new KeyStore(idb).load(), null);
});

test("an imported nsec shows its npub first, and never leaves the page", async () => {
  const h = harness();
  await start(h);
  h.button("I already have a key").click();
  assert.ok(h.text().includes("Your key stays in this browser. It is never sent to Maxplayer or anyone else; only signatures made with it are."));
  assert.equal(h.q("#import-nsec").getAttribute("autocomplete"), "current-password");
  const sk = generateSecretKey();
  const nsec = nip19.nsecEncode(sk);
  type(h.q("#import-nsec"), nsec);
  assert.ok(h.text().includes(nip19.npubEncode(getPublicKey(sk))));
  h.button("Use this key").click();
  await h.until(() => h.screen() === "Link your email", "signup");
  for (const c of h.service.calls) assert.ok(!JSON.stringify(c.body ?? "").includes(nsec));
  assert.deepEqual([...(await storedKey(h))], [...sk]);
});

test("an extension answer that arrives after the person chose another option replaces nothing", async () => {
  let answer!: (pk: string) => void;
  const extPk = getPublicKey(generateSecretKey());
  const nostr = { getPublicKey: () => new Promise<string>((r) => (answer = r)), signEvent: async () => { throw new Error("unused"); } };
  const h = harness({ nostr: () => nostr });
  await start(h);
  h.button("Use my Nostr extension").click();
  h.button("Create a new key").click();
  await h.until(() => h.screen() === "Save your key", "save screen");
  const created = await storedKey(h);
  answer(extPk);
  await new Promise((r) => setTimeout(r, 20));
  assert.equal(h.screen(), "Save your key");
  assert.deepEqual([...(await storedKey(h))], [...created], "the created key is still the stored key");
});

test("leaving the signup form while the code request is out does not jump to the code screen", async () => {
  const h = harness();
  await start(h);
  await createAndSave(h);
  const release = h.service.hold("/account/link/request");
  type(h.q("#su-name"), "Ada");
  type(h.q("#su-email"), "ada@example.com");
  h.q<HTMLInputElement>("#su-terms").checked = true;
  submit(h.q("form"));
  h.button("Settings").click();
  assert.equal(h.screen(), "Settings");
  release();
  await h.until(() => h.service.calls.some((c) => c.path === "/account/link/request"), "request answered");
  await new Promise((r) => setTimeout(r, 20));
  assert.equal(h.screen(), "Settings");
});

test("Send a new code is disabled while its request is out, so one click sends one request", async () => {
  const h = harness();
  await start(h);
  await createAndSave(h);
  type(h.q("#su-name"), "Ada");
  type(h.q("#su-email"), "ada@example.com");
  h.q<HTMLInputElement>("#su-terms").checked = true;
  submit(h.q("form"));
  await h.until(() => h.screen() === "Check your email", "code screen");
  const release = h.service.hold("/account/link/request");
  const resend = h.q<HTMLButtonElement>("#resend");
  resend.click();
  assert.equal(resend.disabled, true);
  resend.click();
  release();
  await h.until(() => !resend.disabled, "resend done");
  assert.equal(h.service.calls.filter((c) => c.path === "/account/link/request").length, 2, "the first request plus one resend");
  assert.equal(h.q("#resend").parentElement!.nextElementSibling!.textContent, "A new code is on its way.");
});


/** Holds KeyStore.prototype[method] until the returned function runs. */
function holdStore(method: "save" | "clear"): { release: () => void; restore: () => void } {
  const orig = KeyStore.prototype[method] as (...a: any[]) => Promise<void>;
  let release!: () => void;
  const gate = new Promise<void>((r) => (release = r));
  (KeyStore.prototype as any)[method] = async function (this: KeyStore, ...a: any[]) {
    await gate;
    return orig.apply(this, a);
  };
  return { release, restore: () => void ((KeyStore.prototype as any)[method] = orig) };
}

test("while a chosen key is being stored, no other choice can start", async () => {
  const held = holdStore("save");
  try {
    const h = harness();
    await start(h);
    h.button("Create a new key").click();
    assert.equal(h.screen(), "Saving your key…");
    assert.equal(h.qa("button").length, 0, "no way to pick another option meanwhile");
    held.release();
    await h.until(() => h.screen() === "Save your key", "save screen");
  } finally {
    held.restore();
  }
  const held2 = holdStore("save");
  try {
    const h = harness();
    await start(h);
    h.button("I already have a key").click();
    type(h.q("#import-nsec"), nip19.nsecEncode(generateSecretKey()));
    h.button("Use this key").click();
    assert.equal(h.screen(), "Saving your key…");
    assert.equal(h.qa("button").length, 0, "no Back meanwhile");
    held2.release();
    await h.until(() => h.screen() === "Link your email", "signup");
  } finally {
    held2.restore();
  }
});

test("a browser that refuses to store the chosen key says so, and keeps no half-chosen key", async () => {
  const orig = KeyStore.prototype.save;
  KeyStore.prototype.save = async () => { throw new Error("QuotaExceededError"); };
  try {
    const h = harness();
    await start(h);
    h.button("Create a new key").click();
    await h.until(() => h.screen() === "This browser cannot store a key", "storage error");
    assert.ok(h.text().includes("QuotaExceededError"));
    assert.equal(await new KeyStore(h.idb).load(), null);
  } finally {
    KeyStore.prototype.save = orig;
  }
});

test("while signing out, no other screen can start", async () => {
  const h = harness();
  await start(h);
  await createAndSave(h);
  h.button("Settings").click();
  const held = holdStore("clear");
  try {
    h.q<HTMLButtonElement>("#sign-out").click();
    assert.equal(h.screen(), "Signing out…");
    assert.equal(h.qa("button").length, 0, "no Back meanwhile");
    held.release();
    await h.until(() => h.screen() === "Your Maxplayer account", "welcome");
    assert.equal(await new KeyStore(h.idb).load(), null);
  } finally {
    held.restore();
  }
});
