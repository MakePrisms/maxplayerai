/**
 * media.ts on its own: the preview cache's byte budget (oldest dropped and revoked first) and the
 * verified download's cutoff when the relay sends more than the message's size (§4.2, §5).
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { sha256 } from "@noble/hashes/sha2.js";
import { bytesToHex } from "@noble/hashes/utils.js";
import { fetchVerified, MismatchError, PreviewCache, type MediaEnv } from "../src/media.ts";

function urls() {
  let n = 0;
  const revoked: string[] = [];
  const media = { createObjectURL: () => "blob:test/" + ++n, revokeObjectURL: (u: string) => void revoked.push(u) } as unknown as MediaEnv;
  return { media, revoked };
}

const blob = (n: number) => new Blob([new Uint8Array(n)]);

test("PreviewCache keeps a byte budget: the least recently used goes first and is revoked", () => {
  const { media, revoked } = urls();
  const cache = new PreviewCache(media, 10);
  const a = cache.put("a", blob(4), "image");
  const b = cache.put("b", blob(4), "image");
  assert.equal(cache.get("a"), a, "touching a makes b the oldest");
  const c = cache.put("c", blob(4), "image");
  assert.deepEqual(revoked, [b]);
  assert.equal(cache.get("b"), undefined);
  assert.deepEqual([cache.get("a"), cache.get("c")], [a, c]);
  assert.deepEqual({ count: cache.size, bytes: cache.bytes }, { count: 2, bytes: 8 });
  assert.equal(cache.put("a", blob(4)), a, "the same key is not stored twice");
  // One entry over the whole budget is kept (it is on screen), everything older goes.
  const big = cache.put("big", blob(25), "image");
  assert.deepEqual(revoked.sort(), [a, b, c].sort());
  assert.equal(cache.get("big"), big);
  assert.equal(cache.bytes, 25);
});

test("PreviewCache keeps a pinned entry (the open lightbox) past the budget until it is unpinned", () => {
  const { media, revoked } = urls();
  const cache = new PreviewCache(media, 8);
  const a = cache.put("a", blob(4));
  cache.pin("a");
  const b = cache.put("b", blob(4));
  const c = cache.put("c", blob(4));
  assert.deepEqual(revoked, [b], "a is the oldest but pinned: b goes");
  cache.unpin("a");
  // Order now a, c: the next store drops a, which is no longer pinned.
  cache.put("d", blob(4));
  assert.deepEqual(revoked, [b, a]);
  assert.equal(cache.get("c"), c);
});

test("PreviewCache: unpinning an entry that held the cache over budget evicts at once", () => {
  const { media, revoked } = urls();
  const cache = new PreviewCache(media, 8);
  const a = cache.put("a", blob(4));
  cache.pin("a");
  const b = cache.put("b", blob(6));
  assert.deepEqual(revoked, [], "a is pinned and b was just stored: over budget for now");
  assert.equal(cache.bytes, 10);
  cache.unpin("a");
  assert.deepEqual(revoked, [a], "the oldest goes as soon as the pin is released");
  assert.equal(cache.bytes, 6);
  assert.equal(cache.get("b"), b);
});

test("PreviewCache drops a type on request and revokes everything on clear", () => {
  const { media, revoked } = urls();
  const cache = new PreviewCache(media, 100);
  const img = cache.put("x", blob(4), "image");
  const still = cache.put("y.thumb", blob(4), "video");
  cache.dropWhere((t) => t === "image");
  assert.deepEqual(revoked, [img]);
  assert.equal(cache.get("y.thumb"), still);
  cache.clear();
  assert.deepEqual(revoked, [img, still]);
  assert.equal(cache.bytes, 0);
});

/** A response whose body arrives in chunks, recording whether the reader cancelled it. */
function streamed(chunks: Uint8Array[]): { fetch: (u: string, i: RequestInit) => Promise<Response>; cancelled: () => boolean; served: () => number } {
  let cancelled = false;
  let served = 0;
  const fetch = async (_u: string, init: RequestInit) => {
    assert.equal(init.redirect, "error");
    assert.equal(init.credentials, "omit");
    let i = 0;
    const body = new ReadableStream<Uint8Array>({
      pull(c) {
        if (i < chunks.length) {
          served++;
          c.enqueue(chunks[i++]!);
        } else c.close();
      },
      cancel() {
        cancelled = true;
      },
    }, { highWaterMark: 0 });
    return new Response(body, { status: 200 });
  };
  return { fetch, cancelled: () => cancelled, served: () => served };
}

test("fetchVerified stops reading as soon as the body runs past the size, and drops it", async () => {
  const bytes = new Uint8Array(30).map((_, i) => i);
  const x = bytesToHex(sha256(bytes.subarray(0, 20)));
  const s = streamed([bytes.subarray(0, 10), bytes.subarray(10, 20), bytes.subarray(20, 30), new Uint8Array(1_000)]);
  await assert.rejects(fetchVerified(s.fetch, "https://relay.example/media/" + x + ".bin", "Nostr x", x, 20), MismatchError);
  assert.ok(s.cancelled(), "the stream is cancelled");
  assert.equal(s.served(), 3, "nothing is read past the chunk that overran");
});

test("fetchVerified: the exact bytes pass with their head; a short body or another hash is a mismatch", async () => {
  const bytes = new TextEncoder().encode("%PDF-1.7 some report body");
  const x = bytesToHex(sha256(bytes));
  const ok = await fetchVerified(streamed([bytes.subarray(0, 5), bytes.subarray(5)]).fetch, "u", "a", x, bytes.length);
  assert.deepEqual(new TextDecoder().decode(ok.head), "%PDF-1.7 some report body");
  assert.equal(ok.parts.length, 2);
  await assert.rejects(fetchVerified(streamed([bytes.subarray(0, 5)]).fetch, "u", "a", x, bytes.length), MismatchError);
  const other = new Uint8Array(bytes);
  other[3] = 0;
  await assert.rejects(fetchVerified(streamed([other]).fetch, "u", "a", x, bytes.length), MismatchError);
});
