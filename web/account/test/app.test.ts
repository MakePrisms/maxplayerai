/**
 * The account page end to end on a happy-dom window, against the fake service and relay in
 * fakes.ts (spec §7, PR 2a's tests: keys, saving, signup, invite links, the save form).
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { IDBFactory } from "fake-indexeddb";
import { generateSecretKey, getPublicKey, finalizeEvent } from "nostr-tools/pure";
import * as nip19 from "nostr-tools/nip19";
import decodeQR from "qr/decode.js";
import { App, BACKUP_DISMISSED, NSEC_WARNING } from "../src/app.ts";

/** The account page itself (the chat's Account link); / opens the chat once the account is ready. */
const ACCOUNT_URL = "https://app.maxplayer.ai/account";
// The old host, where keys made before the move to app.maxplayer.ai still live (recovery only).
const LEGACY_ACCOUNT_URL = "https://account.maxplayer.ai/account";
import { RETURN_KEY } from "../src/config.ts";
import { takeJoinToken } from "../src/invite.ts";
import { KeyStore } from "../src/store.ts";
import { CHANNEL, TOKEN, harness, submit, type, type Harness } from "./fakes.ts";

async function start(h: Harness, join: ReturnType<typeof takeJoinToken> = null): Promise<App> {
  const app = new App(h.env, join);
  await app.start();
  return app;
}

/**
 * The page's cookies, read once Date.now() has moved past the millisecond this is called in.
 * Clearing the chat hint writes it with Max-Age=0. happy-dom stores that as expiring at
 * Date.now() and drops a cookie only once its expiry is strictly in the past
 * (CookieExpireUtility.hasExpired: `expires < Date.now()`). So a hint cleared within the same
 * millisecond still reads back as "__Secure-mp-chat=1"; a browser drops it at once. The wait
 * is one clock tick (~2 ms), so a hint written with a positive Max-Age (whole seconds; the
 * page uses 30 days) still reads back here.
 */
async function cookiesAfterClockTick(h: Harness): Promise<string> {
  const now = Date.now();
  await h.until(() => Date.now() > now, "the clock to pass the cookie write");
  return h.env.doc.cookie;
}

async function storedKey(h: Harness): Promise<Uint8Array> {
  const k = await new KeyStore(h.idb).load();
  assert.ok(k?.type === "local");
  return (k as { secretKey: Uint8Array }).secretKey;
}

/** Welcome → Create account. Ends on the signup form; no key exists until it is sent. */
async function openCreate(h: Harness): Promise<void> {
  await h.until(() => h.screen() === "Welcome to Maxplayer", "welcome");
  h.button("Create account").click();
  await h.until(() => h.screen() === "Create your account", "signup form");
}

function fillSignup(h: Harness, label = "Ada", email = "ada@example.com"): void {
  type(h.q("#su-name"), "  " + label + " ");
  type(h.q("#su-email"), email);
  h.q<HTMLInputElement>("#su-terms").checked = true;
}

async function signUp(h: Harness, label = "Ada", email = "ada@example.com"): Promise<void> {
  fillSignup(h, label, email);
  submit(h.q("form"));
  await h.until(() => h.screen() === "Check your email", "code screen");
  type(h.q("#su-code"), "482 913");
  submit(h.q("form"));
}

/** A stored local key with a linked account: the page opens on the account panel. */
async function linkedApp(savedAt: number | null = 1): Promise<{ h: Harness; sk: Uint8Array; pk: string; idb: IDBFactory }> {
  const sk = generateSecretKey();
  const pk = getPublicKey(sk);
  const idb = new IDBFactory();
  await new KeyStore(idb).save({ type: "local", secretKey: sk, savedAt });
  const h = harness({ idb, url: ACCOUNT_URL });
  h.service.linked.set(pk, { label: "Ada", email: "a@example.com", member: "added" });
  h.relay.members.add(pk);
  await start(h);
  await h.until(() => h.screen() === "Ada", "open panel");
  return { h, sk, pk, idb };
}

