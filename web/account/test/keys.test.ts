import { test } from "node:test";
import assert from "node:assert/strict";
import { bytesToHex, hexToBytes } from "@noble/hashes/utils.js";
import { KEY_FILE_TOO_BIG, NCRYPTSEC_REFUSED, NOT_AN_NSEC, NPUB_NOT_NSEC, keyFileName, keyFileText, npubOf, nsecOf, parseKeyFile, parseNsec } from "../src/keys.ts";

// NIP-19's own examples.
const NSEC = "nsec1vl029mgpspedva04g90vltkh6fvh240zqtv9k0t9af8935ke9laqsnlfe5";
const SK = "67dea2ed018072d675f5415ecfaed7d2597555e202d85b3d65ea4e58d2d92ffa";
const NPUB = "npub180cvv07tjdrrgpa0j7j7tmnyl2yr6yr7l8j4s3evf6u64th6gkwsyjh6w6";
const PK = "3bf0c63fcb93463407af97a5e5ee64fa883d107ef9e558472c4eb9aaaefa459d";

test("nsec and npub encode and decode (NIP-19 vectors)", () => {
  assert.equal(nsecOf(hexToBytes(SK)), NSEC);
  assert.equal(npubOf(PK), NPUB);
  const r = parseNsec("  " + NSEC + "\n");
  assert.ok(r.ok);
  if (r.ok) assert.equal(bytesToHex(r.secretKey), SK);
});

test("a wrong checksum, a typo or a truncated nsec is refused", () => {
  const flipped = NSEC.slice(0, -1) + (NSEC.endsWith("5") ? "6" : "5");
  for (const bad of [flipped, NSEC.slice(0, -3), NSEC.replace("vl0", "vlo"), "nsec1", ""]) {
    assert.deepEqual(parseNsec(bad), { ok: false, error: NOT_AN_NSEC }, bad);
  }
});

test("an npub or an ncryptsec is refused with its own message", () => {
  assert.deepEqual(parseNsec(NPUB), { ok: false, error: NPUB_NOT_NSEC });
  const enc = "ncryptsec1qgg9947rlpvqu76pj5ecreduf9jxhselq2nae2kghhvd5g7dgjtcxfqtd67p9m0w57lspw8gsq6yphnm8623nsl8xn9j4jdzz84zm3frztj3z7s35vpzmqf6ksu8r89qk5z2zxfmu5gv8th8wclt0h4p";
  assert.deepEqual(parseNsec(enc), { ok: false, error: NCRYPTSEC_REFUSED });
  assert.equal(NCRYPTSEC_REFUSED, "This is a password-protected backup. Paste the plain nsec.");
});

test("key file: under 1 KiB, first non-blank line is the key", () => {
  const enc = (s: string) => new TextEncoder().encode(s);
  const ok = parseKeyFile(enc("\r\n  \n" + NSEC + "\r\nsome note\n"));
  assert.ok(ok.ok);
  assert.deepEqual(parseKeyFile(enc("hello\n" + NSEC)), { ok: false, error: NOT_AN_NSEC });
  assert.deepEqual(parseKeyFile(enc(NSEC + "\n" + "x".repeat(1024))), { ok: false, error: KEY_FILE_TOO_BIG });
  assert.ok(parseKeyFile(enc(NSEC + "\n" + "x".repeat(1023 - NSEC.length - 1))).ok, "1023 bytes is fine");
  assert.deepEqual(parseKeyFile(enc(NSEC + "\n" + "x".repeat(1024 - NSEC.length - 1))), { ok: false, error: KEY_FILE_TOO_BIG }, "1024 bytes is not under 1 KiB");
  assert.deepEqual(parseKeyFile(enc("ncryptsec1qgg9947rlpvqu76pj5ecreduf9jxhselq2nae2kghhvd5g7dgjtcxfqtd67p9m0w57lspw8gsq6yphnm8623nsl8xn9j4jdzz84zm3frztj3z7s35vpzmqf6ksu8r89qk5z2zxfmu5gv8th8wclt0h4p")), { ok: false, error: NCRYPTSEC_REFUSED });
  assert.deepEqual(parseKeyFile(new Uint8Array([0xff, 0xfe, 0x00])), { ok: false, error: NOT_AN_NSEC });
});

test("the downloaded key file round-trips: its first line is the nsec Buzz imports", () => {
  const sk = hexToBytes(SK);
  const text = keyFileText(sk);
  assert.equal(text.split("\n")[0], NSEC);
  const back = parseKeyFile(new TextEncoder().encode(text));
  assert.ok(back.ok && bytesToHex(back.secretKey) === SK);
  assert.equal(keyFileName(PK), "maxplayer-key-" + NPUB.slice(5, 13) + ".txt");
});
