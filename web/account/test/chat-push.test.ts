import { Window as TestWindow } from "happy-dom";
import { afterEach, beforeEach, test } from "node:test";
import assert from "node:assert/strict";
import { IDBFactory } from "fake-indexeddb";
import { generateSecretKey } from "nostr-tools/pure";
import { localSigner } from "../src/signer.ts";
import { KeyStore, pushState, pendingProof, drainPush } from "../src/store.ts";
import { ChatPush, registerPush, reportFocus, supportHint } from "../src/chat-push.ts";
import { payloadHash } from "../src/nip98.ts";

const key = { enabled: true, previews: true, key_id: "v1", key: Buffer.from([4, ...new Uint8Array(64)]).toString("base64url") };
const generation = crypto.randomUUID();
const team = crypto.randomUUID();
const signer = localSigner(generateSecretKey());
const ctx = {
  epoch: 0, signer, relay: "https://relay.maxplayer.ai", standalone: false,
  current: () => team, teams: () => [team], atLatest: () => true, navigate() {}, signedOut() {}, opening() {}, closed() {},
};

const globals = ["navigator", "indexedDB", "Notification", "fetch", "window", "document", "PushManager", "ServiceWorkerRegistration"];
const original = new Map<string, PropertyDescriptor | undefined>();
beforeEach(() => {
  for (const name of globals) original.set(name, Object.getOwnPropertyDescriptor(globalThis, name));
});
afterEach(() => {
  for (const [name, descriptor] of original) {
    if (descriptor) Object.defineProperty(globalThis, name, descriptor);
    else Reflect.deleteProperty(globalThis, name);
  }
});

function browser(deliver?: (installation: string) => Promise<void>) {
  const db = new IDBFactory();
  const sw = new EventTarget();
  let sub: object | undefined;
  let closed = false;
  const reg = {
    active: new EventTarget(),
    getNotifications: async () => [{ close() { closed = true; } }],
    pushManager: {
      getSubscription: async () => sub,
      subscribe: async (opts: PushSubscriptionOptions) => {
        assert.equal(opts.userVisibleOnly, true);
        return sub = {
          unsubscribe: async () => { sub = undefined; return true; },
          toJSON: () => ({ endpoint: "https://push.invalid/test", keys: { auth: "secret", p256dh: "public" } }),
        };
      },
    },
  } as unknown as ServiceWorkerRegistration;
  Object.assign(sw, { getRegistration: async () => reg });
  Object.defineProperty(globalThis, "navigator", { configurable: true, value: { serviceWorker: sw } });
  Object.assign(globalThis, { indexedDB: db, Notification: { permission: "granted" } });
  const calls: { path: string; body: Record<string, unknown> }[] = [];
  let offline = false;
  let mismatch = false;
  globalThis.fetch = async (input, init) => {
    const path = String(input).split("/").at(-1)!;
    const body = JSON.parse(String(init?.body));
    calls.push({ path, body });
    if (offline) throw Error();
    const auth = new Headers(init?.headers).get("Authorization");
    if (path === "focus" || path === "revoke") {
      assert.equal(auth, null);
      return Response.json({ ok: true });
    }
    const tags = JSON.parse(Buffer.from(auth!.slice(6), "base64").toString()).tags;
    assert.deepEqual(tags.slice(0, 3), [
      ["u", ctx.relay + input], ["method", "POST"], ["payload", payloadHash(new TextEncoder().encode(String(init?.body)))],
    ]);
    if (path === "register") {
      assert.deepEqual(body.teams, [team]);
      assert.equal(body.all_messages, true);
      if (deliver) await deliver(String(body.installation));
      else sw.dispatchEvent(Object.assign(new Event("message"), { source: reg.active, data: {
        type: "chat-confirm", installation: body.installation, generation, challenge: "proof",
      } }));
      return Response.json({ generation: mismatch ? crypto.randomUUID() : generation });
    }
    assert.deepEqual(body, { generation, challenge: "proof" });
    return Response.json({ generation, token: "revoke", focus_token: "focus", revision: 1, modes: { [team]: "muted" } });
  };
  return { db, reg, calls, closed: () => closed, offline: (v: boolean) => { offline = v; }, mismatch: () => { mismatch = true; } };
}