test("first visit: Create account or Sign in; Create account asks for name, email and Terms only, then goes straight to the chat", async () => {
  const h = harness();
  await start(h);
  await h.until(() => h.screen() === "Welcome to Maxplayer", "welcome");
  assert.deepEqual(h.qa("button").map((b) => b.textContent), ["Create account", "Sign in"]);
  assert.doesNotMatch(h.text(), /key|nsec|nostr/i);
  h.button("Create account").click();
  await h.until(() => h.screen() === "Create your account", "signup form");
  assert.doesNotMatch(h.text(), /key|nsec|nostr|link/i, "no key or linking words while creating the account");
  assert.match(h.text(), /I agree to the Terms of Service and Privacy Policy\./);
  assert.equal(await new KeyStore(h.idb).load(), null, "no key until the form is sent");
  await signUp(h);
  await h.until(() => h.navigated.length > 0, "to the chat", 5000);
  assert.deepEqual(h.navigated, ["/chat"]);
  const k = await new KeyStore(h.idb).load();
  assert.ok(k?.type === "local" && k.savedAt === null, "made by the form, with no backup yet");
});

test("Back up your account: the banner on the account page, Show nsec reveals exactly the stored key, and leaving hides it", async () => {
  const { h, sk, idb } = await linkedApp(null);
  assert.ok(h.q("#backup-banner"), "a key without a backup gets the banner");
  assert.equal(h.q(".card")!.lastElementChild!.id, "backup-banner", "at the bottom of the card");
  h.button("Back up now").click();
  assert.equal(h.screen(), "Back up your account");
  const nsec = nip19.nsecEncode(sk);
  assert.equal(h.qa("#nsec-field").length, 0, "hidden until asked");
  h.button("Show nsec").click();
  assert.equal(h.q<HTMLInputElement>("#nsec-field").value, nsec);
  h.button("Copy").click();
  await h.until(() => h.copied.length === 1, "copy");
  assert.equal(h.copied[0], nsec);
  h.button("Done").click();
  assert.equal(h.screen(), "Ada");
  assert.equal(h.qa("#nsec-field").length, 0);
  assert.ok(!h.root.outerHTML.includes(nsec), "not left in any text or attribute");
  assert.equal(h.qa("#backup-banner").length, 0, "backed up: no banner");
  let saved: number | null = null;
  for (let i = 0; i < 50 && saved === null; i++) {
    saved = ((await new KeyStore(idb).load()) as { savedAt: number | null }).savedAt;
    if (saved === null) await new Promise((r) => setTimeout(r, 10));
  }
  assert.notEqual(saved, null, "marked saved in the store, so the banner stays away after a reload");
});

test("Show as QR code in Settings draws only the stored nsec, counts as a backup and hides on exit", async (t) => {
  const { h, sk } = await linkedApp(null);
  h.button("Settings").click();
  assert.equal(h.qa("canvas").length, 0);
  assert.ok(h.q<HTMLButtonElement>("#sign-out").disabled);
  // happy-dom has no canvas backend. Capture the actual rectangles for a separate QR decoder.
  const proto = Object.getPrototypeOf(h.env.doc.createElement("canvas"));
  let data: Uint8ClampedArray;
  t.mock.method(proto, "getContext", function (this: HTMLCanvasElement) {
    const canvas = this;
    return {
      fillStyle: "",
      fillRect(x: number, y: number, w: number, height: number) {
        if (this.fillStyle === "white") data = new Uint8ClampedArray(canvas.width * canvas.height * 4);
        for (let row = y; row < y + height; row++) {
          for (let col = x; col < x + w; col++) {
            const i = (row * canvas.width + col) * 4;
            data.fill(this.fillStyle === "white" ? 255 : 0, i, i + 3);
            data[i + 3] = 255;
          }
        }
      },
    };
  });
  h.button("Show as QR code").click();
  const { width, height } = h.q<HTMLCanvasElement>(".nsec canvas");
  assert.ok(decodeQR({ width, height, data: data! }) === nip19.nsecEncode(sk));
  assert.equal(h.q(".nsec .warn").textContent, NSEC_WARNING);
  assert.ok(!h.root.outerHTML.includes(nip19.nsecEncode(sk)));
  assert.equal(h.qa("#backup-banner").length, 0);
  assert.equal(h.q<HTMLButtonElement>("#sign-out").disabled, false);
  h.button("Hide").click();
  assert.equal(h.qa("canvas").length, 0);
  h.button("Show as QR code").click();
  h.button("Back").click();
  assert.equal(h.qa("canvas").length, 0);
  h.button("Settings").click();
  h.button("Back up your account").click();
  h.button("Show as QR code").click();
  assert.ok(h.q(".nsec canvas"));
  h.button("Done").click();
  assert.equal(h.qa("canvas").length, 0);
});

