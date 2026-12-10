import { test } from "node:test";
import assert from "node:assert/strict";
import { IDBFactory } from "fake-indexeddb";
import { generateSecretKey } from "nostr-tools/pure";
import { KeyStore } from "../src/store.ts";

test("a local key round-trips as raw bytes; markSaved records the time; clear deletes it", async () => {
  const store = new KeyStore(new IDBFactory());
  assert.equal(await store.load(), null);
  const sk = generateSecretKey();
  await store.save({ type: "local", secretKey: sk, savedAt: null });
  const back = await store.load();
  assert.ok(back?.type === "local");
  if (back?.type === "local") {
    assert.deepEqual([...back.secretKey], [...sk]);
    assert.equal(back.savedAt, null);
  }
  await store.markSaved(123);
  assert.equal(((await store.load()) as { savedAt: number }).savedAt, 123);
  await store.clear();
  assert.equal(await store.load(), null);
});

test("an extension key stores only its public key", async () => {
  const store = new KeyStore(new IDBFactory());
  await store.save({ type: "extension", pubkey: "a".repeat(64) });
  assert.deepEqual(await store.load(), { type: "extension", pubkey: "a".repeat(64) });
});
