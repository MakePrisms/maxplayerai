/**
 * The shared cases of spec §7.1 (testdata/web-rules/): the same files the Rust tests read
 * (crates/maxplayer-core/tests/web_rules.rs, crates/maxplayer-registration/tests/web_rules.rs,
 * crates/maxplayer-team/tests/web_rules.rs; attachments.json: docs/specs/web-chat-attachments.md §8).
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { getEventHash, verifyEvent, type Event } from "nostr-tools/pure";
import { hexToBytes } from "@noble/hashes/utils.js";
import { normalizeLabel } from "../src/label.ts";
import { authTemplate, authorizationHeader } from "../src/nip98.ts";
import { localSigner } from "../src/signer.ts";
import { Registration } from "../src/api.ts";
import { allowedTypes, blossomAuth, blossomTemplate, classify, CLASSES, parseImeta, sanitizeFilename } from "../src/attachments.ts";
import { INVITE_PUBKEY, leaveTemplate, memberList, messageTemplate, profileNames, removedChannels, teamList, teamName, validText } from "../src/teams.ts";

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

test("text.json: the page counts message characters as the CLI does (Unicode scalar values)", () => {
  const { cases } = load("text.json");
  assert.ok(cases.length >= 8);
  for (const c of cases) {
    const text = typeof c.text === "string" ? c.text : c.unit.repeat(c.count);
    assert.equal(validText(text), c.ok, c.why);
  }
});

test("team.json: the page's team rules give the CLI's answers, and its team list", () => {
  const file = load("team.json");
  assert.equal(file.invite_pubkey, INVITE_PUBKEY, "the invite key whose messages are dropped");
  const events = file.events as Event[];
  assert.ok(events.length >= 30);
  const { relay, me } = file.keys;
  const want = file.expected;
  assert.deepEqual(Object.fromEntries(profileNames(events)), want.profile_names);
  const channels = new Set<string>();
  for (const e of events) for (const t of e.tags) if (t[0] === "h" || t[0] === "d") channels.add(t[1]!);
  const names: Record<string, string | null> = {};
  const lists: Record<string, Array<[string, string]>> = {};
  for (const c of [...channels].sort()) {
    const n = teamName(events, relay, c);
    if (n !== undefined) names[c] = n;
    const l = memberList(events, relay, c);
    if (l !== undefined) lists[c] = l;
  }
  assert.deepEqual(names, want.team_names);
  assert.deepEqual(lists, want.member_lists);
  assert.deepEqual([...removedChannels(events, relay, me)].sort(), want.removed_channels);
  assert.deepEqual(teamList(events, relay, me).map((t) => ({ channel: t.channel, name: t.name })), want.teams);
});

test("team.json: a relay that ignores the authors filter still cannot list a team for a forged 39000/39002", () => {
  const file = load("team.json");
  const events = file.events as Event[];
  const { relay, me, mallory } = file.keys;
  // As if mallory were the relay: everything mallory signed would count, so the check is on the key.
  const asMallory = teamList(events, mallory, me).map((t) => t.channel);
  assert.ok(asMallory.includes("ffffffff-0000-4000-8000-000000000000"));
  assert.ok(!teamList(events, relay, me).some((t) => t.channel === "ffffffff-0000-4000-8000-000000000000"));
  // A tampered relay event (content changed after signing) does not count either.
  const meta = events.find((e) => e.kind === 39000 && e.pubkey === relay && e.tags.some((t) => t[0] === "d" && t[1]?.startsWith("aaaa")))!;
  const tampered = events.map((e) => (e === meta ? { ...e, tags: e.tags.map((t) => (t[0] === "name" ? ["name", "Phish"] : t)) } : e));
  const a = meta.tags.find((t) => t[0] === "d")![1]!;
  assert.equal(teamName(events, relay, a), "Ops Team");
  assert.equal(teamName(tampered, relay, a), undefined, "its signature no longer checks: no name at all, never Phish");
  assert.ok(!teamList(tampered, relay, me).some((t) => t.channel === a));
});

test("attachments.json imeta: the page reads every imeta as the CLI does (invalid ones never fetched)", () => {
  const { imeta } = load("attachments.json");
  assert.ok(imeta.length >= 30);
  for (const c of imeta) {
    const got = parseImeta(c.fields, c.relay);
    if (c.expected === null) {
      assert.equal(got, null, c.why);
      continue;
    }
    assert.ok(got, c.why);
    const { blurhash: _b, ...rest } = got!;
    assert.deepEqual(rest, c.expected, c.why);
  }
});

test("attachments.json classify: the page's sniff agrees with classify on every case", () => {
  const { classify: cases } = load("attachments.json");
  assert.ok(cases.length >= 25);
  for (const c of cases) {
    const got = classify(hexToBytes(c.hex));
    if ("refused" in c.expected) {
      assert.ok("refused" in got, c.why + ": refused before upload");
      continue;
    }
    assert.ok("class" in got, c.why + ": accepted");
    assert.equal(got.class, c.expected.class, c.why);
    // The page names images and video exactly; other files are left to the relay's sniff.
    if (got.class === "image" || got.class === "video") assert.equal(got.mime, c.expected.mime, c.why);
  }
});

test("attachments.json filenames: sanitize_filename, byte for byte", () => {
  const { filenames } = load("attachments.json");
  assert.ok(filenames.length >= 10);
  for (const c of filenames) assert.equal(sanitizeFilename(c.name), c.expected, c.why);
});

test("attachments.json blossom: the page builds the same kind 24242 (same id) as blossom_auth", async () => {
  const { blossom } = load("attachments.json");
  const signer = localSigner(hexToBytes("02".repeat(32)));
  for (const c of blossom) {
    const tmpl = blossomTemplate(c.verb, c.x, c.relay, c.created_at);
    const unsigned = { ...tmpl, pubkey: signer.pubkey };
    assert.deepEqual(unsigned.tags, c.expected.tags, c.why);
    assert.equal(unsigned.content, c.expected.content, c.why);
    assert.equal(unsigned.kind, c.expected.kind, c.why);
    assert.equal(unsigned.pubkey, c.expected.pubkey, c.why);
    assert.equal(getEventHash(unsigned), c.expected.id, c.why);
    const header = await blossomAuth(signer, c.verb, c.x, c.relay, c.created_at);
    const ev = JSON.parse(new TextDecoder().decode(Uint8Array.from(atob(header.slice(6)), (ch) => ch.charCodeAt(0))));
    assert.ok(header.startsWith("Nostr "));
    assert.equal(ev.id, c.expected.id, c.why);
    assert.ok(verifyEvent(ev), c.why);
  }
});

test("attachments.json setting: the page reads a team's allowed types from its 39000 as the CLI does (no tag: the default)", () => {
  const { setting } = load("attachments.json");
  assert.ok(setting.length >= 8);
  for (const c of setting) {
    const got = allowedTypes({ tags: [["d", "aaaaaaaa-0000-4000-8000-000000000001"], ...c.tags] });
    assert.deepEqual(CLASSES.filter((t) => got.has(t)), c.expected, c.why);
  }
});

test("the kind 9 the page sends is the one maxplayer team send makes: exactly [h, team] and the text", async () => {
  const signer = localSigner(hexToBytes("02".repeat(32)));
  const ev = await signer.sign(messageTemplate("aaaaaaaa-0000-4000-8000-000000000000", "hello", 1796900000));
  assert.equal(ev.kind, 9);
  assert.deepEqual(ev.tags, [["h", "aaaaaaaa-0000-4000-8000-000000000000"]]);
  assert.equal(ev.content, "hello");
  assert.ok(verifyEvent({ ...ev }));
  const leave = await signer.sign(leaveTemplate("aaaaaaaa-0000-4000-8000-000000000000", signer.pubkey, 1796900000));
  assert.equal(leave.kind, 9001);
  assert.deepEqual(leave.tags, [["h", "aaaaaaaa-0000-4000-8000-000000000000"], ["p", signer.pubkey]]);
});
