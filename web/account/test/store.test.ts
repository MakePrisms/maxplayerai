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

test("a key stored as a view into a larger buffer comes back as exactly its 32 bytes", async () => {
  const idb = new IDBFactory();
  const store = new KeyStore(idb);
  const big = new Uint8Array(64);
  for (let i = 0; i < 64; i++) big[i] = i;
  const view = new DataView(big.buffer, 16, 32);
  await store.save({ type: "local", secretKey: view as unknown as Uint8Array, savedAt: null });
  const back = await store.load();
  assert.ok(back?.type === "local");
  if (back?.type === "local") assert.deepEqual([...back.secretKey], [...big.slice(16, 48)]);
});
