import { test } from "node:test";
import assert from "node:assert/strict";
import { generateSecretKey, finalizeEvent, getPublicKey } from "nostr-tools/pure";
import { signIn, profileWithName, NOT_MEMBER } from "../src/relay.ts";
import { localSigner } from "../src/signer.ts";
import { FakeRelay, FakeService, RELAY, CHANNEL } from "./fakes.ts";
import { teamName } from "../src/app.ts";

test("sign-in answers the challenge with a kind 22242 for this relay; a non-member is refused", async () => {
  const relay = new FakeRelay();
  const signer = localSigner(generateSecretKey());
  const refused = await signIn(RELAY, signer, relay.factory);
  assert.deepEqual(refused, { ok: false, reason: NOT_MEMBER, notMember: true });
  relay.members.add(signer.pubkey);
  const ok = await signIn(RELAY, signer, relay.factory);
  assert.ok(ok.ok);
  assert.equal(relay.sockets.at(-1)!.authed, signer.pubkey);
  if (ok.ok) ok.session.close();
});

test("publish waits for the relay's OK; query returns only stored events with a valid signature", async () => {
  const relay = new FakeRelay();
  const sk = generateSecretKey();
  const signer = localSigner(sk);
  relay.members.add(signer.pubkey);
  const good = finalizeEvent({ kind: 0, created_at: 10, tags: [], content: '{"name":"x"}' }, sk);
  relay.events.push(good, { ...good, id: "f".repeat(64), content: "forged" });
  const r = await signIn(RELAY, signer, relay.factory);
  assert.ok(r.ok);
  if (!r.ok) return;
  const got = await r.session.query([{ kinds: [0], authors: [signer.pubkey] }]);
  assert.deepEqual(got.map((e) => e.id), [good.id]);
  assert.deepEqual(await r.session.publish(signer, { kind: 1, created_at: 11, tags: [], content: "hi" }), [true, ""]);
  r.session.close();
});

test("the label becomes kind 0 name only when the key has none; other fields are kept", () => {
  const sk = generateSecretKey();
  assert.deepEqual(JSON.parse(profileWithName(null, "Ada")!.content), { name: "Ada" });
  const withPic = finalizeEvent({ kind: 0, created_at: 5, tags: [["i", "x"]], content: JSON.stringify({ picture: "https://p", about: "hi" }) }, sk);
  const merged = profileWithName(withPic, "Ada")!;
  assert.deepEqual(JSON.parse(merged.content), { picture: "https://p", about: "hi", name: "Ada" });
  assert.deepEqual(merged.tags, [["i", "x"]]);
  assert.ok(merged.created_at > 5);
  const named = finalizeEvent({ kind: 0, created_at: 5, tags: [], content: JSON.stringify({ name: "Buzz name" }) }, sk);
  assert.equal(profileWithName(named, "Ada"), null);
});

test("team name: only a 39000 signed by the relay key from NIP-11 counts, even if the relay ignores the authors filter", async () => {
  const relay = new FakeRelay();
  relay.ignoreAuthors = true;
  const service = new FakeService(relay, () => "");
  const relaySk = generateSecretKey();
  service.relaySelf = getPublicKey(relaySk);
  relay.events.push(finalizeEvent({ kind: 39000, created_at: 5, tags: [["d", CHANNEL], ["name", "Launch crew"], ["private"]], content: "" }, relaySk));
  relay.events.push(finalizeEvent({ kind: 39000, created_at: 9, tags: [["d", CHANNEL], ["name", "Phish"], ["private"]], content: "" }, generateSecretKey()));
  const signer = localSigner(generateSecretKey());
  relay.members.add(signer.pubkey);
  const r = await signIn(RELAY, signer, relay.factory);
  assert.ok(r.ok);
  if (!r.ok) return;
  assert.equal(await teamName(r.session, CHANNEL, { fetch: service.fetch, relayUrl: RELAY }), "Launch crew");
  relay.events.push(finalizeEvent({ kind: 39000, created_at: 11, tags: [["d", CHANNEL], ["name", "Open feed"]], content: "" }, relaySk));
  assert.equal(await teamName(r.session, CHANNEL, { fetch: service.fetch, relayUrl: RELAY }), null, "the newest 39000 has no private tag: not a team");
  relay.events.push(finalizeEvent({ kind: 39000, created_at: 12, tags: [["d", CHANNEL], ["name", "<b>bad</b>"], ["private"]], content: "" }, relaySk));
  assert.equal(await teamName(r.session, CHANNEL, { fetch: service.fetch, relayUrl: RELAY }), null, "a name that fails the label rule is not shown");
  r.session.close();
});
