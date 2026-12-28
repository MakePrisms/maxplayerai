import { test } from "node:test";
import assert from "node:assert/strict";
import { build } from "esbuild";
import { runInNewContext } from "node:vm";
import { IDBFactory } from "fake-indexeddb";

test("only the pending client gets proof; generic copy, warm/cold navigation and late push after logout", async () => {
  const handlers = {}, posted = [], shown = [], opened = [];
  const origin = "https://app.maxplayer.ai";
  const client = { id: "tab", url: origin + "/chat", postMessage: m => posted.push(m), focus: async () => {} };
  let windows = [client];
  let focused = 0;
  client.focus = async () => { focused++; };
  const indexedDB = new IDBFactory();
  const { outputFiles } = await build({
    entryPoints: ["scripts/chat-worker.js"], bundle: true, write: false,
    define: { __CHAT_SHELL__: '{"version":"a","files":{}}' },
  });
  runInNewContext(outputFiles[0].text, {
    indexedDB, URL, TextEncoder, crypto, setTimeout, clearTimeout,
    self: {
      addEventListener: (name, fn) => { handlers[name] = fn; },
      location: { origin }, registration: { showNotification: async (title, options) => { shown.push({ title, ...options }); } },
      clients: { get: async id => id === client.id ? client : null, matchAll: async () => windows, openWindow: async url => opened.push(url) },
    },
  });
  const { pushState, KeyStore } = await import("../src/store.ts");
  const generation = crypto.randomUUID(), team = crypto.randomUUID(), installation = crypto.randomUUID();
  const push = data => new Promise(resolve => handlers.push({ waitUntil: resolve, data: { json: () => data } }));
  const click = (data, tag) => new Promise(resolve => handlers.notificationclick({ waitUntil: resolve, notification: { data, tag, close() {} } }));
  await pushState(indexedDB, s => { s.pending = { installation, client: "tab", expires: Date.now() + 10000 }; });
  const confirm = { v: 1, reason: "confirm", installation, generation, challenge: "challenge" };
  await push({ ...confirm, installation: crypto.randomUUID() });
  assert.equal(posted.length, 0);
  await push(confirm);
  assert.equal(posted[0].challenge, "challenge");
  assert.equal(shown.at(-1).title, "Maxplayer");
  assert.equal(shown.at(-1).body, "Finish setup in the app.");
  await click(undefined, shown.at(-1).tag);
  assert.equal(focused, 1);
  assert.deepEqual(opened, []);
  assert.ok(!JSON.stringify(shown).includes("challenge"));
  await pushState(indexedDB, s => { delete s.pending; s.active = { generation, token: "token" }; });
  const message = { v: 1, reason: "mention", generation, team, event: "a".repeat(64), body: "private", url: "https://untrusted.test" };
  await push(message);
  const first = shown.at(-1);
  assert.equal(first.title, "Maxplayer");
  assert.equal(first.body, "You were mentioned");
  assert.equal(first.renotify, false);
  assert.ok(!first.tag.includes(team));
  assert.ok(!JSON.stringify(first).includes("private"));
  await push({ ...message, reason: "reply" });
  assert.equal(first.tag, shown.at(-1).tag);
  await click(first.data);
  assert.equal(posted.at(-1).type, "chat-navigate");
  assert.equal((await pushState(indexedDB, s => s.target)).event, message.event);
  windows = [];
  await click(first.data);
  assert.deepEqual(opened, [origin + "/chat#" + team]);
  const rich = { ...message, preview: { team: "Engineering", sender: "Sam", text: "Ship today?" } };
  await push(rich);
  assert.equal(shown.at(-1).body, first.body);
  await pushState(indexedDB, s => { s.active.previewSetting = { revision: 1, enabled: true }; });
  for (const [reason, suffix] of [["mention", " · Mention"], ["reply", " · Reply"], ["message", ""]]) {
    await push({ ...rich, reason });
    const item = shown.at(-1);
    assert.equal(item.title, "Engineering" + suffix);
    assert.equal(item.body, "Sam: Ship today?");
    assert.equal(item.tag, first.tag);
    assert.deepEqual(item.data, first.data);
    assert.equal(item.actions, undefined);
  }
  await push({ ...rich, preview: { ...rich.preview, text: "test\u202e" } });
  assert.equal(shown.at(-1).body, first.body);
  await pushState(indexedDB, s => { s.active.previewSetting = { revision: 2, enabled: false }; });
  await push(rich);
  assert.equal(shown.at(-1).body, first.body);
  await new KeyStore(indexedDB).clear();
  await push(rich);
  assert.equal(shown.at(-1).body, "Open Maxplayer");
  assert.equal(shown.at(-1).title, "Maxplayer");
  assert.equal(shown.at(-1).data, undefined);
  await click(first.data);
  assert.equal(opened.at(-1), origin + "/chat");
});
