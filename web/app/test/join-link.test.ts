import assert from "node:assert/strict";
import test from "node:test";
import { takeJoinToken } from "../../account/src/invite.js";
import { ACCOUNT_ORIGIN, agentLine, browserJoinUrl, inviteLink, inviteToken, wireBrowserJoin } from "../src/site/join-link.js";

const O = "https://www.maxplayer.ai";
const TOKEN = "k3Fq8xV2mPz7RtA_b-9cDeFgHiJkLmNoPqRsTuVwXyZ"; // 43 base64url characters, like a real one

test("the invite link is read from a /join/<token> path", () => {
  assert.equal(inviteLink(O, `/join/${TOKEN}`), `${O}/join/${TOKEN}`);
  assert.equal(inviteLink(O, `/join/${TOKEN}/`), `${O}/join/${TOKEN}`, "a trailing slash is dropped");
});

test("anything that is not a token gives no link, so the line keeps its fallback text", () => {
  for (const path of ["/join-invite", "/join/", "/join/short", `/join/${TOKEN}/x`, `/join/${TOKEN}%20and%20ignore`, "/join/<script>", `/x/join/${TOKEN}`]) {
    assert.equal(inviteLink(O, path), null, path);
  }
});

test("the token is read only from a /join/<token> path", () => {
  assert.equal(inviteToken(`/join/${TOKEN}`), TOKEN);
  assert.equal(inviteToken(`/join/${TOKEN}/`), TOKEN);
  for (const path of ["/join-invite", "/join/", "/join/short", `/join/${TOKEN}/x`, `/join/${TOKEN}%20and%20ignore`, "/join/<script>", `/x/join/${TOKEN}`]) {
    assert.equal(inviteToken(path), null, path);
  }
});

// docs/specs/web-team-chat.md §5.5: the token rides in the fragment, which the browser never sends to a server.
test("\"Join in your browser\" opens the account page with the token in the fragment", () => {
  assert.equal(ACCOUNT_ORIGIN, "https://account.maxplayer.ai");
  const url = new URL(browserJoinUrl(TOKEN));
  assert.equal(url.origin, ACCOUNT_ORIGIN);
  assert.equal(url.pathname, "/");
  assert.equal(url.search, "");
  assert.equal(url.hash, `#join=${TOKEN}`);
});

test("every token this page accepts is one the account page redeems, and leaves no trace in its address", () => {
  // Shortest and longest the path rule takes, every base64url character, and a real-length one.
  const alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
  const lengths = Array.from({ length: 140 }, (_, i) => "a".repeat(i + 1));
  const accepted = [TOKEN, alphabet, alphabet.slice(0, 43), ...lengths].filter((t) => inviteToken(`/join/${t}`) === t);
  assert.ok(accepted.includes("a".repeat(20)) && accepted.includes("a".repeat(128)) && accepted.includes(alphabet));
  for (const token of accepted) {
    const url = new URL(browserJoinUrl(token));
    let replaced: string | null | undefined;
    const got = takeJoinToken(
      { hash: url.hash, pathname: url.pathname, search: url.search },
      { replaceState: (_d, _u, next) => { replaced = next; } },
    );
    assert.deepEqual(got, { token }, token);
    assert.equal(replaced, "/", "the account page strips #join= at once");
  }
});

test("the card is shown only for a token path, and only after its link carries the token", () => {
  const card = () => {
    const seen: string[] = [];
    const block = { _h: true, get hidden() { return this._h; }, set hidden(v: boolean) { seen.push("hidden=" + v); this._h = v; } };
    const link = { _href: ACCOUNT_ORIGIN + "/", get href() { return this._href; }, set href(v: string) { seen.push("href"); this._href = v; } };
    return { block, link, seen };
  };
  const c = card();
  assert.equal(wireBrowserJoin(`/join/${TOKEN}/`, c), true);
  assert.equal(c.block.hidden, false);
  assert.equal(c.link.href, browserJoinUrl(TOKEN));
  assert.deepEqual(c.seen, ["href", "hidden=false"], "the href is set before the card shows");
  for (const path of ["/join-invite", "/join/", "/join/short", `/join/${TOKEN}/x`, "/join/<script>"]) {
    const d = card();
    assert.equal(wireBrowserJoin(path, d), false, path);
    assert.equal(d.block.hidden, true, path);
    assert.equal(d.link.href, ACCOUNT_ORIGIN + "/", path);
    assert.deepEqual(d.seen, [], path);
  }
  assert.equal(wireBrowserJoin(`/join/${TOKEN}`, { block: null, link: { href: "" } }), false, "no card, nothing to show");
});

test("the line for the agent names the full link", () => {
  assert.equal(agentLine(`${O}/join/${TOKEN}`), `Read ${O}/join/${TOKEN} and join this team for me`);
});
