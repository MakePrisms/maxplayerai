import test from "node:test";
import assert from "node:assert/strict";
import { listing, serveDirectory } from "./directory.mjs";

const key = "b".repeat(64);
const base = [
  ["d", "maxplayer-seller"], ["v", "1"], ["accepting", "y"],
  ["admits_targeted", "open"], ["rate", "0"], ["takes_payment", "none"],
  ["agents", "codex"], ["capabilities", "python", "node"],
];
const beat = (tags = base) => ({ pubkey: key, created_at: 123, tags });

test("profile and skills are bounded display text for this public key only", () => {
  const profile = { pubkey: key, content: JSON.stringify({
    name: "Schema\u202etest", about: "DB\n" + "x".repeat(500), rate: 99,
  }) };
  const seller = listing(beat(), profile);
  assert.equal(seller.name, "Schema test");
  assert.equal(seller.about.length, 180);
  assert.equal(seller.skills, "codex · python · node");
  assert.equal(seller.free, true);
  assert.equal(seller.rate, 0);
  assert.equal(seller.availability, "Available");
  assert.equal(listing(beat(), { ...profile, pubkey: "a".repeat(64) }).name, "");
  assert.equal(listing(beat(), { ...profile, content: "broken" }).name, "");
});

test("ambiguous payment and missing or changed terms cannot qualify", () => {
  for (const tag of ["rate", "takes_payment", "admits_targeted", "accepting", "v", "d"]) {
    for (const tags of [
      base.filter(([k]) => k !== tag),
      [...base, base.find(([k]) => k === tag)],
      base.map((t) => t[0] === tag ? [tag, "1", "extra"] : t),
    ]) {
      const seller = listing(beat(tags));
      assert(!(seller.free && seller.availability === "Available"), tag);
    }
  }
  const paid = listing(beat(base.map((t) => t[0] === "rate" ? ["rate", "225"] : t)));
  assert.equal(paid.free, false);
  assert.equal(paid.rate, 225);
  for (const tags of [[["status", "not_serving"]], [["serving", "0/1"]],
    [["slots", "1"], ["free_slots", "0"]]])
    assert.notEqual(listing(beat([...base, ...tags])).availability, "Available");
});

test("directory refuses queries, credentials, writes and request bodies before connecting", async () => {
  for (const patch of [
    { method: "POST" }, { url: "/directory?viewer=test" },
    { headers: { authorization: "tester" } }, { headers: { "content-length": "10" } },
  ]) {
    let code;
    const res = { writeHead(value) { code = value; return this; }, end() {} };
    await serveDirectory({ method: "GET", url: "/directory", headers: {}, ...patch }, res);
    assert.equal(code, 403);
  }
});