test("iOS outside standalone has install instructions, other unsupported clients can still chat", () => {
  assert.match(supportHint({ userAgent: "iPhone" } as Navigator, false), /Add to Home Screen/);
  assert.match(supportHint({ userAgent: "iPhone" } as Navigator, true), /still use chat/);
});

test("previews start on only with relay support and can be disabled before registering", async () => {
  for (const [supported, choice, expected] of [[true, undefined, true], [true, false, false], [undefined, undefined, false]] as const) {
    const b = browser();
    await registerPush(ctx, b.reg, { ...key, previews: supported }, "client", choice);
    assert.equal(b.calls.find(c => c.path === "register")!.body.previews, expected);
  }
});

test("worker proof before register returns, NIP-98 exact bytes, focus ownership, offline sign-out and retry", async () => {
  const b = browser();
  const confirmed = await registerPush(ctx, b.reg, key, "client");
  assert.equal(confirmed.modes[team], "muted");
  assert.equal(JSON.stringify(await pushState(b.db, s => s)).includes("secret"), false);
  await reportFocus("a", generation, team);
  await reportFocus("b", generation, team);
  await reportFocus("a", generation, null);
  await reportFocus("b", generation, null);
  assert.deepEqual(b.calls.filter(c => c.path === "focus").map(c => c.body.team), [team, team, null]);
  b.offline(true);
  await new KeyStore(b.db).clear();
  await drainPush(b.db);
  const state = await pushState(b.db, s => s);
  assert.equal(state.active, undefined);
  assert.deepEqual(state.revoke, [{ generation, token: "revoke" }]);
  assert.equal(b.closed(), true);
  assert.equal(await b.reg.pushManager.getSubscription(), undefined);
  b.offline(false);
  await drainPush(b.db);
  for (let i = 0; i < 20 && await pushState(b.db, s => s.revoke.length); i++) await new Promise(r => setTimeout(r, 5));
  assert.deepEqual(await pushState(b.db, s => s.revoke), []);
  await assert.rejects(registerPush(ctx, b.reg, key, "old tab"));
});

test("installed app confirms from the worker without a window or message, before or after register returns", async () => {
  const { build } = await import("esbuild");
  const { runInNewContext } = await import("node:vm");
  const { outputFiles } = await build({
    entryPoints: ["scripts/chat-worker.js"], bundle: true, write: false,
    define: { __CHAT_SHELL__: '{"version":"test","files":{}}' },
  });
  for (const late of [false, true]) {
    let push!: (event: object) => void;
    const shown: string[] = [];
    let done!: Promise<void>;
    const b = browser(async installation => {
      const notify = () => new Promise<void>(resolve => push({
        waitUntil: resolve,
        data: { json: () => ({ v: 1, reason: "confirm", installation, generation, challenge: "proof" }) },
      }));
      if (late) done = new Promise<void>(resolve => setTimeout(() => resolve(notify()), 50));
      else {
        done = notify();
        for (let i = 0; i < 100 && !await pushState(b.db, s => s.pending?.proof); i++) await new Promise(r => setTimeout(r, 5));
      }
    });
    runInNewContext(outputFiles[0]!.text, {
      indexedDB: b.db, URL, TextEncoder, crypto, setTimeout, clearTimeout,
      self: {
        addEventListener(name: string, handler: typeof push) { if (name === "push") push = handler; },
        registration: { showNotification: async (title: string, opts: NotificationOptions) => { shown.push(title, opts.body!); } },
        clients: { get: async () => undefined },
      },
    });
    const result = await registerPush({ ...ctx, standalone: true }, b.reg, key, "client");
    assert.equal(result.generation, generation);
    await done;
    assert.deepEqual(shown, ["Maxplayer", "Notifications now enabled!"]);
    assert.deepEqual(b.calls.map(c => c.path), ["register", "confirm"]);
    assert.equal(await pushState(b.db, s => s.pending), undefined);
  }
});