test("an unavailable QR canvas does not count as a backup", async () => {
  const { h } = await linkedApp(null);
  h.button("Settings").click();
  h.button("Show as QR code").click();
  assert.ok(h.q("#backup-banner"));
  assert.ok(h.q<HTMLButtonElement>("#sign-out").disabled);
  h.button("Show nsec").click();
  assert.ok(h.q("#nsec-field"));
});

test("Show nsec in Settings counts as a backup: the banner goes, and the key is marked saved", async () => {
  const { h, idb } = await linkedApp(null);
  h.button("Settings").click();
  assert.ok(h.q("#backup-banner"));
  h.button("Show nsec").click();
  assert.equal(h.qa("#backup-banner").length, 0);
  h.button("Back").click();
  assert.equal(h.qa("#backup-banner").length, 0, "not on the panel either");
  let saved: number | null = null;
  for (let i = 0; i < 50 && saved === null; i++) {
    saved = ((await new KeyStore(idb).load()) as { savedAt: number | null }).savedAt;
    if (saved === null) await new Promise((r) => setTimeout(r, 10));
  }
  assert.notEqual(saved, null);
});

test("the backup banner is on Settings too, and Dismiss hides it for this account", async () => {
  const { h, pk } = await linkedApp(null);
  h.button("Settings").click();
  assert.ok(h.q("#backup-banner"));
  h.button("Dismiss").click();
  assert.equal(h.qa("#backup-banner").length, 0);
  assert.equal(h.env.local.getItem(BACKUP_DISMISSED), pk);
  h.button("Back").click();
  assert.equal(h.screen(), "Ada");
  assert.equal(h.qa("#backup-banner").length, 0, "stays dismissed");
});

test("the save-to-password-manager form never navigates and the nsec never reaches the address", async () => {
  const { h, sk } = await linkedApp(null);
  h.button("Back up now").click();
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
  await openCreate(h);
  await signUp(h);
  await h.until(() => h.navigated.length > 0, "to the chat", 5000);
  const pk = getPublicKey(await storedKey(h));
  const req = h.service.calls.find((c) => c.path === "/account/link/request")!;
  assert.deepEqual(req.body, { email: "ada@example.com", label: "Ada", terms_version: "20261123", privacy_version: "20261123" });
  assert.equal(req.pubkey, pk);
  const conf = h.service.calls.find((c) => c.path === "/account/link/confirm")!;
  assert.deepEqual(conf.body, { code: "482913", entered_by: "human" });
  const kind0 = h.relay.published.filter((e) => e.kind === 0);
  assert.equal(kind0.length, 1);
  assert.equal(kind0[0]!.pubkey, pk);
  assert.deepEqual(JSON.parse(kind0[0]!.content), { name: "Ada" });
  assert.deepEqual(h.navigated, ["/chat"]);
});

test("the page refuses a bad label before any request", async () => {
  const h = harness();
  await start(h);
  await openCreate(h);
  const before = h.service.calls.length;
  type(h.q("#su-name"), "Zoë <3");
  type(h.q("#su-email"), "ada@example.com");
  h.q<HTMLInputElement>("#su-terms").checked = true;
  submit(h.q("form"));
  await h.until(() => !h.q(".error").hidden, "error");
  assert.match(h.q(".error").textContent!, /letters, digits/);
  assert.equal(h.service.calls.length, before);
  assert.equal(await new KeyStore(h.idb).load(), null, "no key made for a refused form");
});

test("a wrong code shows the service's message and the tries left", async () => {
  const h = harness();
  await start(h);
  await openCreate(h);
  fillSignup(h);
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
  const h = harness({ idb, url: ACCOUNT_URL });
  h.relay.events.push(finalizeEvent({ kind: 0, created_at: 100, tags: [], content: JSON.stringify({ name: "Buzz Ada" }) }, sk));
  h.service.linked.set(pk, { label: "Ada", email: "a@example.com", member: "added" });
  h.relay.members.add(pk);
  await start(h);
  await h.until(() => h.qa("#open-chat").length === 1, "open panel");
  assert.equal(h.relay.published.length, 0);
});

