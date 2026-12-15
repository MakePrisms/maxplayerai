import { test } from "node:test";
import assert from "node:assert/strict";
import type { Event } from "nostr-tools/pure";
import { Community, LIVE_SECONDS } from "../src/community.ts";

test("community: only current, unambiguous, open and explicitly free announcements qualify", () => {
  const tags = [["d", "maxplayer-seller"], ["takes_payment", "none"], ["rate", "0"], ["accepting", "y"], ["admits_targeted", "open"]];
  const beat = { kind: 30340, id: "b", pubkey: "seller", created_at: 1000, tags } as Event;
  const c = new Community();
  for (const row of tags) c.update({ ...beat, tags: tags.filter(t => t !== row) }, 1000);
  for (const extra of [["rate", "1"], ["takes_payment", "sat"], ["admits_targeted", "named"], ["accepting", "n"]]) {
    for (const base of [tags, tags.filter(t => t[0] !== extra[0])]) {
      const check = new Community();
      check.update({ ...beat, tags: [...base, extra] }, 1000);
      assert.deepEqual(check.keys(1000), []);
    }
  }
  c.update({ ...beat, created_at: 1100 }, 1000);
  assert.deepEqual(c.keys(1000), []);
  c.update({ ...beat, created_at: 1001 }, 1001);
  assert.deepEqual(c.keys(1001), ["seller"]);
  c.update({ ...beat, created_at: 1001, id: "a", tags: [tags[0]!] }, 1001);
  c.update(beat, 1001);
  assert.deepEqual(c.keys(1001), []);
  c.update({ ...beat, created_at: 1002 }, 1002);
  assert.deepEqual(c.keys(1003 + LIVE_SECONDS), []);
});