test("pending proof cannot cross tabs, attempts, account changes or expiry", async () => {
  const db = new IDBFactory();
  const proof = { generation, challenge: "proof" };
  await pushState(db, s => { s.pending = { installation: "first", client: "tab", expires: Date.now() + 60000, proof }; });
  assert.deepEqual(await pendingProof(db, "first", "tab", 0), proof);
  await assert.rejects(pendingProof(db, "first", "other", 0));
  await assert.rejects(pendingProof(db, "next", "tab", 0));
  await assert.rejects(pendingProof(db, "first", "tab", 1));
  await pushState(db, s => { s.pending!.expires = Date.now() - 1; });
  await assert.rejects(pendingProof(db, "first", "tab", 0));
  await new KeyStore(db).clear();
  assert.equal(await pushState(db, s => s.pending), undefined);
});

test("a mismatched challenge and a refusing extension both leave the installation off", async () => {
  const b = browser();
  b.mismatch();
  await assert.rejects(registerPush(ctx, b.reg, key, "client"));
  assert.deepEqual(b.calls.map(c => c.path), ["register"]);
  await drainPush(b.db);
  await assert.rejects(registerPush({ ...ctx, signer: { ...signer, kind: "extension", sign: async () => { throw Error("refused"); } } }, b.reg, key, "client"));
  await drainPush(b.db);
  assert.equal(await pushState(b.db, s => s.active ?? s.pending), undefined);
  assert.equal(await b.reg.pushManager.getSubscription(), undefined);
});

test("a failed key lookup still shows the menu item, so its Retry can be reached", async () => {
  browser();
  const win = new TestWindow();
  Object.assign(globalThis, { window: win, document: win.document });
  let reply = () => new Response(null, { status: 503 });
  globalThis.fetch = async () => reply();
  const ui = new ChatPush(ctx);
  const until = async (ok: () => boolean) => {
    for (let i = 0; i < 200 && !ok(); i++) await new Promise(r => setTimeout(r, 5));
    assert.ok(ok(), document.body.textContent!);
  };
  const retry = () => [...document.querySelectorAll("button")].find(el => el.textContent === "Retry");
  try {
    assert.equal(ui.button.hidden, true);
    await until(() => !!retry());
    assert.equal(ui.button.hidden, false);
    assert.ok(ui.guide.hidden);
    reply = () => Response.json({ enabled: false });
    retry()!.click();
    await until(() => ui.button.hidden);
    assert.ok(ui.guide.hidden);
  } finally { ui.stop(); }
});

test("the menu closes before the dialog opens, and hears when it closes", () => {
  browser();
  const win = new TestWindow();
  Object.assign(globalThis, { window: win, document: win.document });
  const seen: string[] = [];
  const open = () => !!document.querySelector("dialog")!.open;
  const ui = new ChatPush({ ...ctx, opening: () => seen.push("opening " + open()), closed: () => seen.push("closed " + open()) });
  try {
    ui.button.click();
    assert.ok(open());
    document.querySelector<HTMLElement>(".push-close")!.click();
    assert.deepEqual(seen, ["opening false", "closed false"]);
  } finally { ui.stop(); }
});

test("the Home Screen guide stays dismissed across teams and reloads, but not for another account", async () => {
  browser();
  const win = new TestWindow();
  Object.assign(globalThis, { window: win, document: win.document });
  Object.assign(navigator, { userAgent: "iPhone" });
  Reflect.deleteProperty(globalThis, "Notification");
  globalThis.fetch = async () => Response.json(key);
  for (const [index, account] of [signer, signer, localSigner(generateSecretKey())].entries()) {
    const ui = new ChatPush({ ...ctx, signer: account, current: () => index ? "another-team" : team });
    try {
      ui.teamsDiscovered(true);
      for (let i = 0; i < 200 && ui.button.hidden; i++) await new Promise(r => setTimeout(r, 5));
      assert.equal(ui.button.hidden, false);
      assert.equal(ui.guide.hidden, index === 1);
      assert.equal(ui.guide.querySelector("button")!.textContent, "Set up notifications");
      if (index === 2) {
        win.dispatchEvent(new win.StorageEvent("storage", {
          key: "maxplayer-chat.push-dismissed." + account.pubkey, newValue: "1",
        }));
        assert.ok(ui.guide.hidden);
      }
      if (index !== 0) continue;
      ui.guide.querySelector("button")!.click();
      assert.ok(document.querySelector("dialog")!.open);
      assert.match(document.body.textContent!, /Add to Home Screen.*Enable notifications/);
      document.querySelector("dialog")!.close();
      ui.guide.querySelector<HTMLButtonElement>("[aria-label='Dismiss notification guide']")!.click();
      ui.opened();
      assert.ok(ui.guide.hidden);
      ui.button.click();
      assert.ok(document.querySelector("dialog")!.open);
    } finally { ui.stop(); }
  }
});