test("/ with an account that is ready opens the chat straight away", async () => {
  const sk = generateSecretKey();
  const pk = getPublicKey(sk);
  const idb = new IDBFactory();
  await new KeyStore(idb).save({ type: "local", secretKey: sk, savedAt: null });
  const h = harness({ idb });
  h.service.linked.set(pk, { label: "Ada", email: "a@example.com", member: "added" });
  h.relay.members.add(pk);
  await start(h);
  await h.until(() => h.navigated.length > 0, "to the chat", 5000);
  assert.deepEqual(h.navigated, ["/chat"]);
});

test("/account with an account that is ready shows the account page, with Open web chat first and no Buzz", async () => {
  const sk = generateSecretKey();
  const pk = getPublicKey(sk);
  const idb = new IDBFactory();
  await new KeyStore(idb).save({ type: "local", secretKey: sk, savedAt: 1 });
  const h = harness({ idb, url: ACCOUNT_URL });
  h.service.linked.set(pk, { label: "Ada", email: "a@example.com", member: "added" });
  h.relay.members.add(pk);
  await start(h);
  await h.until(() => h.screen() === "Ada", "open panel");
  assert.equal(h.qa("#backup-banner").length, 0, "a backed-up key gets no banner");
  assert.deepEqual(h.service.calls.map((c) => c.path), ["/account/status"]);
  const opts = h.qa(".opt h2").map((e) => e.textContent);
  assert.deepEqual(opts, ["Open web chat", "Your public key"]);
  assert.doesNotMatch(h.text(), /Show nsec|Use another Nostr app/);
  assert.doesNotMatch(h.text(), /buzz/i);
  assert.equal(h.qa('a[href^="buzz:"]').length, 0);
  assert.equal(h.q<HTMLAnchorElement>("#open-chat").getAttribute("href"), "/chat");
  assert.ok(h.text().includes(nip19.npubEncode(pk)), "npub shown for maxplayer team invite");
  assert.deepEqual(h.navigated, [], "no return to /chat was asked for");
});

test("sent here by /chat: once the key is linked, the account page goes back to /chat (this tab only)", async () => {
  const sk = generateSecretKey();
  const pk = getPublicKey(sk);
  const idb = new IDBFactory();
  await new KeyStore(idb).save({ type: "local", secretKey: sk, savedAt: 1 });
  const h = harness({ idb, url: ACCOUNT_URL });
  h.env.session.setItem(RETURN_KEY, "/chat");
  h.service.linked.set(pk, { label: "Ada", email: "a@example.com", member: "added" });
  h.relay.members.add(pk);
  await start(h);
  await h.until(() => h.navigated.length > 0, "navigation");
  assert.deepEqual(h.navigated, ["/chat"]);
  assert.equal(h.env.session.getItem(RETURN_KEY), null, "asked once, then forgotten");
});

test("a new account made on / after /chat sent the person there: signup, then back to /chat", async () => {
  const h = harness();
  h.env.session.setItem(RETURN_KEY, "/chat");
  await start(h);
  await openCreate(h);
  await signUp(h);
  await h.until(() => h.navigated.length > 0, "navigation to /chat", 5000);
  assert.deepEqual(h.navigated, ["/chat"]);
  assert.equal(h.env.session.getItem(RETURN_KEY), null);
});

