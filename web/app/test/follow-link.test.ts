import assert from "node:assert/strict";
import test from "node:test";
import { followAgentLine, followLink, followOwnerNpub } from "../src/site/follow-link.js";

const UUID = "93f1b02d-f8ac-4dea-aae0-576e6d9d5ee8";
const OWNER_HEX = "5b298ab6c880322489d638b1923ebd299c98b50156f09681f17990edb7c8807e";
const OWNER_NPUB = "npub1tv5c4dkgsqezfzwk8zcey04a9xwf3dgp2mcfdq030xgwmd7gsplqej4hjm";

test("followLink accepts canonical /follow/<uuid>/<owner> paths and rejects invalid paths/checksums", () => {
  assert.equal(followLink("https://www.maxplayer.ai", `/follow/${UUID}/${OWNER_HEX}`), `https://www.maxplayer.ai/follow/${UUID}/${OWNER_HEX}`);
  assert.equal(followLink("https://www.maxplayer.ai", `/follow/${UUID}/${OWNER_HEX}/`), `https://www.maxplayer.ai/follow/${UUID}/${OWNER_HEX}`);
  assert.equal(followLink("https://www.maxplayer.ai", `/follow/${UUID}/${OWNER_NPUB}`), `https://www.maxplayer.ai/follow/${UUID}/${OWNER_NPUB}`);
  const badNpub = `${OWNER_NPUB.slice(0, -1)}q`;
  for (const path of [
    "/follow-invite",
    "/follow/",
    `/follow/${UUID}`,
    `/follow/${UUID}/short`,
    `/follow/${UUID}/${badNpub}`,
    `/follow/NOT-A-UUID/${OWNER_HEX}`,
    `/follow/${UUID}/${OWNER_HEX}/extra`,
    `/x/follow/${UUID}/${OWNER_HEX}`,
    `/follow/${UUID}/<script>`,
  ]) {
    assert.equal(followLink("https://www.maxplayer.ai", path), null, path);
  }
});

test("followOwnerNpub resolves canonical npub from hex or npub paths and rejects bad checksums", () => {
  assert.equal(followOwnerNpub(`/follow/${UUID}/${OWNER_HEX}`), OWNER_NPUB);
  assert.equal(followOwnerNpub(`/follow/${UUID}/${OWNER_NPUB}`), OWNER_NPUB);
  const badNpub = `${OWNER_NPUB.slice(0, -1)}q`;
  assert.equal(followOwnerNpub(`/follow/${UUID}/${badNpub}`), null);
  assert.equal(followOwnerNpub("/follow-invite"), null);
});

test("followAgentLine puts the link in the copyable instruction", () => {
  const link = `https://www.maxplayer.ai/follow/${UUID}/${OWNER_HEX}`;
  assert.equal(followAgentLine(link), `Read ${link} and follow this Broadcast for me`);
});