test("when storage is unavailable the notification guide can still be dismissed in this tab", async () => {
  browser();
  const win = new TestWindow();
  Object.defineProperty(win, "localStorage", { get() { throw new Error("blocked"); } });
  Object.assign(globalThis, { window: win, document: win.document });
  Object.assign(navigator, { userAgent: "iPhone" });
  Reflect.deleteProperty(globalThis, "Notification");
  globalThis.fetch = async () => Response.json(key);
  const ui = new ChatPush(ctx);
  try {
    ui.teamsDiscovered(true);
    for (let i = 0; i < 200 && ui.guide.hidden; i++) await new Promise(r => setTimeout(r, 5));
    assert.equal(ui.guide.hidden, false);
    ui.guide.querySelector<HTMLButtonElement>(".push-close")!.click();
    ui.opened();
    assert.ok(ui.guide.hidden);
  } finally { ui.stop(); }
});

test("permission only on click, dismissal stays off, retry after grant skips prompt, mute survives conflict", async () => {
  const b = browser();
  const win = new TestWindow();
  let prompts = 0;
  let outcome: NotificationPermission = "default";
  const permission = {
    permission: "default" as NotificationPermission,
    requestPermission: async () => { prompts++; return permission.permission = outcome; },
  };
  Object.assign(globalThis, {
    window: win, document: win.document, Notification: permission, PushManager: class {},
    ServiceWorkerRegistration: class { showNotification() {} },
  });
  Object.assign(navigator.serviceWorker, { ready: Promise.resolve(b.reg) });
  Object.assign(b.reg.active!, { postMessage: (_: string, ports: MessagePort[]) => ports[0]!.postMessage("client") });
  const send = globalThis.fetch;
  let fail = true;
  let writes = 0;
  const second = crypto.randomUUID();
  let current = team;
  const defaults: unknown[] = [];
  globalThis.fetch = async (path, options) => {
    if (String(path).endsWith("/key")) return Response.json(key);
    if (String(path).endsWith("/register") && fail) {
      fail = false;
      return new Response(null, { status: 502 });
    }
    if (String(path).endsWith("/settings")) {
      const data = JSON.parse(String(options!.body));
      if (data.team === second) {
        defaults.push(data);
        if (defaults.length === 1) return new Response(null, { status: 503 });
        return Response.json({ revision: 2, modes: { [team]: "muted", [second]: "all" } });
      }
      if (data.team) {
        writes++;
        return new Response(null, { status: 409 });
      }
      return Response.json({ revision: 2, modes: { [team]: "muted" } });
    }
    return send(path, options);
  };
  const ui = new ChatPush({ ...ctx, current: () => current, teams: () => current === team ? [team] : [team, second] });
  const button = (text: string) => [...document.querySelectorAll("button")].find(el => el.textContent === text);
  const wait = async (text: string) => {
    for (let i = 0; i < 200 && (!button(text) || button(text)!.disabled); i++) await new Promise(r => setTimeout(r, 5));
    assert.ok(button(text), document.body.textContent!);
    return button(text)!;
  };
  try {
    ui.show();
    for (let i = 0; i < 200 && !document.body.textContent!.includes("Loading your teams"); i++) await new Promise(r => setTimeout(r, 5));
    assert.match(document.body.textContent!, /Loading your teams/);
    assert.equal(button("Enable notifications"), undefined);
    ui.teamsDiscovered(false);
    assert.ok(ui.guide.hidden);
    assert.equal(button("Enable notifications"), undefined);
    ui.teamsDiscovered(true);
    assert.equal(ui.guide.hidden, false);
    for (const prior of ["denied", "granted", "default"] as const) {
      permission.permission = prior;
      win.dispatchEvent(new win.Event("focus"));
      assert.equal(ui.guide.hidden, prior !== "default");
    }
    document.querySelector("dialog")!.close();
    ui.guide.querySelector("button")!.click();
    assert.ok(document.querySelector("dialog")!.open);
    assert.match(document.body.textContent!, /select Allow/);
    const enable = await wait("Enable notifications");
    assert.match(document.body.textContent!, /all messages/);
    assert.match(document.body.textContent!, /lock screen/);
    assert.equal(document.querySelector("select")?.value, "on");
    assert.equal(prompts, 0);
    enable.click();
    assert.equal(prompts, 1);
    assert.ok(ui.guide.hidden);
    assert.equal(document.querySelector("strong")?.textContent, "Off");
    outcome = "granted";
    (await wait("Enable notifications")).click();
    await wait("Retry");
    assert.match(document.body.textContent!, /Could not send the setup notification/);
    button("Retry")!.click();
    await wait("Disable notifications");
    assert.equal(button("Send test notification"), undefined);
    assert.match(document.body.textContent!, /Notifications now enabled!/);
    assert.equal(document.querySelector("[autofocus]")?.id, "push-title");
    assert.equal(document.querySelector(".push-team select")?.parentElement?.tagName, "LABEL");
    document.querySelector<HTMLButtonElement>(".push-close")!.click();
    assert.equal(document.querySelector("dialog")?.open, false);
    ui.show();
    assert.equal(prompts, 2);
    assert.equal(document.querySelector("strong")?.textContent, "On");
    assert.equal(button("Apply default to all teams"), undefined); // Legacy relay
    current = second;
    ui.opened();
    await wait("Retry");
    assert.deepEqual(defaults, [{ generation, team: second, mode: "all", revision: 1 }]);
    assert.equal(document.querySelector("select")!.value, "");
    assert.match(document.body.textContent!, /Not enabled for this team/);
    assert.match(ui.button.textContent!, /Not saved/);
    ui.opened();
    assert.equal(defaults.length, 1);
    button("Retry")!.click();
    await wait("Disable notifications");
    assert.equal(button("Send test notification"), undefined);
    assert.equal(document.querySelector("select")!.value, "all");
    assert.equal(defaults.length, 2);
    current = team;
    ui.opened();
    ui.show();
    assert.equal(document.querySelector("strong")?.textContent, "On");
    const select = document.querySelector("select")!;
    assert.equal(select.value, "muted");
    select.value = "all";
    select.dispatchEvent(new win.Event("change") as unknown as Event);
    await wait("Retry");
    assert.equal(writes, 1);
    assert.equal(document.querySelector("select")?.value, "muted");
    assert.match(document.body.textContent!, /not saved/i);
    (await wait("Disable notifications")).click();
    await wait("Enable notifications");
    const legacy = globalThis.fetch;
    const edits: unknown[] = [];
    let accept = false;
    let prompt = "";
    Object.assign(win, { confirm: (message: string) => { prompt = message; return accept; } });
    let revision = 1;
    let defaultMode = "all";
    let previews = true;
    const modes: Record<string, string> = { [team]: "muted" };
    let reads = 0;
    let dropResponse = false;
    globalThis.fetch = async (url, opts) => {
      if (String(url).endsWith("/confirm")) {
        const data = await (await legacy(url, opts)).json();
        return Response.json({ ...data, previews, default_mode: "all" });
      }
      if (!String(url).endsWith("/settings")) return legacy(url, opts);
      const data = JSON.parse(String(opts!.body));
      if (data.revision !== undefined) {
        if (data.revision !== revision) return new Response(null, { status: 409 });
        edits.push(data);
        revision++;
        if (typeof data.previews === "boolean") previews = data.previews;
        if (data.default_mode) defaultMode = data.default_mode;
        if (data.apply_all) for (const id of Object.keys(modes)) modes[id] = defaultMode;
        if (dropResponse) return new Response(null, { status: 503 });
      } else reads++;
      return Response.json({ revision, previews, default_mode: defaultMode, modes });
    };
    (await wait("Enable notifications")).click();
    const bulk = "Apply default to all teams";
    await wait(bulk);
    assert.equal((await pushState(indexedDB, s => s.active?.previewSetting))?.enabled, true);
    const picker = document.querySelectorAll("select")[1]!;
    assert.equal(picker.value, "all");
    picker.value = "mentions";
    picker.dispatchEvent(new win.Event("change") as unknown as Event);
    (await wait(bulk)).click();
    await wait(bulk);
    assert.match(prompt, /Mentions & replies/);
    assert.match(document.body.textContent!, /Default saved/);
    assert.deepEqual(edits, [{ generation, revision: 1, default_mode: "mentions" }]);
    assert.equal(document.querySelector("select")?.value, "muted");
    // A join on a different device advances the server revision.
    modes[second] = defaultMode;
    revision++;
    current = second;
    ui.opened();
    ui.show();
    await wait(bulk);
    assert.equal(document.querySelector("select")?.value, "mentions");
    assert.equal(reads, 1);
    assert.equal(edits.length, 1);
    current = team;
    ui.opened();
    ui.show();
    accept = true;
    (await wait(bulk)).click();
    await wait(bulk);
    assert.deepEqual(edits[1], { generation, revision: 3, apply_all: true });
    assert.equal(document.querySelector("select")?.value, "mentions");
    defaultMode = "muted";
    revision++;
    (await wait(bulk)).click();
    await wait(bulk);
    assert.match(document.body.textContent!, /Settings refreshed/);
    assert.equal(edits.length, 2);
    assert.equal(document.querySelectorAll("select")[1]?.value, "muted");
    dropResponse = true;
    (await wait(bulk)).click();
    (await wait("Retry")).click();
    await wait(bulk);
    assert.equal(reads, 3);
    assert.equal(edits.length, 3);
    assert.equal(document.querySelector("select")?.value, "muted");
    dropResponse = false;
    for (const enabled of [false, true]) {
      const preview = document.querySelectorAll("select")[2]!;
      assert.equal(preview.value, enabled ? "off" : "on");
      preview.value = enabled ? "on" : "off";
      preview.dispatchEvent(new win.Event("change") as unknown as Event);
      await wait(bulk);
      assert.deepEqual(edits.at(-1), { generation, revision: revision - 1, previews: enabled });
      assert.equal((await pushState(indexedDB, s => s.active?.previewSetting))?.enabled, enabled);
    }
    globalThis.fetch = legacy;
    (await wait("Disable notifications")).click();
    await wait("Enable notifications");
    outcome = "denied";
    permission.permission = "default";
    button("Enable notifications")!.click();
    for (let i = 0; i < 100 && !document.body.textContent!.includes("Blocked"); i++) await new Promise(r => setTimeout(r, 5));
    assert.match(document.body.textContent!, /site settings/);
    assert.equal(button("Enable notifications"), undefined);
  } finally {
    ui.stop();
    await win.happyDOM.close();
  }
});

test("account replacement during confirm cannot resurrect the binding or affect a second device", async () => {
  const b = browser();
  const other = new IDBFactory();
  await pushState(other, s => {
    s.active = { generation: "other", owner: signer.pubkey, token: "other", focus_token: "", key_id: "", fingerprint: "" };
  });
  const post = globalThis.fetch;
  globalThis.fetch = async (input, init) => {
    const response = await post(input, init);
    if (String(input).endsWith("/confirm")) {
      await new KeyStore(b.db).save({ type: "local", secretKey: generateSecretKey(), savedAt: null });
    }
    return response;
  };
  await assert.rejects(registerPush(ctx, b.reg, key, "client"));
  await drainPush(b.db);
  assert.equal(await pushState(b.db, s => s.active ?? s.pending), undefined);
  assert.equal(await b.reg.pushManager.getSubscription(), undefined);
  assert.ok(b.calls.some(c => c.path === "revoke" && c.body.token === "revoke"));
  assert.equal(await pushState(other, s => s.active?.generation), "other");
});