test("the public key's copy box copies the npub, says Copied, then Copy again; a refused copy says so", async () => {
  const sk = generateSecretKey();
  const pk = getPublicKey(sk);
  const idb = new IDBFactory();
  await new KeyStore(idb).save({ type: "local", secretKey: sk, savedAt: 1 });
  const h = harness({ idb, url: ACCOUNT_URL });
  h.service.linked.set(pk, { label: "Ada", email: "a@example.com", member: "added" });
  h.relay.members.add(pk);
  await start(h);
  await h.until(() => h.screen() === "Ada", "open panel");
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

test("invite link: #join= is gone from the address before the first request, signup runs, then the team is joined and opened in the chat", async () => {
  const h = harness({ url: "https://app.maxplayer.ai/#join=" + TOKEN });
  const join = takeJoinToken(h.window.location as never, h.window.history as never);
  assert.equal(h.window.location.hash, "");
  const app = new App(h.env, join);
  // The team's name, signed by the relay key named in NIP-11, and a newer one signed by another key.
  const relaySk = generateSecretKey();
  h.service.relaySelf = getPublicKey(relaySk);
  h.relay.events.push(finalizeEvent({ kind: 39000, created_at: 5, tags: [["d", CHANNEL], ["name", "Launch crew"], ["private"]], content: "" }, relaySk));
  h.relay.events.push(finalizeEvent({ kind: 39000, created_at: 9, tags: [["d", CHANNEL], ["name", "Fake name"], ["private"]], content: "" }, generateSecretKey()));
  await app.start();
  assert.match(h.text(), /joining a team/);
  await openCreate(h);
  assert.match(h.text(), /joining a team/);
  await signUp(h);
  await h.until(() => h.navigated.length > 0, "to the chat", 5000);
  for (const c of h.service.calls) assert.ok(!c.href.includes("join="), "token still in the address at " + c.path);
  const joinCall = h.service.calls.find((c) => c.path === "/account/team/join")!;
  assert.deepEqual(joinCall.body, { token: TOKEN });
  assert.deepEqual(h.navigated, ["/chat#" + CHANNEL], "straight into the team just joined");
  assert.equal(h.env.session.getItem("maxplayer-account.pending-join"), null);
});

test("a refused invite shows the service's text and keeps the account usable", async () => {
  const h = harness({ url: "https://app.maxplayer.ai/#join=" + TOKEN });
  const join = takeJoinToken(h.window.location as never, h.window.history as never);
  h.service.joinError = { status: 410, error: "invite_expired", message: "this invite link has expired" };
  await new App(h.env, join).start();
  await openCreate(h);
  await signUp(h);
  await h.until(() => h.qa("#open-chat").length === 1, "open panel", 5000);
  assert.match(h.text(), /Joining the team did not work: this invite link has expired/);
  assert.deepEqual(h.navigated, [], "the panel says why instead of opening the chat");
  assert.equal(h.env.session.getItem("maxplayer-account.pending-join"), null, "an expired link is not retried");
});

test("signup wait: unknown with sign-in refused ends in 'Setup did not finish' with the npub", async () => {
  const h = harness();
  h.service.memberAfterConfirm = ["unknown"];
  await start(h);
  await openCreate(h);
  await signUp(h);
  await h.until(() => h.screen() === "Setup did not finish", "stuck state", 5000);
  const sk = await storedKey(h);
  assert.ok(h.text().includes(nip19.npubEncode(getPublicKey(sk))));
});

test("an extension key whose extension is gone is never replaced by a new key", async () => {
  const idb = new IDBFactory();
  const pk = "a".repeat(64);
  await new KeyStore(idb).save({ type: "extension", pubkey: pk });
  const h = harness({ idb, url: ACCOUNT_URL });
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
  const h = harness({ idb, url: ACCOUNT_URL });
  h.service.linked.set(pk, { label: "Ada", email: "a@example.com", member: "added" });
  h.relay.members.add(pk);
  await start(h);
  await h.until(() => h.screen() === "Ada", "open panel");
  h.button("Settings").click();
  assert.doesNotMatch(h.text(), /Public key:|npub1/);
  assert.equal(h.q<HTMLButtonElement>("#sign-out").disabled, true);
  h.button("Show nsec").click();
  assert.equal(h.q<HTMLButtonElement>("#sign-out").disabled, false);
  h.button("Back").click();
  h.button("Settings").click();
  assert.equal(h.q<HTMLButtonElement>("#sign-out").disabled, false, "still allowed later in this session");
  h.confirmAnswer.value = false;
  h.q<HTMLButtonElement>("#sign-out").click();
  assert.ok(await new KeyStore(idb).load(), "a declined confirmation keeps the key");
  assert.equal(h.env.doc.cookie, "__Secure-mp-chat=1");
  h.confirmAnswer.value = true;
  h.q<HTMLButtonElement>("#sign-out").click();
  await h.until(() => h.screen() === "Welcome to Maxplayer", "welcome");
  assert.equal(await new KeyStore(idb).load(), null);
  assert.equal(await cookiesAfterClockTick(h), "");
});

test("Sign in with a backed-up secret key: it never leaves the page, and a linked account goes straight to the chat", async () => {
  const sk = generateSecretKey();
  const pk = getPublicKey(sk);
  const nsec = nip19.nsecEncode(sk);
  const h = harness();
  h.service.linked.set(pk, { label: "Ada", email: "a@example.com", member: "added" });
  h.relay.members.add(pk);
  await start(h);
  h.button("Sign in").click();
  assert.equal(h.screen(), "Sign in");
  assert.equal(h.q("#import-nsec").getAttribute("autocomplete"), "current-password");
  type(h.q("#import-nsec"), "nsec1notakey");
  submit(h.q("form"));
  assert.equal(h.q(".error").hidden, false, "a bad paste says so");
  assert.equal(await new KeyStore(h.idb).load(), null);
  type(h.q("#import-nsec"), nsec);
  submit(h.q("form"));
  await h.until(() => h.navigated.length > 0, "to the chat", 5000);
  assert.deepEqual(h.navigated, ["/chat"]);
  for (const c of h.service.calls) assert.ok(!JSON.stringify(c.body ?? "").includes(nsec) && !c.href.includes(nsec));
  const k = await new KeyStore(h.idb).load();
  assert.deepEqual([...(await storedKey(h))], [...sk]);
  assert.notEqual((k as { savedAt: number | null }).savedAt, null, "a key pasted from a backup counts as backed up");
});

test("Sign in with a key that has no account yet goes to Create your account, and Back there forgets it", async () => {
  const h = harness();
  await start(h);
  h.button("Sign in").click();
  type(h.q("#import-nsec"), nip19.nsecEncode(generateSecretKey()));
  submit(h.q("form"));
  await h.until(() => h.screen() === "Create your account", "signup");
  h.button("Back").click();
  await h.until(() => h.screen() === "Welcome to Maxplayer", "welcome");
  assert.equal(await new KeyStore(h.idb).load(), null);
});

test("while Back checks the account, Create account cannot start a request for the key Back may forget", async () => {
  const h = harness();
  await start(h);
  h.button("Sign in").click();
  type(h.q("#import-nsec"), nip19.nsecEncode(generateSecretKey()));
  submit(h.q("form"));
  await h.until(() => h.screen() === "Create your account", "signup");
  const release = h.service.hold("/account/status");
  h.button("Back").click();
  assert.equal(h.button("Create account").disabled, true);
  fillSignup(h);
  submit(h.q("form"));
  release();
  await h.until(() => h.screen() === "Welcome to Maxplayer", "welcome");
  assert.ok(!h.service.calls.some((c) => c.path === "/account/link/request"), "no request for the forgotten key");
});

test("Back on Create your account never forgets a key whose account was confirmed meanwhile", async () => {
  const sk = generateSecretKey();
  const pk = getPublicKey(sk);
  const h = harness();
  h.relay.members.add(pk);
  await start(h);
  h.button("Sign in").click();
  type(h.q("#import-nsec"), nip19.nsecEncode(sk));
  submit(h.q("form"));
  await h.until(() => h.screen() === "Create your account", "signup");
  // Confirmed in another tab while this form was open.
  h.service.linked.set(pk, { label: "Ada", email: "a@example.com", member: "added" });
  h.button("Back").click();
  await h.until(() => h.navigated.length > 0 || h.qa("#open-chat").length === 1, "account found", 5000);
  assert.deepEqual([...(await storedKey(h))], [...sk], "the key is kept");
});

test("an extension answer that arrives after the person chose another option replaces nothing", async () => {
  let answer!: (pk: string) => void;
  const extPk = getPublicKey(generateSecretKey());
  const nostr = { getPublicKey: () => new Promise<string>((r) => (answer = r)), signEvent: async () => { throw new Error("unused"); } };
  const h = harness({ nostr: () => nostr });
  await start(h);
  h.button("Sign in").click();
  h.button("Use my Nostr extension").click();
  type(h.q("#import-nsec"), nip19.nsecEncode(generateSecretKey()));
  submit(h.q("form"));
  await h.until(() => h.screen() === "Create your account", "signup");
  const pasted = await storedKey(h);
  answer(extPk);
  await new Promise((r) => setTimeout(r, 20));
  assert.equal(h.screen(), "Create your account");
  assert.deepEqual([...(await storedKey(h))], [...pasted], "the pasted key is still the stored key");
});

test("while the account is being created, Back and Create account are disabled: one submit makes one key and one request", async () => {
  const h = harness();
  await start(h);
  await openCreate(h);
  const release = h.service.hold("/account/link/request");
  fillSignup(h);
  submit(h.q("form"));
  submit(h.q("form"));
  assert.equal(h.button("Back").disabled, true);
  assert.equal(h.button("Create account").disabled, true);
  for (let i = 0; i < 50 && !(await new KeyStore(h.idb).load()); i++) await new Promise((r) => setTimeout(r, 10));
  const first = await storedKey(h);
  release();
  await h.until(() => h.screen() === "Check your email", "code screen");
  assert.equal(h.service.calls.filter((c) => c.path === "/account/link/request").length, 1);
  assert.deepEqual([...(await storedKey(h))], [...first]);
});

test("Send a new code is disabled while its request is out, so one click sends one request", async () => {
  const h = harness();
  await start(h);
  await openCreate(h);
  fillSignup(h);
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
    await openCreate(h);
    fillSignup(h);
    submit(h.q("form"));
    assert.ok((h.qa("button") as HTMLButtonElement[]).every((b) => b.disabled), "no way to pick another option meanwhile");
    held.release();
    await h.until(() => h.screen() === "Check your email", "code screen");
  } finally {
    held.restore();
  }
  const held2 = holdStore("save");
  try {
    const h = harness();
    await start(h);
    h.button("Sign in").click();
    type(h.q("#import-nsec"), nip19.nsecEncode(generateSecretKey()));
    submit(h.q("form"));
    await h.until(() => h.screen() === "Signing in…", "signing in");
    assert.equal(h.qa("button").length, 0, "no Back meanwhile");
    held2.release();
    await h.until(() => h.screen() === "Create your account", "signup");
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
    await openCreate(h);
    fillSignup(h);
    submit(h.q("form"));
    await h.until(() => h.screen() === "This browser cannot keep you signed in", "storage error");
    assert.ok(h.text().includes("QuotaExceededError"));
    assert.equal(await new KeyStore(h.idb).load(), null);
    assert.ok(!h.service.calls.some((c) => c.path === "/account/link/request"), "no account requested for a key that is not kept");
  } finally {
    KeyStore.prototype.save = orig;
  }
});

test("while signing out, no other screen can start", async () => {
  const { h } = await linkedApp();
  h.button("Settings").click();
  h.button("Show nsec").click();
  const held = holdStore("clear");
  try {
    h.q<HTMLButtonElement>("#sign-out").click();
    assert.equal(h.screen(), "Signing out…");
    assert.equal(h.qa("button").length, 0, "no Back meanwhile");
    held.release();
    await h.until(() => h.screen() === "Welcome to Maxplayer", "welcome");
    assert.equal(await new KeyStore(h.idb).load(), null);
  } finally {
    held.restore();
  }
});

test("homepage signup: show the destination under Send code, require consent and verify before chat", async () => {
  const h = harness({ url: "https://app.maxplayer.ai/account#signup=ada%2Bteam%40example.com" });
  await start(h);
  assert.equal(h.env.location.hash, "");
  assert.equal(h.q('label[for="su-name"]').textContent, "Your display name");
  assert.deepEqual(h.qa("form input, form button").map(el => el.id || el.textContent),
    ["su-name", "su-terms", "Send code"]);
  assert.equal(h.q("form button + #su-destination").textContent, "We’ll send a 6-digit code to ada+team@example.com.");
  assert.equal(h.button("Send code").getAttribute("aria-describedby"), "su-destination");
  assert.equal(h.q<HTMLInputElement>("#su-terms").checked, false);
  type(h.q("#su-name"), "Ada");
  submit(h.q("form"));
  assert.match(h.text(), /Agree to the Terms/);
  assert.equal(await new KeyStore(h.idb).load(), null);
  assert.equal(h.service.calls.length, 0);
  assert.equal(await cookiesAfterClockTick(h), "");
  h.q<HTMLInputElement>("#su-terms").checked = true;
  submit(h.q("form"));
  await h.until(() => h.screen() === "Check your email", "code screen");
  assert.equal(h.service.calls.find(c => c.path === "/account/link/request")?.body.email, "ada+team@example.com");
  type(h.q("#su-code"), "482 913");
  submit(h.q("form"));
  await h.until(() => h.navigated.length > 0, "to the chat", 5000);
  assert.deepEqual(h.navigated, ["/chat"]);
});

test("homepage signup: correcting an address after sending restores editable fields", async () => {
  const h = harness({ url: "https://app.maxplayer.ai/account#signup=ada%40example.com" });
  await start(h);
  type(h.q("#su-name"), "Ada");
  h.q<HTMLInputElement>("#su-terms").checked = true;
  submit(h.q("form"));
  await h.until(() => h.screen() === "Check your email", "code screen");
  h.button("Change email or name").click();
  await h.until(() => h.screen() === "Create your account", "edit form");
  assert.equal(h.q<HTMLInputElement>("#su-email").value, "ada@example.com");
  assert.equal(h.q<HTMLInputElement>("#su-name").value, "Ada");
  assert.equal(h.qa("#su-destination").length, 0);
});

test("homepage signup: an invalid hint falls back to an editable email", async () => {
  const h = harness({ url: "https://app.maxplayer.ai/account#signup=not-an-email" });
  await start(h);
  assert.equal(h.q<HTMLInputElement>("#su-email").value, "");
  assert.equal(h.qa("#su-destination").length, 0);
});

test("homepage Sign up opens a blank signup and clears a stale chat hint", async () => {
  const h = harness({ url: "https://app.maxplayer.ai/account#signup=" });
  h.env.doc.cookie = "__Secure-mp-chat=1; Domain=maxplayer.ai; Path=/; Secure";
  await start(h);
  assert.equal(h.q<HTMLInputElement>("#su-email").value, "");
  assert.equal(await cookiesAfterClockTick(h), "");
});

test("homepage sign in skips the welcome screen without creating a key", async () => {
  const h = harness({ url: "https://app.maxplayer.ai/account#signin" });
  await start(h);
  assert.equal(h.env.location.hash, "");
  assert.ok(h.q("#import-nsec"));
  assert.equal(await new KeyStore(h.idb).load(), null);
});

test("app migration: recover locally, then sign in with the file and finish the pending invite", async () => {
  const app = harness({ url: "https://app.maxplayer.ai/#join=" + TOKEN });
  await start(app, takeJoinToken(app.env.location, app.env.history));
  assert.doesNotMatch(app.text(), /account\.maxplayer\.ai/);
  app.button("Sign in").click();
  assert.doesNotMatch(app.text(), /Already used Maxplayer|account\.maxplayer\.ai/);
  assert.ok(app.q("#import-file"));
  assert.equal(app.window.location.hash, "");
  assert.equal(await new KeyStore(app.idb).load(), null);

  const old = harness({ url: LEGACY_ACCOUNT_URL + "#backup" });
  const sk = generateSecretKey();
  const pk = getPublicKey(sk);
  await new KeyStore(old.idb).save({ type: "local", secretKey: sk, savedAt: null });
  await start(old);
  assert.equal(old.q("#npub").textContent, nip19.npubEncode(pk));
  assert.equal(old.downloads.length, 0);
  assert.ok(!old.text().includes(nip19.nsecEncode(sk)));
  old.button("Download backup file").click();
  assert.equal(old.service.calls.length, 0);
  assert.deepEqual(old.navigated, []);
  assert.equal(old.downloads.length, 1);

  app.service.linked.set(pk, { label: "Ada", email: "a@example.com", member: "added" });
  app.relay.members.add(pk);
  const input = app.q<HTMLInputElement>("#import-file");
  const { name, text } = old.downloads[0]!;
  Object.defineProperty(input, "files", { value: [new app.window.File([text], name)] });
  input.dispatchEvent(new app.window.Event("change") as unknown as Event);
  await app.until(() => app.navigated.length > 0, "invite after import");
  assert.deepEqual(app.navigated, ["/chat#" + CHANNEL]);
  assert.equal(getPublicKey(await storedKey(app)), pk);
  assert.equal(getPublicKey(await storedKey(old)), pk);
});

test("app migration: missing and extension keys never offer an export or create a key", async () => {
  for (const key of [null, { type: "extension" as const, pubkey: getPublicKey(generateSecretKey()) }]) {
    const h = harness({ url: LEGACY_ACCOUNT_URL + "#backup" });
    const store = new KeyStore(h.idb);
    if (key) await store.save(key);
    await start(h);
    assert.match(h.text(), key ? /same Nostr extension/ : /No key found/);
    assert.equal(h.qa("button").length, 0);
    assert.equal(h.service.calls.length, 0);
    assert.deepEqual(await store.load(), key);
  }
});

test("app migration: recovery is limited to the old origin and account path", async () => {
  for (const url of ["https://app.maxplayer.ai/account#backup", "https://account.maxplayer.ai.example/account#backup",
    "https://account.maxplayer.ai/#backup", ACCOUNT_URL]) {
    const h = harness({ url });
    await start(h);
    assert.equal(h.screen(), "Welcome to Maxplayer");
    h.button("Sign in").click();
    assert.equal(h.qa('a[href$="#backup"]').length, 0);
  }
});
