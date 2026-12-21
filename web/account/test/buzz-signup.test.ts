// Control: an independently available same-key signer can use normal signup.
// This does not assume Buzz exports a signer or grant execution consent.
import { test } from "node:test";
import assert from "node:assert/strict";
import {
  verifyEvent,
  finalizeEvent,
  generateSecretKey,
  getPublicKey,
  type EventTemplate,
} from "nostr-tools/pure";
import { Registration } from "../src/api.ts";
import { extensionSigner, ExtensionError } from "../src/signer.ts";
import { FakeRelay, FakeService, REG, CHANNEL } from "./fakes.ts";

const form = {
  email: "demo@example.org",
  label: "Demo",
  terms_version: "20261123",
  privacy_version: "20261123",
};
function setup() {
  const service = new FakeService(
    new FakeRelay(),
    () => "https://app.maxplayer.ai/",
  );
  const author = generateSecretKey();
  const mention = finalizeEvent(
    {
      kind: 9,
      created_at: Math.floor(Date.now() / 1000),
      tags: [
        ["h", CHANNEL],
        ["p", getPublicKey(generateSecretKey())],
      ],
      content: "@astra-mp hello",
    },
    author,
  );
  const api = (key: Uint8Array, expected = mention.pubkey) =>
    new Registration(
      REG,
      extensionSigner(
        {
          getPublicKey: async () => getPublicKey(key),
          signEvent: async (t: EventTemplate) => finalizeEvent(t, key),
        },
        expected,
      ),
      service.fetch,
    );
  return { service, author, mention, api };
}

test("existing NIP-07 signer registers the same public key as the Buzz author", async () => {
  const { service, author, mention, api } = setup();
  const account = api(author);
  await account.linkRequest(form);
  const code = service.pendingCode.get(mention.pubkey)!.code;
  service.memberAfterConfirm = ["pending", "added"];
  const linked = await account.linkConfirm(code);
  assert.equal(linked.status, "linked");
  const pending = await account.status();
  assert.ok(pending.registered && pending.relay_member === "pending");
  assert.equal(service.relay.members.has(mention.pubkey), false);
  const status = await account.status();
  assert.ok(status.registered && status.relay_member === "added");
  assert.equal(service.relay.members.has(mention.pubkey), true);
  assert.deepEqual(
    service.calls.map((c) => c.pubkey),
    Array(4).fill(mention.pubkey),
  );
});

test("switching extension keys cannot confirm the original Buzz author's signup", async () => {
  const { service, author, mention, api } = setup();
  await api(author).linkRequest(form);
  const code = service.pendingCode.get(mention.pubkey)!.code;
  await assert.rejects(
    api(generateSecretKey()).linkConfirm(code),
    ExtensionError,
  );
  assert.equal(service.calls.length, 1);
  assert.equal(service.linked.size, 0);
});

test("a valid signed Buzz mention is not HTTP authorization", async () => {
  const { service, mention } = setup();
  const res = await service.fetch(REG + "/account/link/request", {
    method: "POST",
    headers: { authorization: "Nostr " + btoa(JSON.stringify(mention)) },
    body: new TextEncoder().encode(JSON.stringify(form)),
  });
  assert.equal(res.status, 401);
  assert.equal(service.pendingCode.size, 0);
});

// Negative control for the proposed seller-mediated flow. Do not add a route
// accepting this evidence. The email session and Buzz author can be different
// people even when both signatures and a fresh DM challenge are genuine.
test("forwarded DM confirmation cannot link the browser owner's email to the Buzz author", async () => {
  const { service, author, mention, api } = setup();
  const operator = generateSecretKey();
  const browser = api(operator, getPublicKey(operator));
  const operatorKey = getPublicKey(operator);
  const operatorEmail = "operator@example.org";
  await browser.linkRequest({ ...form, email: operatorEmail });
  await browser.linkConfirm(service.pendingCode.get(operatorKey)!.code);
  assert.equal(service.linked.get(operatorKey)?.email, operatorEmail);

  // The operator can request a challenge for a public npub and forward
  // the entire statement. This is not the email verification credential.
  const challenge = crypto.randomUUID();
  const statement = "Link my Buzz identity to Maxplayer: " + challenge;
  const dm = finalizeEvent(
    {
      kind: 9,
      created_at: Math.floor(Date.now() / 1000),
      tags: [["h", CHANNEL], ["-"]],
      content: statement,
    },
    author,
  );
  const wire = JSON.parse(JSON.stringify(dm));
  assert.ok(verifyEvent(wire));
  assert.equal(wire.pubkey, mention.pubkey);
  assert.equal(wire.content, statement);
  assert.notEqual(wire.pubkey, operatorKey);

  const res = await service.fetch(REG + "/account/link/confirm", {
    method: "POST",
    headers: { authorization: "Nostr " + btoa(JSON.stringify(wire)) },
    body: new TextEncoder().encode(JSON.stringify({ code: challenge })),
  });
  assert.equal(res.status, 401);
  assert.equal(service.linked.has(mention.pubkey), false);
  assert.equal(service.relay.members.has(mention.pubkey), false);
});
