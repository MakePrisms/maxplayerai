/**
 * The shared cases of spec §7.1 (testdata/web-rules/): the same files the Rust tests read
 * (crates/maxplayer-core/tests/web_rules.rs, crates/maxplayer-registration/tests/web_rules.rs).
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { getEventHash, verifyEvent } from "nostr-tools/pure";
import { hexToBytes } from "@noble/hashes/utils.js";
import { normalizeLabel } from "../src/label.ts";
import { authTemplate, authorizationHeader } from "../src/nip98.ts";
import { localSigner } from "../src/signer.ts";
import { Registration } from "../src/api.ts";

const dir = new URL("../../../testdata/web-rules/", import.meta.url);
const load = (name: string) => JSON.parse(readFileSync(new URL(name, dir), "utf8"));

test("label.json: the page's label rule gives the same answers as the CLI and the service", () => {
  const { cases } = load("label.json");
  assert.ok(cases.length >= 10);
  for (const c of cases) assert.equal(normalizeLabel(c.input), c.label, c.why);
});

test("nip98.json: the page builds the same kind 27235 event (same id) as the CLI", async () => {
  const file = load("nip98.json");
  const signer = localSigner(hexToBytes(file.secret_key));
  for (const c of file.cases) {
    const body = c.body === null ? null : new TextEncoder().encode(c.body);
    const tmpl = authTemplate(c.url, c.method, body, c.created_at, c.nonce);
    const unsigned = { ...tmpl, pubkey: signer.pubkey };
    assert.deepEqual(unsigned.tags, c.expected.tags, c.why);
    assert.equal(unsigned.pubkey, c.expected.pubkey, c.why);
    assert.equal(getEventHash(unsigned), c.expected.id, c.why);
    const signed = await signer.sign(tmpl);
    assert.equal(signed.id, c.expected.id, c.why);
    assert.ok(verifyEvent({ ...signed }), c.why);
  }
});

test("the header is 'Nostr ' + base64 of the event JSON, with a fresh nonce each time", async () => {
  const signer = localSigner(hexToBytes(load("nip98.json").secret_key));
  const decode = (h: string) => JSON.parse(new TextDecoder().decode(Uint8Array.from(atob(h.slice(6)), (ch) => ch.charCodeAt(0))));
  const a = decode(await authorizationHeader(signer, "https://relay.maxplayer.ai/account/status", "GET", null, 1796900001));
  const b = decode(await authorizationHeader(signer, "https://relay.maxplayer.ai/account/status", "GET", null, 1796900001));
  assert.equal(a.kind, 27235);
  assert.deepEqual(a.tags.map((t: string[]) => t[0]), ["u", "method", "nonce"]);
  assert.notEqual(a.tags[2][1], b.tags[2][1]);
  assert.match(a.tags[2][1], /^[0-9a-f]{32}$/);
});

test("Registration sends the body the vectors sign: the link request JSON, byte for byte", async () => {
  const file = load("nip98.json");
  const c = file.cases.find((x: { url: string }) => x.url.endsWith("/account/link/request"));
  let sent: { url: string; body: string; auth: string } | null = null;
  const api = new Registration("https://relay.maxplayer.ai", localSigner(hexToBytes(file.secret_key)), async (url, init) => {
    sent = { url, body: new TextDecoder().decode(init.body as Uint8Array), auth: (init.headers as Record<string, string>).authorization! };
    return new Response(JSON.stringify({ status: "code_sent" }), { status: 200 });
  });
  const want = JSON.parse(c.body);
  await api.linkRequest(want);
  assert.equal(sent!.url, c.url);
  assert.equal(sent!.body, c.body);
});
