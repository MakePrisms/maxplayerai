import test from "node:test";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { finalizeEvent, generateSecretKey, verifyEvent } from "nostr-tools/pure";
import { directoryReader } from "./directory-direct.mjs";

test("direct reads sign only fixed POSTs; unverified sellers never select profile authors", async () => {
  const now = Math.floor(Date.now() / 1000);
  const key = generateSecretKey();
  const sign = (patch, secret = key) => finalizeEvent({
    created_at: now, kind: 30340, content: "", tags: [["d", "maxplayer-seller"]], ...patch,
  }, secret);
  const beat = sign({ tags: [["d", "maxplayer-seller"], ["rate", "35"]] });
  const replies = [[
    beat, sign({ created_at: now - 2 }),
    { ...sign({}, generateSecretKey()), content: "forged" },
    sign({ kind: 0 }, generateSecretKey()),
    sign({ tags: [["d", "other"]] }, generateSecretKey()),
    sign({ created_at: now + 300 }, generateSecretKey()),
    sign({ created_at: now - 86410 }, generateSecretKey()),
  ], [sign({ kind: 0, content: '{"name":"Example"}' })]];
  const authKeys = new Set();
  let calls = 0;
  const reader = directoryReader({
    async request({ url, headers, method, body }) {
      assert.equal(url, "https://relay.maxplayer.ai/query");
      assert.equal(method, "POST");
      assert.deepEqual(Object.keys(headers).sort(), ["Authorization", "Content-Type"]);
      assert.ok(headers.Authorization.startsWith("Nostr "));
      assert.ok(headers.Authorization.length < 1024);
      const auth = JSON.parse(atob(headers.Authorization.slice(6)));
      assert.ok(verifyEvent(auth));
      assert.equal(auth.kind, 27235);
      assert.equal(auth.content, "");
      assert.deepEqual(auth.tags, [
        ["u", url], ["method", "POST"],
        ["payload", createHash("sha256").update(body).digest("hex")],
      ]);
      authKeys.add(auth.pubkey);
      const [filter] = JSON.parse(body);
      if (!calls) assert.ok(Math.abs(filter.since - (now - 86400)) <= 5);
      assert.deepEqual(JSON.parse(body), [calls ?
        { kinds: [0], authors: [beat.pubkey], limit: 1 } :
        { kinds: [30340], "#d": ["maxplayer-seller"], since: filter.since, limit: 100 }]);
      return { status: 200, body: JSON.stringify(replies[calls++]) };
    },
  });
  assert.equal(calls, 0);
  const read = reader.read();
  assert.equal(reader.read(), read);
  const { sellers } = await read;
  assert.equal(sellers.length, 1);
  assert.equal(sellers[0].name, "Example");
  assert.equal(sellers[0].rate, 35);
  assert.equal(authKeys.size, 2);
  await assert.rejects(reader.read(), /wait/);
  assert.equal(calls, 2);
});

test("direct reads fail closed without a secure random source", async (t) => {
  let calls = 0;
  t.mock.getter(globalThis, "crypto", () => undefined);
  const reader = directoryReader({ request() { calls++; } });
  await assert.rejects(reader.read(), /Secure randomness/);
  assert.equal(calls, 0);
});

test("malformed, oversized and rejected reads stop and are throttled", async () => {
  for (const reply of [
    { status: 429, body: "[]" }, { status: 200, body: "{}" },
    { status: 200, body: " ".repeat(2 ** 20) + "[]" },
    { status: 200, body: JSON.stringify(Array(101).fill(null)) },
  ]) {
    let calls = 0;
    const reader = directoryReader({ request() { calls++; return reply; } });
    await assert.rejects(reader.read());
    await assert.rejects(reader.read(), /wait/);
    assert.equal(calls, 1);
  }
});
