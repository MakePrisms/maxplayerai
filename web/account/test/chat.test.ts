/**
 * The chat page end to end on a happy-dom window, against the fake relay in fakes.ts (spec §5, PR
 * 2b's tests): the redirect to the account page, team discovery, live messages, catch-up after a
 * reconnect, names, sending and leaving.
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { IDBFactory } from "fake-indexeddb";
import { finalizeEvent, generateSecretKey, getPublicKey, type Event } from "nostr-tools/pure";
import * as nip19 from "nostr-tools/nip19";
import { INVITE_PUBKEY } from "../src/teams.ts";
import { starterId, starterTemplate } from "../src/starter.ts";
import { ChatPage, OPENED_KEY, READ_KEY, renderText, shortNpub } from "../src/chat.ts";
import { EXPERTS } from "../src/expert.ts";
import { RETURN_KEY } from "../src/config.ts";
import { CATCH_UP_SECS, catchUpFilters, nextBackoff } from "../src/connection.ts";
import { KeyStore, pushState } from "../src/store.ts";
import { chatEnv, harness, submit, TOKEN, type Harness } from "./fakes.ts";

const T = 1_796_900_000;
const TEAM = "aaaaaaaa-1111-4000-8000-000000000001";
const TEAM2 = "cccccccc-3333-4000-8000-000000000003";
const OTHER = "bbbbbbbb-2222-4000-8000-000000000002";
const PAGE_SIZE_TEST = 50;

interface World {
  h: Harness;
  sk: Uint8Array;
  me: string;
  relaySk: Uint8Array;
  alice: Uint8Array;
  page: ChatPage;
}

function relayEvent(relaySk: Uint8Array, kind: number, tags: string[][], at = T): Event {
  return finalizeEvent({ kind, created_at: at, tags, content: "" }, relaySk);
}

/** A team the relay knows: 39000 (private), 39002 listing members, a 9000 adding me. */
function team(relaySk: Uint8Array, channel: string, name: string, members: string[], at = T): Event[] {
  return [
    relayEvent(relaySk, 9000, [["h", channel], ["p", members[0]!]], at),
    relayEvent(relaySk, 39000, [["d", channel], ["name", name], ["private"], ["closed"]], at),
    relayEvent(relaySk, 39002, [["d", channel], ...members.map((m) => ["p", m, "", "member"])], at),
  ];
}

function msg(sk: Uint8Array, channel: string, text: string, at: number): Event {
  return finalizeEvent({ kind: 9, created_at: at, tags: [["h", channel]], content: text }, sk);
}

async function world(opts: { standalone?: boolean; linked?: boolean; saved?: boolean; setup?: (w: Omit<World, "page" | "h"> & { h: Harness }) => void; hash?: string } = {}): Promise<World> {
  const sk = generateSecretKey();
  const me = getPublicKey(sk);
  const idb = new IDBFactory();
  await new KeyStore(idb).save({ type: "local", secretKey: sk, savedAt: opts.saved === false ? null : 1 });
  const h = harness({ idb, url: "https://app.maxplayer.ai/chat" + (opts.hash ?? "") });
  const relaySk = generateSecretKey();
  h.service.relaySelf = getPublicKey(relaySk);
  if (opts.linked !== false) h.relay.members.add(me);
  const alice = generateSecretKey();
  h.relay.members.add(getPublicKey(alice));
  opts.setup?.({ h, sk, me, relaySk, alice });
  const page = new ChatPage({ ...chatEnv(h), standalone: opts.standalone });
  void page.start();
  return { h, sk, me, relaySk, alice, page };
}

const texts = (h: Harness) => h.qa(".msg .text").map((e) => e.textContent);
const teamsShown = (h: Harness) => h.qa(".team .team-name").map((e) => e.textContent);

test("/chat without a key sends the person to / and asks to come back to /chat", async () => {
  const h = harness({ url: "https://app.maxplayer.ai/chat" });
  const page = new ChatPage(chatEnv(h));
  await page.start();
  assert.deepEqual(h.navigated, ["/"]);
  assert.equal(h.env.session.getItem(RETURN_KEY), "/chat");
  assert.equal(h.relay.sockets.length, 0, "no relay connection without a key");
  assert.equal(h.service.calls.length, 0, "never the signup service");
});

test("/chat with a key that has no backup yet opens the chat (the account page's banner asks for a backup)", async () => {
  const w = await world({ saved: false });
  await w.h.until(() => w.h.relay.sockets.some((s) => s.authed), "sign-in");
  assert.deepEqual(w.h.navigated, []);
  w.page.stop();
});

test("/chat with a key the relay refuses (not linked yet) goes to /, and never calls the signup service", async () => {
  const w = await world({ linked: false });
  await w.h.until(() => w.h.navigated.length > 0, "redirect");
  assert.deepEqual(w.h.navigated, ["/"]);
  assert.equal(w.h.env.session.getItem(RETURN_KEY), "/chat");
  assert.equal(w.h.service.calls.length, 0);
  w.page.stop();
});

test("the page signs in with the key the account page stored, answering the relay's challenge at once", async () => {
  const w = await world();
  await w.h.until(() => w.h.relay.sockets.some((s) => s.authed), "sign-in");
  assert.equal(w.h.relay.sockets[0]!.authed, w.me);
  w.page.stop();
});

test("team discovery: listed only with a relay-signed private 39000 and a 39002 that lists me", async () => {
  const w = await world({
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Launch crew", [me, getPublicKey(alice)]));
      // A 9007 by someone else names no team of mine.
      h.relay.events.push(finalizeEvent({ kind: 9007, created_at: T, tags: [["h", OTHER], ["name", "Theirs"]], content: "" }, generateSecretKey()));
      // A forged team: 39000/39002 by another key.
      const fake = generateSecretKey();
      h.relay.events.push(relayEvent(relaySk, 9000, [["h", "cccccccc-0000-4000-8000-000000000000"], ["p", me]]));
      h.relay.events.push(relayEvent(fake, 39000, [["d", "cccccccc-0000-4000-8000-000000000000"], ["name", "Phish"], ["private"]]));
      h.relay.events.push(relayEvent(fake, 39002, [["d", "cccccccc-0000-4000-8000-000000000000"], ["p", me]]));
      h.relay.ignoreAuthors = true;
    },
  });
  await w.h.until(() => teamsShown(w.h).length > 0, "team list");
  assert.deepEqual(teamsShown(w.h), ["Launch crew"]);
  assert.match(w.h.text(), /Invite · Open/, "never opened here: a pending invite");
  w.page.stop();
});

test("a team the key created (9007 only) is listed; one it left by 9022 is not", async () => {
  const w = await world({
    setup: ({ h, sk, me, relaySk, alice }) => {
      h.relay.events.push(finalizeEvent({ kind: 9007, created_at: T, tags: [["h", TEAM], ["name", "Created"]], content: "" }, sk));
      h.relay.events.push(relayEvent(relaySk, 39000, [["d", TEAM], ["name", "Created"], ["private"]]));
      h.relay.events.push(relayEvent(relaySk, 39002, [["d", TEAM], ["p", me, "", "owner"]]));
      h.relay.events.push(relayEvent(relaySk, 9000, [["h", OTHER], ["p", me]]));
      h.relay.events.push(finalizeEvent({ kind: 9022, created_at: T + 5, tags: [["h", OTHER]], content: "" }, sk));
      h.relay.events.push(relayEvent(relaySk, 39000, [["d", OTHER], ["name", "Left"], ["private"]]));
      h.relay.events.push(relayEvent(relaySk, 39002, [["d", OTHER], ["p", getPublicKey(alice), "", "owner"]], T + 5));
    },
  });
  await w.h.until(() => teamsShown(w.h).length > 0, "team list");
  assert.deepEqual(teamsShown(w.h), ["Created"]);
  w.page.stop();
});

test("opening a team: newest 50 then live; a label-rule name, else a short npub", async () => {
  const bob = generateSecretKey();
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Launch crew", [me, getPublicKey(alice), getPublicKey(bob)]));
      // History is older than the page's clock (T); live messages come after it.
      for (let i = 0; i < 60; i++) h.relay.events.push(msg(alice, TEAM, "old " + i, T - 1000 + i));
      h.relay.events.push(finalizeEvent({ kind: 0, created_at: T, tags: [], content: JSON.stringify({ name: "Alice" }) }, alice));
      h.relay.events.push(finalizeEvent({ kind: 0, created_at: T, tags: [], content: JSON.stringify({ name: "<img src=x onerror=alert(1)>" }) }, bob));
      h.relay.events.push(msg(bob, TEAM, "from bob", T - 100));
    },
  });
  const h = w.h;
  await h.until(() => texts(h).includes("from bob"), "history");
  const shown = texts(h);
  assert.equal(shown.length, 50, "the newest 50");
  assert.equal(shown.at(-1), "from bob");
  assert.ok(!shown.includes("old 0"));
  await h.until(() => h.qa(".msg .who").some((e) => e.textContent === "Alice"), "names");
  const bobRow = h.qa(".msg").find((e) => e.querySelector(".text")?.textContent === "from bob")!;
  assert.equal(bobRow.querySelector(".who")!.textContent, shortNpub(getPublicKey(bob)));
  assert.ok(shortNpub(getPublicKey(bob)).startsWith(nip19.npubEncode(getPublicKey(bob)).slice(0, 13)));
  // Live: a new message arrives on the same subscription.
  h.relay.inject(msg(w.alice, TEAM, "live one", T + 200));
  await h.until(() => texts(h).includes("live one"), "live message");
  assert.equal(h.qa(".messages img, .messages script").length, 0);
  w.page.stop();
});

test("messages signed by the invite key are dropped", async () => {
  const invite = generateSecretKey();
  const sk = generateSecretKey();
  const me = getPublicKey(sk);
  const idb = new IDBFactory();
  await new KeyStore(idb).save({ type: "local", secretKey: sk, savedAt: 1 });
  const h = harness({ idb, url: "https://app.maxplayer.ai/chat#" + TEAM });
  const relaySk = generateSecretKey();
  h.service.relaySelf = getPublicKey(relaySk);
  h.relay.members.add(me);
  h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(invite)]));
  h.relay.events.push(msg(invite, TEAM, "invite key says hi", T + 1));
  h.relay.events.push(msg(sk, TEAM, "mine", T + 2));
  const page = new ChatPage(chatEnv(h, { inviteKey: getPublicKey(invite) }));
  void page.start();
  await h.until(() => texts(h).includes("mine"), "history");
  assert.deepEqual(texts(h), ["mine"]);
  assert.equal(h.q(".msg .who").textContent, "You");
  assert.equal(h.q("#members-toggle").textContent, "1 member", "the invite key is not counted as a member");
  page.stop();
});

test("the sidebar and messages skeletons are aria-busy with a screen-reader line, and stop being busy once loaded", async () => {
  const seen = new Set<string>();
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
      // Every state the page passes through, however briefly.
      new (h.window as any).MutationObserver(() => {
        for (const el of h.qa("[aria-busy=true]")) {
          const line = el.querySelector(":scope > p.sr-only")?.textContent;
          if (line && el.querySelector(".sk")) seen.add(el.className + ": " + line);
        }
      }).observe(h.root, { subtree: true, childList: true, attributes: true });
    },
  });
  const h = w.h;
  await h.until(() => !!h.root.querySelector("#compose") && /No messages yet/.test(h.text()), "loaded");
  await new Promise((r) => setTimeout(r, 0));
  assert.ok(seen.has("teams: Loading your teams"), [...seen].join(" | "));
  assert.ok(seen.has("messages: Loading messages"), [...seen].join(" | "));
  assert.equal(h.qa(".teams[aria-busy], .messages[aria-busy]").length, 0, "not busy once loaded");
  assert.equal(h.qa(".teams p.sr-only, .messages p.sr-only").length, 0);
  w.page.stop();
});

test("the member count opens the members' names (You first), Escape closes it, and another team starts closed", async () => {
  const carol = generateSecretKey();
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice), getPublicKey(carol)]));
      h.relay.events.push(...team(relaySk, TEAM2, "Other", [me, getPublicKey(alice)]));
      h.relay.events.push(finalizeEvent({ kind: 0, created_at: T, tags: [], content: JSON.stringify({ name: "Alice" }) }, alice));
    },
  });
  const h = w.h;
  await h.until(() => h.qa("#members-toggle").length === 1, "header");
  const toggle = () => h.q<HTMLButtonElement>("#members-toggle");
  assert.equal(toggle().textContent, "3 members");
  assert.equal(toggle().getAttribute("aria-expanded"), "false");
  assert.equal(toggle().getAttribute("aria-controls"), null, "no IDREF to a list that is not there");
  assert.equal(h.qa("#members-list").length, 0, "closed at first");
  toggle().click();
  assert.equal(toggle().getAttribute("aria-expanded"), "true");
  assert.equal(toggle().getAttribute("aria-controls"), "members-list");
  assert.equal(h.window.document.activeElement, toggle() as never, "focus stays on the toggle after opening");
  await h.until(() => h.qa("#members-list li").map((e) => e.textContent).includes("Alice"), "names");
  const names = h.qa("#members-list li").map((e) => e.textContent);
  assert.deepEqual(names, ["You", "Alice", shortNpub(getPublicKey(carol))], "You first, then by name; no name: a short npub");
  assert.equal(h.qa("#members-list li")[2]!.getAttribute("title"), nip19.npubEncode(getPublicKey(carol)));
  h.q(".room-head").dispatchEvent(new (h.window as any).KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  assert.equal(h.qa("#members-list").length, 0, "Escape closes it");
  toggle().click();
  toggle().click();
  assert.equal(h.qa("#members-list").length, 0, "a second click closes it");
  assert.equal(h.window.document.activeElement, toggle() as never, "focus stays on the toggle after closing");
  toggle().click();
  assert.equal(h.qa("#members-list").length, 1);
  h.q<HTMLAnchorElement>('.team a[data-channel="' + TEAM2 + '"]').click();
  await h.until(() => toggle()?.textContent === "2 members", "other team");
  assert.equal(h.qa("#members-list").length, 0, "another team starts closed");
  w.page.stop();
});

test("pinch zoom releases keyboard sizing, and stop detaches the viewport", async () => {
  const viewport = Object.assign(new EventTarget(), { height: 420, offsetTop: 40, scale: 1 });
  const { h, page } = await world({ hash: "#" + TEAM, setup({ h, me, relaySk }) {
    Object.defineProperty(h.window, "visualViewport", { value: viewport });
    h.relay.events.push(...team(relaySk, TEAM, "Crew", [me]));
  } });
  const value = (name: string) => h.root.style.getPropertyValue("--chat-" + name);
  try {
    await h.until(() => !!h.root.querySelector("#compose"), "room");
    assert.equal(value("height"), "420px");
    assert.equal(value("offset"), "40px");
    viewport.scale = 2;
    viewport.dispatchEvent(new Event("resize"));
    assert.equal(value("height"), "");
    assert.equal(value("offset"), "");
    Object.assign(viewport, { height: 844, offsetTop: 0, scale: 1 });
    viewport.dispatchEvent(new Event("scroll"));
    assert.equal(value("height"), "844px");
    assert.equal(value("offset"), "0px");
  } finally { page.stop(); }
  viewport.dispatchEvent(new Event("resize"));
  assert.equal(value("height"), "");
});

test("a new room starts pinned even after reading history in the last one", async () => {
  const { h, page } = await world({ hash: "#" + TEAM, setup({ h, me, relaySk }) {
    h.relay.events.push(...team(relaySk, TEAM, "Crew", [me]), ...team(relaySk, TEAM2, "Other", [me]));
  } });
  try {
    await h.until(() => !!h.root.querySelector("#compose"), "room");
    const list = h.q<HTMLElement>(".messages");
    Object.defineProperty(list, "scrollHeight", { value: 1000 });
    Object.defineProperty(list, "clientHeight", { value: 400 });
    const scroll = (top: number) => {
      list.scrollTop = top;
      list.dispatchEvent(new h.window.Event("scroll") as never);
    };
    assert.ok(!list.classList.contains("reading-history"));
    scroll(560);
    assert.ok(list.classList.contains("reading-history"));
    scroll(590);
    assert.ok(!list.classList.contains("reading-history"));
    scroll(50);
    assert.equal(page["pinned"], false);
    page.open(TEAM2);
    assert.equal(page["pinned"], true);
    assert.ok(!list.classList.contains("reading-history"));
    assert.equal(h.q("#send-button").getAttribute("aria-label"), "Send");
    assert.equal(h.q("#send-button").textContent, "↑");
  } finally { page.stop(); }
});

test("chat disclosures are exclusive, keep the draft and dismiss on outside click or Escape", async () => {
  const w = await world({ hash: "#" + TEAM, setup({ h, me, relaySk, alice }) {
    h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
  } });
  const { h } = w;
  try {
    await h.until(() => !!h.root.querySelector("#compose"), "room");
    const box = h.q<HTMLTextAreaElement>("#compose");
    box.value = "unsent";
    h.button("Switch teams: Crew").click();
    assert.ok(h.q(".side.show-teams"));
    h.q("#members-toggle").click();
    assert.equal(h.qa(".side.show-teams").length, 0);
    assert.ok(h.q("#members-list"));
    h.button("More options").click();
    assert.equal(h.qa("#members-list").length, 0);
    assert.equal(h.q("#more-panel a").getAttribute("href"), "/account");
    assert.ok(h.q("#quick-invite"));
    h.button("Files").click();
    assert.equal(h.qa("#more-panel").length, 0);
    assert.ok(h.q("#files-panel"));
    h.q("#files-panel").dispatchEvent(new h.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }) as never);
    assert.equal(h.window.document.activeElement?.id, "more-toggle");
    assert.equal(h.qa("#files-panel").length, 0);
    h.button("More options").click();
    h.q("#quick-invite").click();
    assert.ok(h.q("#invite-members"));
    box.click();
    assert.equal(h.qa("#invite-members").length, 0);
    assert.equal(h.q<HTMLTextAreaElement>("#compose").value, "unsent");
  } finally { w.page.stop(); }
});

test("loading never moves: while the room shows a skeleton it always has a header and a message box, as chat.html's first paint does", async () => {
  const states: string[] = [];
  const bad: string[] = [];
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
      new (h.window as any).MutationObserver(() => {
        const room = h.root.querySelector(".room");
        if (!room?.querySelector(".sk-compose, .sk-msgs, .sk-invite")) return;
        const head = room.querySelector(".room-head");
        const box = room.querySelector(".composer");
        const shape = (head?.querySelector(".sk-leave, .room-tools") ? "head" : "NO-HEAD") + "+" + (box?.querySelector(".sk-compose, #compose") ? "box" : "NO-BOX");
        if (shape !== "head+box") bad.push(shape);
        const html = h.root.outerHTML;
        if (states[states.length - 1] !== html) states.push(html);
      }).observe(h.root, { subtree: true, childList: true });
    },
  });
  const h = w.h;
  await h.until(() => !!h.root.querySelector("#compose") && /No messages yet/.test(h.text()), "loaded");
  assert.deepEqual(bad, [], "a skeleton state without the header or the box");
  assert.ok(states.length >= 2, "saw the loading states");
  if (process.env.DUMP_CHAT_STATES) (await import("node:fs")).writeFileSync(process.env.DUMP_CHAT_STATES, JSON.stringify(states));
  w.page.stop();
});

test("older pages on scroll-up: inclusive until, de-duplicated", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
      // 70 messages, several sharing a second at the page boundary.
      for (let i = 0; i < 70; i++) h.relay.events.push(msg(alice, TEAM, "m" + i, T - 1000 + Math.floor(i / 3)));
    },
  });
  const h = w.h;
  await h.until(() => texts(h).length === 50, "first page");
  h.button("Load older messages").click();
  await h.until(() => texts(h).length === 70, "older page");
  assert.equal(new Set(texts(h)).size, 70, "no duplicates");
  // Found by shape, not as the last REQ: a profile lookup for the new authors can come after it.
  const older = w.h.relay.reqs.flatMap((r) => r.filters).find((f) => f["#h"]?.[0] === TEAM && f.kinds?.[0] === 9 && f.until !== undefined);
  assert.equal(typeof older?.until, "number");
  // At the start of history the button goes away and nothing takes its place.
  await h.until(() => h.qa("button.older").length === 0 && !/Loading older/.test(h.text()), "end of history");
  assert.ok(!/history on this relay/.test(h.text()));
  w.page.stop();
});

test("catch-up: after a dropped connection the page signs in again and re-subscribes from newest seen minus 900 s", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
      h.relay.events.push(msg(alice, TEAM, "before", T + 1000));
    },
  });
  const h = w.h;
  await h.until(() => texts(h).includes("before"), "history");
  h.relay.dropAll();
  await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(h.q(".conn").textContent, "Reconnecting…", "even a brief disconnect shows the reason");
  // Sent while the page was away, with a created_at a little in the past.
  h.relay.events.push(msg(w.alice, TEAM, "while away", T + 950));
  await h.until(() => texts(h).includes("while away"), "caught up");
  assert.equal(h.relay.sockets.filter((s) => s.authed).length, 2, "signed in again");
  const room = h.relay.reqs.filter((r) => r.filters.some((f) => f["#h"]?.[0] === TEAM && f.kinds?.[0] === 9 && f.since !== undefined && f.limit === undefined));
  assert.ok(room.some((r) => r.filters[0]!.since === T + 1000 - CATCH_UP_SECS), JSON.stringify(h.relay.reqs.map((r) => r.filters)));
  assert.equal(texts(h).filter((t) => t === "before").length, 1, "the re-sent history is de-duplicated");
  assert.ok(!/Reconnecting/.test(h.text()));
  w.page.stop();
});

test("connection: show reconnecting immediately through retries and clear it on recovery", async () => {
  let down = false;
  const { h, page } = await world({ hash: "#" + TEAM, setup({ h, me, relaySk }) {
    h.relay.events.push(...team(relaySk, TEAM, "Crew", [me]));
    const connect = h.relay.factory;
    h.relay.factory = url => {
      if (down) throw new Error("offline");
      return connect(url);
    };
  } });
  try {
    await h.until(() => !!h.root.querySelector("#compose"), "room");
    const line = h.q(".conn") as HTMLElement;
    down = true;
    h.relay.dropAll();
    await new Promise(resolve => setTimeout(resolve, 0)); // FakeSocket delivers close asynchronously.
    assert.equal(line.hidden, false);
    assert.equal(line.textContent, "Reconnecting…");
    down = false;
    await h.until(() => line.hidden, "recovered");
    h.relay.dropAll();
    await new Promise(resolve => setTimeout(resolve, 0)); // FakeSocket delivers close asynchronously.
    assert.equal(line.hidden, false);
    (h.q("#compose") as HTMLTextAreaElement).value = "queued once";
    submit(h.q("form.send"));
    assert.equal(line.hidden, false, "still reconnecting after submit");
    await h.until(() => line.hidden && texts(h).includes("queued once") && !h.qa(".pending").length, "sent on reconnect");
    assert.equal(h.relay.events.filter(e => e.content === "queued once").length, 1);
  } finally { page.stop(); }
});

test("catchUpFilters: since = newest - 900, limit and until dropped; nothing seen keeps the filters", () => {
  const f = [{ kinds: [9], "#h": [TEAM], limit: 50 }];
  assert.deepEqual(catchUpFilters(f, null), f);
  assert.deepEqual(catchUpFilters(f, 10_000), [{ kinds: [9], "#h": [TEAM], since: 10_000 - 900 }]);
  assert.deepEqual(catchUpFilters([{ kinds: [9], since: 9_500 }], 10_000), [{ kinds: [9], since: 9_500 }], "a later since is kept");
  assert.deepEqual([0, 1000, 2000, 16000, 30000].map(nextBackoff), [1000, 2000, 4000, 30000, 30000]);
});

test("Enter sends short text without a temporary line widening or lifting the bubble", async () => {
  const { h, page } = await world({ hash: "#" + TEAM, setup({ h, me, relaySk }) {
    h.relay.events.push(...team(relaySk, TEAM, "Crew", [me]));
  } });
  try {
    await h.until(() => !!h.root.querySelector("#compose") && /No messages yet/.test(h.text()), "composer");
    // Capture the pending bubble before the fake relay echoes the message.
    const pending: { row?: Element } = {};
    h.relay.refuse = (event) => {
      if (event.kind === 9) pending.row = h.q(".msg.mine.pending");
      return null;
    };
    const box = h.q<HTMLTextAreaElement>("#compose");
    box.value = "ok";
    box.dispatchEvent(new h.window.KeyboardEvent("keydown", { key: "Enter", bubbles: true }) as never);
    await h.until(() => !!h.root.querySelector(".msg.mine:not(.pending)"), "confirmed");
    const { row } = pending;
    assert.ok(row);
    assert.equal(row.querySelector(".meta [role=status] span")?.textContent, "Sending…");
    assert.equal(row.querySelector(":scope > .status"), null);
    assert.equal(h.qa(".msg.mine [role=status]").length, 0);
    assert.deepEqual(texts(h), ["ok"]);
  } finally { page.stop(); }
});

test("sending: pending until OK; no OK re-sends the same event id after reconnecting; duplicate counts as sent", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
    },
  });
  const h = w.h;
  await h.until(() => !!h.root.querySelector("#compose") && /No messages yet/.test(h.text()), "composer");
  h.relay.silent = true;
  // The silent relay still echoes the stored event to live subscriptions, and an echo replaces the
  // Sending row (review r2), sometimes before a poll of the text would see it: record it instead.
  let sawSending = false;
  const seen = new (h.window as any).MutationObserver(() => { sawSending ||= /Sending…/.test(h.text()); });
  seen.observe(h.root, { subtree: true, childList: true, characterData: true });
  (h.q("#compose") as HTMLTextAreaElement).value = "hello team";
  submit(h.q("form.send"));
  await h.until(() => sawSending, "pending");
  seen.disconnect();
  await h.until(() => h.relay.received.length === 1, "first send");
  const first = h.relay.received[0]!;
  assert.deepEqual(first.tags, [["h", TEAM]]);
  // No answer: the page treats the connection as dead, reconnects and sends the same event.
  h.relay.silent = false;
  await h.until(() => h.relay.received.length >= 2, "re-sent after reconnect", 5000);
  assert.equal(h.relay.received[1]!.id, first.id, "the same signed event, not a new one");
  await h.until(() => !/Sending…/.test(h.text()), "sent (duplicate: counts as stored)");
  assert.equal(h.relay.published.length, 1, "stored once");
  assert.equal(h.qa(".msg.failed").length, 0, "duplicate: is not a failure");
  assert.ok(!/Not sent/.test(h.text()));
  assert.deepEqual(texts(h), ["hello team"]);
  w.page.stop();
});

test("sending: OK false shows the relay's reason in red with Retry, which signs a new event", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
    },
  });
  const h = w.h;
  await h.until(() => !!h.root.querySelector("#compose"), "composer");
  h.relay.refuse = () => "rate-limited: this team posted too much in the last 10 minutes";
  (h.q("#compose") as HTMLTextAreaElement).value = "too much";
  submit(h.q("form.send"));
  await h.until(() => /Not sent: rate-limited/.test(h.text()), "refused");
  assert.ok(h.root.querySelector(".msg.failed"));
  const refusedId = h.relay.received[0]!.id;
  h.relay.refuse = null;
  h.env.now = ((n) => () => n + 5000)(h.env.now());
  h.button("Retry").click();
  await h.until(() => h.relay.published.length === 1, "stored");
  const retried = h.relay.published[0]!;
  assert.notEqual(retried.id, refusedId, "a new event");
  assert.ok(retried.created_at >= h.relay.received[0]!.created_at);
  await h.until(() => !h.root.querySelector(".msg.failed"), "no red row left");
  assert.deepEqual(texts(h), ["too much"]);
  w.page.stop();
});

test("a message over 8000 characters is refused before signing; 8000 emoji are allowed", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
    },
  });
  const h = w.h;
  await h.until(() => !!h.root.querySelector("#compose"), "composer");
  (h.q("#compose") as HTMLTextAreaElement).value = "a".repeat(8001);
  submit(h.q("form.send"));
  assert.match(h.text(), /1–8000 characters/);
  assert.equal(h.relay.received.length, 0);
  (h.q("#compose") as HTMLTextAreaElement).value = "\u{1F600}".repeat(8000);
  submit(h.q("form.send"));
  await h.until(() => h.relay.published.length === 1, "sent");
  w.page.stop();
});

test("leave: a 9001 on myself after a confirmation, and the team leaves the list", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
    },
  });
  const h = w.h;
  await h.until(() => teamsShown(h).length === 1 && !!h.root.querySelector("#compose"), "team open");
  h.confirmAnswer.value = false;
  if (!h.qa("#more-panel").length) h.button("More options").click();
  h.button("Leave").click();
  assert.equal(h.relay.received.length, 0, "nothing sent without the confirmation");
  h.confirmAnswer.value = true;
  if (!h.qa("#more-panel").length) h.button("More options").click();
  h.button("Leave").click();
  await h.until(() => /You left Crew/.test(h.text()), "left");
  const leave = h.relay.published.at(-1)!;
  assert.equal(leave.kind, 9001);
  assert.deepEqual(leave.tags, [["h", TEAM], ["p", w.me]]);
  assert.ok(h.button("Switch teams: Teams"));
  assert.equal(h.qa(".room-head a").length, 0);
  assert.equal(h.q("#team-panel .picker-account").getAttribute("href"), "/account");
  assert.deepEqual(teamsShown(h), []);
  w.page.stop();
});

test("live membership: a new add with its 39000/39002 puts the team in the list as a pending invite", async () => {
  const w = await world({ setup: () => {} });
  const h = w.h;
  await h.until(() => /not in a team yet/.test(h.text()), "empty list");
  for (const e of team(w.relaySk, OTHER, "New crew", [w.me], T + 10)) h.relay.inject(e);
  await h.until(() => teamsShown(h).includes("New crew"), "new team", 5000);
  assert.match(h.text(), /Invite · Open/);
  // Opening it is local: nothing is sent.
  const before = h.relay.received.length;
  (h.q(".team a") as HTMLAnchorElement).click();
  await h.until(() => !!h.root.querySelector("#compose"), "opened");
  assert.equal(h.relay.received.length, before);
  assert.ok(JSON.parse(h.env.local.getItem(OPENED_KEY)!).includes(OTHER));
  assert.ok(!/Invite · Open/.test(h.text()));
  w.page.stop();
});

test("live membership: a relay notice alone (44100) makes the page read membership again", async () => {
  const w = await world({ setup: () => {} });
  const h = w.h;
  await h.until(() => /not in a team yet/.test(h.text()), "empty list");
  // The add and the team's state are stored without being routed to this page; only the notice is.
  h.relay.events.push(...team(w.relaySk, OTHER, "Quiet add", [w.me], T + 10));
  h.relay.inject(relayEvent(w.relaySk, 44100, [["h", OTHER], ["p", w.me], ["t", "stream"]], T + 10));
  await h.until(() => teamsShown(h).includes("Quiet add"), "team from the notice", 5000);
  w.page.stop();
});

test("live membership: the relay's new 39002 without me takes the team out of the list", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
    },
  });
  const h = w.h;
  await h.until(() => teamsShown(h).length === 1 && !!h.root.querySelector("#compose"), "team open");
  const sub = h.relay.reqs.filter((r) => r.filters.some((f) => f["#d"]?.includes(TEAM) && f.since !== undefined));
  assert.ok(sub.length > 0, "39000/39002 are subscribed by #d, the way the relay routes them live");
  h.relay.inject(relayEvent(w.relaySk, 39002, [["d", TEAM], ["p", getPublicKey(w.alice), "", "owner"]], T + 30));
  await h.until(() => teamsShown(h).length === 0, "removed", 5000);
  assert.match(h.text(), /no longer in this team/);
  w.page.stop();
});

test("an explicit room link wins over newer activity elsewhere", async () => {
  const w = await world({ hash: "#" + TEAM, setup({ h, me, relaySk, alice }) {
    for (const ch of [TEAM, OTHER]) h.relay.events.push(...team(relaySk, ch, ch === TEAM ? "Linked" : "Latest", [me, getPublicKey(alice)]));
    h.relay.events.push(msg(alice, TEAM, "linked", T - 100), msg(alice, OTHER, "newest", T));
    h.env.local.setItem(OPENED_KEY, JSON.stringify([TEAM, OTHER]));
  } });
  try {
    await w.h.until(() => texts(w.h).includes("linked"), "linked conversation");
    assert.equal(w.h.window.location.hash, "#" + TEAM);
  } finally { w.page.stop(); }
});

test("Open Chat goes straight to the newest opened team's history without flashing setup", async () => {
  const seen = new Set<string>();
  const w = await world({ setup({ h, me, relaySk, alice }) {
    for (const channel of [TEAM, OTHER]) {
      h.relay.events.push(...team(relaySk, channel, channel, [me, getPublicKey(alice)]));
    }
    h.relay.events.push(msg(alice, TEAM, "older", T - 100), msg(alice, OTHER, "latest", T));
    h.env.local.setItem(OPENED_KEY, JSON.stringify([TEAM, OTHER]));
    new h.window.MutationObserver(records => {
      for (const r of records) for (const node of r.addedNodes) {
        if (!(node instanceof h.window.Element)) continue;
        for (const cls of [".connect-frame", ".sk-msgs"]) {
          if (node.matches(cls) || node.querySelector(cls)) seen.add(cls);
        }
      }
    }).observe(h.root as unknown as InstanceType<typeof h.window.Node>, { subtree: true, childList: true });
  } });
  try {
    await w.h.until(() => texts(w.h).includes("latest"), "newest team's history");
    assert.deepEqual([...seen], [".sk-msgs"]);
  } finally { w.page.stop(); }
});

test("sidebar: most recent activity first; a new message moves a team up, opening one never moves it", async () => {
  const w = await world({
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Quiet", [me, getPublicKey(alice)], T - 1000));
      h.relay.events.push(...team(relaySk, OTHER, "Busy", [me, getPublicKey(alice)], T - 1000));
      // No messages yet: placed by when I was added, between the other two.
      h.relay.events.push(...team(relaySk, "dddddddd-0000-4000-8000-000000000000", "Invite", [me, getPublicKey(alice)], T - 75));
      h.relay.events.push(msg(alice, TEAM, "q", T - 100), msg(alice, OTHER, "b", T - 50));
      h.env.local.setItem(OPENED_KEY, JSON.stringify([TEAM, OTHER]));
    },
  });
  const h = w.h;
  await h.until(() => teamsShown(h).length === 3, "teams");
  const order = ["Busy", "Invite", "Quiet"];
  assert.deepEqual(teamsShown(h), order, "by latest activity, the pending invite not pinned to the top");
  await h.until(() => texts(h).includes("b"), "newest opened conversation");
  assert.equal(h.window.location.hash, "#" + OTHER);
  assert.equal(h.qa(".team .dot").length, 1, "only the other opened team is unread");
  assert.equal(h.qa(".team.pending").length, 1, "no automatic invite opening");
  h.relay.inject(msg(w.alice, TEAM, "q2", T + 100));
  await h.until(() => teamsShown(h)[0] === "Quiet", "a new message moves its team to the top");
  const after = ["Quiet", "Busy", "Invite"];
  assert.deepEqual(teamsShown(h), after);
  assert.equal(h.window.location.hash, "#" + OTHER, "new activity never steals the room");
  h.q<HTMLAnchorElement>('.team a[data-channel="dddddddd-0000-4000-8000-000000000000"]')!.click();
  await h.until(() => h.qa(".team.pending").length === 0, "invite opened");
  assert.deepEqual(teamsShown(h), after, "opening an invite does not move it");
  h.q<HTMLAnchorElement>('.team a[data-channel="' + TEAM + '"]')!.click();
  await h.until(() => h.window.location.hash === "#" + TEAM, "unread team opened");
  assert.deepEqual(teamsShown(h), after, "reading a team does not move it");
  w.page.stop();
});

test("sidebar: a team with no messages is placed by when I created it or was last added; the team id breaks ties", async () => {
  const at = (n: number) => n + "0000000-0000-4000-8000-000000000000";
  const w = await world({
    setup: ({ h, me, relaySk, sk, alice }) => {
      const mine = [me, getPublicKey(alice)];
      h.relay.events.push(...team(relaySk, at(1), "Added", mine, T - 300));
      h.relay.events.push(...team(relaySk, at(2), "Created", mine, T - 900).filter((e) => e.kind !== 9000));
      h.relay.events.push(finalizeEvent({ kind: 9007, created_at: T - 200, tags: [["h", at(2)], ["name", "Created"]], content: "" }, sk));
      // Its last message is older than my second add.
      h.relay.events.push(...team(relaySk, at(3), "Added again", mine, T - 900), msg(alice, at(3), "old", T - 800));
      h.relay.events.push(finalizeEvent({ kind: 9000, created_at: T - 100, tags: [["h", at(3)], ["p", me]], content: "" }, relaySk));
      // Someone else's add is not my activity.
      h.relay.events.push(finalizeEvent({ kind: 9000, created_at: T - 10, tags: [["h", at(1)], ["p", getPublicKey(alice)]], content: "" }, relaySk));
      h.relay.events.push(...team(relaySk, at(5), "Tie B", mine, T - 400), ...team(relaySk, at(4), "Tie A", mine, T - 400));
    },
  });
  try {
    await w.h.until(() => teamsShown(w.h).length === 5, "teams");
    assert.deepEqual(teamsShown(w.h), ["Added again", "Created", "Added", "Tie A", "Tie B"]);
  } finally { w.page.stop(); }
});

test("the feed's padding follows the composer and chat notices without moving a reader", async () => {
  let resized = () => {};
  const seen: unknown[] = [];
  const before = globalThis.ResizeObserver;
  globalThis.ResizeObserver = class { constructor(f: () => void) { resized = f; } observe(e: unknown) { seen.push(e); } unobserve() {} disconnect() {} } as never;
  try {
    const { h, page } = await world({ hash: "#" + TEAM, setup({ h, me, relaySk, alice }) {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]), msg(alice, TEAM, "hello", T));
    } });
    try {
      await h.until(() => texts(h).includes("hello"), "message");
      const list = h.q<HTMLElement>(".messages"), room = h.q<HTMLElement>(".room");
      const size = (sel: string, px: number) => {
        Object.defineProperty(h.q(sel), "offsetHeight", { value: px, configurable: true });
        resized();
      };
      for (const sel of [".messages", ".composer", ".room-notices"]) assert.ok(seen.includes(h.q(sel)), sel + " is watched");
      assert.equal(h.q(".conn").parentElement, h.q(".room-notices"));
      Object.defineProperty(list, "scrollHeight", { value: 1000 });
      Object.defineProperty(list, "clientHeight", { value: 400 });
      const scroll = (top: number) => { list.scrollTop = top; list.dispatchEvent(new h.window.Event("scroll") as never); };

      scroll(600);
      list.scrollTop = 550;
      size(".composer", 159);
      assert.equal(room.style.getPropertyValue("--composer-h"), "159px");
      assert.equal(list.scrollTop, 1000, "at the end: stays at the end");

      scroll(200);
      size(".composer", 82);
      assert.equal(list.scrollTop, 200, "the composer never moves a reader");
      size(".room-notices", 38);
      assert.equal(room.style.getPropertyValue("--conn-h"), "38px");
      assert.equal(list.scrollTop, 238, "the banner's padding above is made up for");
      size(".room-notices", 0);
      assert.equal(room.style.getPropertyValue("--conn-h"), "0px");
      assert.equal(list.scrollTop, 200);

      scroll(0);
      size(".room-notices", 38);
      assert.equal(list.scrollTop, 0, "at the very top: the first message moves below the banner");
    } finally { page.stop(); }
  } finally { globalThis.ResizeObserver = before; }
});

test("rendering: only text nodes and https links with noopener noreferrer nofollow", () => {
  const h = harness();
  const doc = h.env.doc;
  const nodes = renderText(doc, 'see https://example.com/a?b=1. and <b>bold</b> <script>x</script> javascript:alert(1) http://plain.example https://x.test/(y)');
  const kinds = nodes.map((n) => (n.nodeType === 3 ? "#text" : (n as Element).tagName.toLowerCase()));
  assert.ok(kinds.every((k) => k === "#text" || k === "a"), kinds.join());
  const links = nodes.filter((n) => n.nodeType === 1) as HTMLAnchorElement[];
  assert.deepEqual(links.map((a) => a.getAttribute("href")), ["https://example.com/a?b=1", "https://x.test/(y"]);
  for (const a of links) {
    assert.equal(a.getAttribute("rel"), "noopener noreferrer nofollow");
    assert.equal(a.childNodes.length, 1);
    assert.equal(a.firstChild!.nodeType, 3);
  }
  assert.equal(nodes.map((n) => n.textContent).join(""), 'see https://example.com/a?b=1. and <b>bold</b> <script>x</script> javascript:alert(1) http://plain.example https://x.test/(y)');
});

test("review r1: a refusal that arrives after switching teams is kept, with Retry, when the person comes back", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
      h.relay.events.push(...team(relaySk, OTHER, "Other", [me, getPublicKey(alice)]));
    },
  });
  const h = w.h;
  await h.until(() => !!h.root.querySelector("#compose") && teamsShown(h).length === 2, "composer");
  h.relay.silent = true;
  (h.q("#compose") as HTMLTextAreaElement).value = "sent then switched";
  submit(h.q("form.send"));
  await h.until(() => h.relay.received.length === 1, "sent");
  w.page.open(OTHER);
  // The answer comes after the switch: a refusal.
  h.relay.silent = false;
  h.relay.refuse = () => "blocked: team limit reached";
  h.relay.events = h.relay.events.filter((e) => e.id !== h.relay.received[0]!.id);
  h.relay.published.length = 0;
  await h.until(() => h.relay.received.length >= 2, "re-sent after the timeout", 5000);
  await new Promise((r) => setTimeout(r, 100));
  w.page.open(TEAM);
  await h.until(() => /Not sent: blocked: team limit reached/.test(h.text()), "refusal shown on return");
  assert.ok(h.button("Retry"));
  w.page.stop();
});

test("review r1: a CLOSED subscription is asked again on its own, without dropping the connection", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
    },
  });
  const h = w.h;
  await h.until(() => /No messages yet/.test(h.text()), "room open");
  const sock = h.relay.open()[0]!;
  const closed = sock.closeSubs((f) => f.some((x) => x["#h"]?.[0] === TEAM && x.kinds?.[0] === 9 && x.limit === PAGE_SIZE_TEST), "error: database read failed");
  assert.equal(closed.length, 1);
  const before = h.relay.reqs.length;
  await h.until(() => h.relay.reqs.length > before, "the room asked again", 3000);
  assert.equal(h.relay.sockets.length, 1, "same connection");
  h.relay.inject(msg(w.alice, TEAM, "after the re-ask", T + 5));
  await h.until(() => texts(h).includes("after the re-ask"), "live again");
  w.page.stop();
});

test("review r1: a malformed EVENT from the relay is ignored, not thrown", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
    },
  });
  const h = w.h;
  await h.until(() => /No messages yet/.test(h.text()), "room open");
  const sock = h.relay.open()[0]!;
  const sub = [...sock.subs.keys()].find((id) => sock.subs.get(id)!.some((f) => f["#h"]?.[0] === TEAM && f.limit === PAGE_SIZE_TEST))!;
  const errors: unknown[] = [];
  const onErr = (e: unknown) => errors.push(e);
  process.on("uncaughtException", onErr);
  sock.raw(["EVENT", sub, { id: "x", pubkey: "zz", created_at: 1, kind: 9, tags: "not-an-array", content: "bad", sig: 5 }]);
  h.relay.inject(msg(w.alice, TEAM, "good one", T + 6));
  await h.until(() => texts(h).includes("good one"), "the next good event");
  process.off("uncaughtException", onErr);
  assert.deepEqual(errors, []);
  assert.deepEqual(texts(h), ["good one"]);
  w.page.stop();
});

test("review r1: an empty room that misses a burst of more than 50 while offline gets all of it", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
    },
  });
  const h = w.h;
  await h.until(() => /No messages yet/.test(h.text()), "room open");
  const atDrop = h.relay.reqs.length;
  h.relay.dropAll();
  for (let i = 0; i < 70; i++) h.relay.events.push(msg(w.alice, TEAM, "burst " + i, T + 10 + i));
  await h.until(() => texts(h).length === 70, "the whole burst", 5000);
  // The room itself catches up from when it was opened (minus 900 s), not with its first-page limit.
  // (The experts' roster lines are read again too, by their own "#a" filters: not the room's.)
  const again = h.relay.reqs.slice(atDrop).filter((r) => !r.filters.some((f) => f["#a"]) && r.filters.some((f) => f["#h"]?.length === 1 && f["#h"][0] === TEAM && f.kinds?.[0] === 9));
  assert.ok(again.length >= 1);
  assert.ok(again.every((r) => r.filters.every((f) => f.limit === undefined && f.since === T - 900)), JSON.stringify(again.map((r) => r.filters)));
  w.page.stop();
});

test("review r1: a message signed by a clock a little behind arrives live in another team", async () => {
  const w = await world({
    hash: "#" + OTHER,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
      h.relay.events.push(...team(relaySk, OTHER, "Current", [me]));
      h.env.local.setItem(OPENED_KEY, JSON.stringify([TEAM, OTHER]));
    },
  });
  const h = w.h;
  await h.until(() => teamsShown(h).length === 2, "team listed");
  assert.equal(h.qa(".team .dot").length, 0);
  h.relay.inject(msg(w.alice, TEAM, "from a slow clock", T - 120));
  await h.until(() => h.qa(".team .dot").length === 1, "unread dot");
  w.page.stop();
});

test("review r1: bidi and invisible characters are shown escaped, and a link stops before them", () => {
  const h = harness();
  const nodes = renderText(h.env.doc, "pay https://example.com/\u202Egpj.exe now \u200Bhi");
  const links = nodes.filter((n) => n.nodeType === 1) as HTMLAnchorElement[];
  assert.deepEqual(links.map((a) => a.getAttribute("href")), ["https://example.com/"]);
  assert.equal(links[0]!.getAttribute("dir"), "ltr");
  const shown = nodes.map((n) => n.textContent).join("");
  assert.equal(shown, "pay https://example.com/\\u{202e}gpj.exe now \\u{200b}hi");
  assert.ok(!/[\u202a-\u202e\u200b]/.test(shown));
});

test("review r2: stopping the page clears a CLOSED subscription's retry timer", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
    },
  });
  const h = w.h;
  await h.until(() => /No messages yet/.test(h.text()), "room open");
  // From here timers are recorded, not run, so the retry is still waiting when the page stops.
  const timers = (w.page as any).env.timers as { setTimeout: Function; clearTimeout: Function };
  const clearReal = timers.clearTimeout;
  const made: object[] = [];
  const cleared = new Set<unknown>();
  timers.setTimeout = () => {
    const t = {};
    made.push(t);
    return t;
  };
  timers.clearTimeout = (t: unknown) => {
    cleared.add(t);
    clearReal(t);
  };
  const sock = h.relay.open()[0]!;
  sock.closeSubs((f) => f.some((x) => x["#h"]?.[0] === TEAM && x.kinds?.[0] === 9), "error: database read failed");
  await h.until(() => made.length > 0, "a retry armed");
  w.page.stop();
  assert.ok(made.every((t) => cleared.has(t)), "every timer armed after the CLOSED was cleared");
});

test("review r2: my message echoed before its OK replaces the Sending row instead of adding a second one", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
      h.relay.events.push(msg(alice, TEAM, "earlier", T - 60));
    },
  });
  const h = w.h;
  await h.until(() => texts(h).includes("earlier") && !!h.root.querySelector("#compose"), "room open");
  // The relay stores and echoes the event but its OK is late.
  h.relay.silent = true;
  (h.q("#compose") as HTMLTextAreaElement).value = "mine";
  submit(h.q("form.send"));
  await h.until(() => h.relay.published.length === 1, "stored and echoed");
  await new Promise((r) => setTimeout(r, 20));
  assert.deepEqual(texts(h), ["earlier", "mine"]);
  assert.ok(!/Sending…/.test(h.text()), h.text());
  w.page.stop();
});

test("review r2: Retry that cannot sign keeps the refused row and its Retry, across a team switch", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
      h.relay.events.push(...team(relaySk, OTHER, "Other", [me, getPublicKey(alice)]));
    },
  });
  const h = w.h;
  await h.until(() => !!h.root.querySelector("#compose") && teamsShown(h).length === 2, "composer");
  h.relay.refuse = () => "rate-limited: slow down";
  (h.q("#compose") as HTMLTextAreaElement).value = "keep me";
  submit(h.q("form.send"));
  await h.until(() => /Not sent: rate-limited/.test(h.text()), "refused");
  const signer = (w.page as any).signer;
  signer.sign = async () => {
    throw new Error("the prompt was cancelled");
  };
  h.button("Retry").click();
  await h.until(() => /Could not sign the message/.test(h.text()), "sign error shown");
  w.page.open(OTHER);
  w.page.open(TEAM);
  await h.until(() => /Not sent: rate-limited/.test(h.text()), "refused row back");
  assert.ok(h.button("Retry"));
  assert.equal(h.relay.received.length, 1, "nothing else sent");
  w.page.stop();
});

test("review r2: a refusal reason with bidi characters is shown escaped", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
    },
  });
  const h = w.h;
  await h.until(() => !!h.root.querySelector("#compose"), "composer");
  h.relay.refuse = () => "blocked: \u202Egpj.exe";
  (h.q("#compose") as HTMLTextAreaElement).value = "x";
  submit(h.q("form.send"));
  await h.until(() => /Not sent: blocked/.test(h.text()), "refused");
  const status = h.q(".msg.failed .status").textContent!;
  assert.ok(!status.includes("\u202E"), JSON.stringify(status));
  assert.match(status, /\\u\{202e\}gpj\.exe/i);
  w.page.stop();
});


test("review r3: a refused leave shows the relay's reason with bidi characters escaped", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
    },
  });
  const h = w.h;
  await h.until(() => !!h.root.querySelector("#compose"), "composer");
  h.relay.refuse = (ev) => (ev.kind === 9001 ? "blocked: \u202Egpj.exe" : null);
  h.confirmAnswer.value = true;
  if (!h.qa("#more-panel").length) h.button("More options").click();
  h.button("Leave").click();
  await h.until(() => /did not let you leave/.test(h.text()), "refused");
  assert.ok(!h.text().includes("\u202E"));
  assert.match(h.text(), /did not let you leave: blocked: \\u\{202e\}gpj\.exe/i);
  w.page.stop();
});


test("starter: the same signing key always gets one ID, other keys are independent", () => {
  const a = "ab".repeat(32);
  assert.equal(starterId(a), "4b78157f-57ea-82d7-a99a-cbb2e606b64c");
  assert.notEqual(starterId(a), starterId("cd".repeat(32)));
  assert.match(starterId(a), /^[0-9a-f]{8}-[0-9a-f]{4}-8[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
});

test("starter: keep skeletons through delayed creation, then show retry on refusal", async () => {
  const w = await world({setup({h}) { h.relay.silent = true; }});
  const {h} = w;
  try {
    await h.until(() => h.relay.published.some(e => e.kind === 9007), "waiting for creation");
    assert.doesNotMatch(h.text(), /not in a team yet|No teams yet|Choose a team|maxplayer team invite/);
    assert.ok(h.root.querySelector(".teams[aria-busy=true] .sk"));
    assert.ok(h.root.querySelector(".messages[aria-busy=true] .sk-invite"));
    assert.ok(h.root.querySelector(".messages[aria-busy=true] .sk-invite + .sk-expert"));
    assert.ok(h.root.querySelector(".composer .sk-compose"));
    const create = h.relay.published.find(e => e.kind === 9007)!;
    h.relay.open()[0]!.raw(["OK", create.id, false, "refused"]);
    await h.until(() => h.text().includes("Try again"), "retry after failed setup");
    assert.equal(h.qa(".teams[aria-busy], .messages[aria-busy]").length, 0);
  } finally { w.page.stop(); }
});

test("starter: offer a matching card to connect an expert alongside the agent invite", async () => {
  const w = await world({setup({h, me, relaySk}) {
    const channel = starterId(me);
    h.relay.refuse = e => {
      if (e.kind === 9007) {
        h.relay.inject(relayEvent(relaySk, 39000, [["d", channel], ["name", "Bob's Team"], ["private"]]));
        h.relay.inject(relayEvent(relaySk, 39002, [["d", channel], ["p", me, "", "owner"]]));
      }
      if (e.kind === 9000) h.relay.inject(relayEvent(relaySk, 39002, [["d", channel], ["p", me, "", "owner"], ["p", e.tags[1]![1]!]], T+1));
      return null;
    };
  }});
  const {h} = w;
  try {
    await h.until(() => !!h.root.querySelector(".expert-offer"), "expert offer");
    const offer = h.q(".connect-frame.expert-offer");
    assert.equal(offer.getAttribute("aria-label"), "Connect an expert");
    assert.equal(offer.querySelector("h2")?.textContent, "Connect an expert");
    assert.match(offer.querySelector("p")!.textContent!, /frontier expert.*plan a trip.*build an app.*second opinion/);
    assert.equal(offer.querySelector(".btn.primary")?.textContent, "Browse experts");
    assert.equal(h.qa(".attachments-setting").length, 0, "no permissions form in the starter conversation");
    h.button("More options").click();
    h.button("Files").click();
    assert.equal(h.qa("#files-panel input[name=attachments]:not(:disabled)").length, 3);
    h.button("More options").click();
    // One action, beside the invite: browse, not a default expert.
    assert.equal(h.qa(".expert-offer button").length, 1);
    assert.equal(h.qa("#experts-panel").length, 0);
    h.button("Browse experts").click();
    assert.equal(h.qa("#experts-panel .expert-card").length, EXPERTS.length);
    // Short visible label; the accessible name says which expert.
    assert.deepEqual([...new Set(h.qa("#experts-panel .expert-card button").map((b) => b.textContent))], ["Add"]);
    assert.equal(h.q("#experts-panel .expert-card button").getAttribute("aria-label"), "Add Advisor");
    assert.equal(h.q("#experts-toggle").getAttribute("aria-expanded"), "true");
    assert.deepEqual(h.qa("#experts-panel .expert-handle").map((x) => x.textContent), EXPERTS.map((e) => "@" + e.id));
    assert.match(h.q("#experts-panel").textContent!, /Free experts from Maxplayer\. Experts only see messages you address to them\./);
  } finally { w.page.stop(); }
});

test("starter: private owner creation, invite key, then a live agent retires the card", async () => {
  let waitingScreen = "";
  let release!: () => void;
  const w = await world({setup({h, me, relaySk}) {
    const channel = starterId(me);
    release = h.service.hold("/account/team/invite");
    h.env.session.setItem("maxplayer-label:" + me, "Bob");
    h.relay.refuse = e => {
      if (e.kind === 9007) {
        waitingScreen = h.text();
        h.relay.inject(relayEvent(relaySk, 39000, [["d", channel], ["name", "Bob's Team"], ["private"]]));
        h.relay.inject(relayEvent(relaySk, 39002, [["d", channel], ["p", me, "", "owner"]]));
      }
      if (e.kind === 9000) {
        const inviteKey = e.tags[1]![1]!;
        h.relay.inject(relayEvent(relaySk, 39002, [["d", channel], ["p", me, "", "owner"], ["p", inviteKey]], T+1));
      }
      return null;
    };
  }});
  const {h, me, relaySk, alice} = w;
  const channel = starterId(me);
  // Record every inserted node: a message skeleton swapped out in the same tick never shows in a poll.
  let sawMessageSkeleton = false;
  const seen = new (h.window as any).MutationObserver((records: any[]) => {
    for (const r of records) for (const n of r.addedNodes) {
      if (n.nodeType === 1 && (n.matches(".sk-msg, .sk-msgs") || n.querySelector(".sk-msg"))) sawMessageSkeleton = true;
    }
  });
  seen.observe(h.root, { subtree: true, childList: true });
  try {
    await h.until(() => !!h.root.querySelector(".invite-pending[aria-busy=true] .sk-invite"), "waiting on invite");
    assert.equal(h.qa(".messages .connect-frame").length, 2);
    assert.equal(h.qa(".messages .expert-offer button").length, 1);
    assert.equal(h.qa(".connect-card, .sk-msg, .sk-expert, .invite-pending button, .invite-pending textarea").length, 0);
    assert.doesNotMatch(h.text(), /Creating your invite|Connect your agent|Copy instructions|No messages yet/);
    release();
    await h.until(() => h.text().includes("Copy instructions"), "connect card");
    seen.disconnect();
    assert.equal(sawMessageSkeleton, false, "the starter room never paints a message skeleton");
    assert.equal(h.qa(".invite-pending, .sk-invite").length, 0);
    assert.match(waitingScreen, /Loading your teams/);
    assert.doesNotMatch(waitingScreen, /No teams yet|not in a team yet/);
    assert.equal(h.qa(".teams[aria-busy], .messages[aria-busy]").length, 0);
    const [create, invite] = h.relay.published;
    assert.equal(create!.kind, 9007);
    assert.equal(create!.pubkey, me);
    assert.deepEqual(create!.tags.slice(0,5), [["h", channel], ["name", "Bob's Team"], ["visibility", "private"], ["channel_type", "stream"], ["about", "maxplayer-team/1 " + me]]);
    assert.equal(invite!.kind, 9000);
    assert.deepEqual(teamsShown(h), ["Bob's Team"]);
    const prompt = `Read https://www.maxplayer.ai/join/${TOKEN} and join this team for me`;
    assert.equal(h.q<HTMLTextAreaElement>(".connect-card textarea").value, prompt);
    let copied = "";
    Object.defineProperty(h.window.navigator, "clipboard", {
      configurable: true, value: { writeText: async (text: string) => { copied = text; } },
    });
    h.button("Copy instructions").click();
    assert.equal(copied, prompt);
    assert.equal(h.relay.published.some(e => e.kind === 9), false);
    // Stored but not pushed: a relay can omit the replacement from the live subscription.
    h.relay.events.push(relayEvent(relaySk, 39002, [["d", channel], ["p", me, "", "owner"], ["p", getPublicKey(alice)]], T+2));
    await h.until(() => !h.text().includes("Connect your agent"), "agent joined");
    assert.match(h.text(), /new member joined/);
    assert.equal(h.service.calls.filter(c => c.path.endsWith("/invite")).length, 1);
  } finally { w.page.stop(); }
});

test("members list: any member can open Invite members on the right; it adds the invite key, makes a link, copies it, and reuses it", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      // A team made elsewhere (CLI): I am a plain member, not the owner; the invite key is not in it yet.
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice)]));
      // The relay lists the invite key once a member adds it.
      h.relay.refuse = (e) => {
        if (e.kind === 9000) h.relay.inject(relayEvent(relaySk, 39002, [["d", TEAM], ["p", me, "", "member"], ["p", getPublicKey(alice), "", "member"], ["p", INVITE_PUBKEY, "", "member"]], T + 1));
        return null;
      };
    },
  });
  const { h, me } = w;
  try {
    await h.until(() => h.qa("#members-toggle").length === 1, "header");
    assert.equal(h.qa("#invite-toggle").length, 0, "only inside the members list");
    h.q<HTMLButtonElement>("#members-toggle").click();
    const invite = () => h.q<HTMLButtonElement>("#invite-toggle");
    assert.equal(invite().textContent, "Invite members");
    assert.equal(invite().getAttribute("aria-expanded"), "false");
    assert.equal(h.q(".members-panel").lastElementChild, invite() as never, "after the names, on the right");
    invite().click();
    assert.equal(invite().getAttribute("aria-expanded"), "true");
    assert.equal(h.window.document.activeElement, invite() as never, "focus stays on the button");
    await h.until(() => h.qa("#invite-members textarea").length === 1, "the invite");
    const added = h.relay.published.filter((e) => e.kind === 9000);
    assert.equal(added.length, 1, "the invite key is added first");
    assert.deepEqual(added[0]!.tags, [["h", TEAM], ["p", INVITE_PUBKEY]]);
    assert.equal(added[0]!.pubkey, me);
    const link = "https://www.maxplayer.ai/join/" + TOKEN;
    assert.equal(h.q<HTMLTextAreaElement>("#invite-members textarea").value, "Read " + link + " and join this team for me");
    assert.match(h.q("#invite-members").textContent!, /Invite members.*send a person the link.*Share privately/s);
    let copied = "";
    Object.defineProperty(h.window.navigator, "clipboard", { configurable: true, value: { writeText: async (text: string) => { copied = text; } } });
    h.button("Copy link").click();
    await h.until(() => copied === link, "link copied");
    h.button("Copy instructions").click();
    await h.until(() => copied.startsWith("Read "), "instructions copied");
    assert.equal(h.relay.published.some((e) => e.kind === 9), false, "never a team message");
    // Escape closes the list and the invite; opening again reuses this tab's link.
    h.q(".room-head").dispatchEvent(new (h.window as any).KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    assert.equal(h.qa("#members-list, #invite-members").length, 0);
    h.q<HTMLButtonElement>("#members-toggle").click();
    assert.equal(invite().getAttribute("aria-expanded"), "false", "the list opens with the invite closed");
    invite().click();
    await h.until(() => h.qa("#invite-members textarea").length === 1, "the invite again");
    assert.equal(h.service.calls.filter((c) => c.path.endsWith("/invite")).length, 1, "one link, reused");
    invite().click();
    assert.equal(h.qa("#invite-members").length, 0, "a second click closes it");
  } finally { w.page.stop(); }
});

test("members list: an expired invite offers Create new invite", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice), INVITE_PUBKEY]));
      h.env.session.setItem("maxplayer-connect:" + me + ":" + TEAM, JSON.stringify({ link: "https://www.maxplayer.ai/join/" + "x".repeat(43), expires: h.env.now() - 500 }));
    },
  });
  const { h } = w;
  try {
    await h.until(() => h.qa("#members-toggle").length === 1, "header");
    h.q<HTMLButtonElement>("#members-toggle").click();
    h.q<HTMLButtonElement>("#invite-toggle").click();
    await h.until(() => h.text().includes("Create new invite"), "expired");
    assert.equal(h.service.calls.length, 0);
    h.button("Create new invite").click();
    await h.until(() => h.qa("#invite-members textarea").length === 1, "a new link");
    assert.equal(h.service.calls.filter((c) => c.path.endsWith("/invite")).length, 1);
    assert.equal(h.relay.published.filter((e) => e.kind === 9000).length, 0, "the invite key is already in the team");
  } finally { w.page.stop(); }
});

test("members list: switching teams closes Invite members; coming back starts it closed", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice), INVITE_PUBKEY]));
      h.relay.events.push(...team(relaySk, TEAM2, "Other", [me, getPublicKey(alice)]));
    },
  });
  const { h } = w;
  try {
    await h.until(() => h.qa("#members-toggle").length === 1, "header");
    h.q<HTMLButtonElement>("#members-toggle").click();
    h.q<HTMLButtonElement>("#invite-toggle").click();
    await h.until(() => h.qa("#invite-members textarea").length === 1, "the invite");
    h.q<HTMLAnchorElement>('.team a[data-channel="' + TEAM2 + '"]').click();
    await h.until(() => h.q("#members-toggle")?.textContent === "2 members", "other team");
    h.q<HTMLAnchorElement>('.team a[data-channel="' + TEAM + '"]').click();
    await h.until(() => h.q("#members-toggle")?.textContent === "2 members" && h.q(".room-title h2")?.textContent === "Crew", "back");
    assert.equal(h.qa("#invite-members").length, 0, "the box did not come back open");
  } finally { w.page.stop(); }
});

test("members list: the invite box keeps focus on its own controls when the header is rebuilt", async () => {
  const w = await world({
    hash: "#" + TEAM,
    setup: ({ h, me, relaySk, alice }) => {
      h.relay.events.push(...team(relaySk, TEAM, "Crew", [me, getPublicKey(alice), INVITE_PUBKEY]));
      h.env.session.setItem("maxplayer-connect:" + me + ":" + TEAM, JSON.stringify({ link: "https://www.maxplayer.ai/join/" + "x".repeat(43), expires: h.env.now() - 500 }));
    },
  });
  const { h, relaySk, alice } = w;
  try {
    await h.until(() => h.qa("#members-toggle").length === 1, "header");
    h.q<HTMLButtonElement>("#members-toggle").click();
    h.q<HTMLButtonElement>("#invite-toggle").click();
    await h.until(() => h.qa("#invite-new").length === 1, "expired");
    h.q<HTMLButtonElement>("#invite-new").focus();
    h.q<HTMLButtonElement>("#invite-new").click();
    await h.until(() => h.qa("#invite-copy").length === 1, "a new link");
    // The button that had focus is gone: focus goes back to Invite members, not elsewhere.
    assert.equal(h.window.document.activeElement?.id, "invite-toggle");
    h.q<HTMLButtonElement>("#invite-copy").focus();
    // Another member adds an expert: the header is rebuilt ("2 members and 1 expert").
    const x = EXPERTS[0]!;
    h.relay.inject(finalizeEvent({ kind: 9, created_at: T + 5, tags: [["h", TEAM], ["a", "30340:" + x.pubkey + ":maxplayer-seller"], ["expert_roster", "added", x.pubkey]], content: "Added the expert." }, alice));
    await h.until(() => h.q("#members-toggle")?.textContent === "2 members and 1 expert", "rebuilt");
    assert.equal(h.window.document.activeElement?.id, "invite-copy");
    void relaySk;
  } finally { w.page.stop(); }
});

test("first-team card and Invite members make one link between them, and a join keeps it for Invite members", async () => {
  let release!: () => void;
  const w = await world({setup({h, me, relaySk}) {
    const channel = starterId(me);
    release = h.service.hold("/account/team/invite");
    h.env.session.setItem("maxplayer-label:" + me, "Bob");
    h.relay.refuse = e => {
      if (e.kind === 9007) {
        h.relay.inject(relayEvent(relaySk, 39000, [["d", channel], ["name", "Bob's Team"], ["private"]]));
        h.relay.inject(relayEvent(relaySk, 39002, [["d", channel], ["p", me, "", "owner"]]));
      }
      if (e.kind === 9000) h.relay.inject(relayEvent(relaySk, 39002, [["d", channel], ["p", me, "", "owner"], ["p", e.tags[1]![1]!]], T+1));
      return null;
    };
  }});
  const {h, me, relaySk, alice} = w;
  const channel = starterId(me);
  try {
    await h.until(() => !!h.root.querySelector(".invite-pending"), "the card is making a link");
    h.q<HTMLButtonElement>("#members-toggle").click();
    h.q<HTMLButtonElement>("#invite-toggle").click();
    await new Promise((r) => setTimeout(r, 100));
    release();
    await h.until(() => h.qa("#invite-members textarea").length === 1 && h.text().includes("Connect your agent"), "both show the link");
    assert.equal(h.service.calls.filter((c) => c.path.endsWith("/invite")).length, 1, "one link");
    assert.equal(h.relay.published.filter((e) => e.kind === 9000).length, 1, "one invite-key add");
    // Someone joins: the card retires; the link stays for Invite members.
    h.relay.events.push(relayEvent(relaySk, 39002, [["d", channel], ["p", me, "", "owner"], ["p", INVITE_PUBKEY], ["p", getPublicKey(alice)]], T+2));
    await h.until(() => !h.text().includes("Connect your agent"), "card retired");
    assert.ok(h.env.session.getItem("maxplayer-connect:" + me + ":" + channel), "the link is still saved");
  } finally { w.page.stop(); }
});

test("starter: an unopened team invite suppresses automatic creation", async () => {
  const w = await world({setup({h, me, relaySk}) {
    h.relay.events.push(...team(relaySk, OTHER, "Invited", [me]));
  }});
  try {
    await w.h.until(() => teamsShown(w.h).includes("Invited"), "pending invite");
    assert.equal(w.h.service.calls.length, 0);
    assert.equal(w.h.relay.published.length, 0);
    await w.h.until(() => !!w.h.root.querySelector("#teams-toggle"), "team picker available");
    assert.equal(w.h.qa("#compose, .room-head a").length, 0);
    assert.equal(w.h.window.location.hash, "");
  } finally { w.page.stop(); }
});

for (const expired of [false, true]) {
  test("starter: reload reuses the team with an " + (expired ? "expired" : "active") + " link", async () => {
    const w = await world({setup({h, me, sk, relaySk}) {
      h.relay.events.push(finalizeEvent(starterTemplate(TEAM, me, "Bob", T), sk),
        relayEvent(relaySk, 39000, [["d", TEAM], ["name", "Bob's Team"], ["private"]]),
        relayEvent(relaySk, 39002, [["d", TEAM], ["p", me, "", "owner"], ["p", INVITE_PUBKEY]]));
      h.env.session.setItem("maxplayer-connect:" + me + ":" + TEAM, JSON.stringify({
        link: "https://www.maxplayer.ai/join/" + "x".repeat(43), expires: h.env.now() + (expired ? -500 : 100000),
      }));
    }});
    const {h} = w;
    try {
      if (expired) {
        await h.until(() => h.text().includes("Create new invite"), "expired");
        h.button("Create new invite").click();
      }
      await h.until(() => h.text().includes("Copy instructions"), "copy");
      assert.equal(h.service.calls.filter(c => c.path.endsWith("/invite")).length, expired ? 1 : 0);
      assert.equal(h.relay.published.length, 0);
    } finally { w.page.stop(); }
  });
}

test("starter: do not recreate a previous starter after leaving", async () => {
  const w = await world({setup({h, me, sk, relaySk}) {
    h.relay.events.push(finalizeEvent(starterTemplate(TEAM, me, "Bob", T), sk),
      relayEvent(relaySk, 39000, [["d", TEAM], ["name", "Bob's Team"], ["private"]]),
      relayEvent(relaySk, 39002, [["d", TEAM]]));
  }});
  try {
    await w.h.until(() => w.h.text().includes("No teams yet"), "empty chat");
    assert.equal(w.h.service.calls.length, 0);
    assert.equal(w.h.relay.published.length, 0);
  } finally { w.page.stop(); }
});

test("create team: validate, submit once, open the private room and scope its invite", async () => {
  const { h, page, me } = await world({hash: "#" + TEAM, setup({h, me, relaySk}) {
    h.relay.events.push(...team(relaySk, TEAM, "Existing", [me]));
    h.relay.refuse = e => {
      const id = e.tags[0]![1]!;
      if (e.kind === 9007) {
        h.relay.inject(relayEvent(relaySk, 39000, [["d", id], ["name", e.tags[1]![1]!], ["private"]]));
        h.relay.inject(relayEvent(relaySk, 39002, [["d", id], ["p", me, "", "owner"]]));
      } else if (e.kind === 9000) {
        h.relay.inject(relayEvent(relaySk, 39002, [["d", id], ["p", me, "", "owner"], ["p", e.tags[1]![1]!]], T+1));
      }
      return null;
    };
  }});
  try {
    await h.until(() => !!h.qa(".team-plus:not([disabled])").length, "plus enabled");
    h.q(".team-plus").click();
    const input = h.q<HTMLInputElement>("#team-name");
    const form = h.q("dialog form");
    input.value = "<invalid>";
    submit(form);
    assert.equal(h.q<HTMLElement>("dialog .error").hidden, false);
    assert.equal(h.relay.published.length, 0);
    input.value = "  Design's Lab  ";
    submit(form);
    submit(form);
    await h.until(() => h.text().includes("Copy instructions"), "new team's card");
    const creates = h.relay.published.filter(e => e.kind === 9007);
    assert.equal(creates.length, 1);
    const id = creates[0]!.tags[0]![1]!;
    assert.notEqual(id, starterId(me));
    assert.deepEqual(creates[0]!.tags.slice(1), [["name", "Design's Lab"], ["visibility", "private"],
      ["channel_type", "stream"], ["about", "maxplayer-team/1 " + me], ["client", "web-team-v1"]]);
    assert.equal(h.q(".team.current a").getAttribute("data-channel"), id);
    assert.equal(teamsShown(h).length, 2);
    assert.equal(h.relay.published[1]!.tags[0]![1], id);
    page.open(TEAM);
    assert.equal(h.qa(".connect-card").length, 0);
    page.open(id);
    await h.until(() => h.text().includes("Copy instructions"), "card restored");
    assert.equal(h.service.calls.filter(c => c.path.endsWith("/invite")).length, 1);
  } finally { page.stop(); }
});

test("create team: missing owner confirmation keeps the old room and retries the same ID", async () => {
  const {h, page} = await world({hash: "#" + TEAM, setup({h, me, relaySk}) {
    h.relay.events.push(...team(relaySk, TEAM, "Existing", [me]));
  }});
  try {
    await h.until(() => !!h.qa(".team-plus:not([disabled])").length, "plus enabled");
    h.q(".team-plus").click();
    h.q<HTMLInputElement>("#team-name").value = "New";
    const form = h.q("dialog form");
    for (let i = 1; i <= 2; i++) {
      submit(form);
      await h.until(() => h.text().includes("Try again") && h.relay.received.length >= i, "retry");
    }
    assert.equal(h.relay.received.length, 2);
    assert.deepEqual(h.relay.received[0]!.tags, h.relay.received[1]!.tags);
    assert.equal(h.service.calls.length, 0);
    assert.equal(h.q(".team.current a").getAttribute("data-channel"), TEAM);
    h.button("Cancel").click();
    assert.equal(h.qa("dialog[open]").length, 0);
  } finally { page.stop(); }
});

test("create team: dismiss a pending request without switching rooms on a late reply", async () => {
  const {h, page} = await world({hash: "#" + TEAM, setup({h, me, relaySk}) {
    h.relay.events.push(...team(relaySk, TEAM, "Existing", [me]));
    h.relay.refuse = e => {
      const id = e.tags[0]![1]!;
      h.relay.inject(relayEvent(relaySk, 39000, [["d", id], ["name", "New"], ["private"]]));
      h.relay.inject(relayEvent(relaySk, 39002, [["d", id], ["p", me, "", "owner"]]));
      return null;
    };
  }});
  try {
    await h.until(() => !!h.qa(".team-plus:not([disabled])").length, "plus enabled");
    h.q(".team-plus").click();
    h.q<HTMLInputElement>("#team-name").value = "New";
    submit(h.q("dialog form"));
    h.button("Dismiss").click();
    await h.until(() => teamsShown(h).includes("New") && !h.q<HTMLButtonElement>(".team-plus").disabled, "confirmed");
    assert.equal(h.q(".team.current a").getAttribute("data-channel"), TEAM);
    assert.equal(h.service.calls.length, 0);
  } finally { page.stop(); }
});

test("create team: rejected retry recovers the stored creation by channel, then clears join notice on switch", async () => {
  const {h, page, me, relaySk, alice} = await world({hash: "#" + TEAM, setup({h, me, relaySk}) {
    h.relay.events.push(...team(relaySk, TEAM, "Existing", [me]));
  }});
  try {
    await h.until(() => !!h.qa(".team-plus:not([disabled])").length, "ready");
    const socket = h.relay.open()[0]!;
    const send = socket.send.bind(socket);
    socket.send = data => {
      const [kind, id, ...filters] = JSON.parse(data);
      // The broad history query misses our creation; the exact lookup can still find it.
      if (kind === "REQ" && filters.some((f: {kinds: number[]; "#h"?: string[]}) => f.kinds.includes(9007) && !f["#h"])) {
        socket.raw(["EOSE", id]);
        return;
      }
      send(data);
    };
    h.relay.refuse = e => {
      if (e.kind !== 9007) return null;
      const id = e.tags[0]![1]!;
      h.relay.events.push(e, relayEvent(relaySk, 39000, [["d", id], ["name", "New"], ["private"]]),
        relayEvent(relaySk, 39002, [["d", id], ["p", me, "", "owner"]]));
      return "channel already exists";
    };
    h.q(".team-plus").click();
    h.q<HTMLInputElement>("#team-name").value = "New";
    submit(h.q("dialog form"));
    await h.until(() => h.text().includes("Copy instructions"), "recovered card");
    const id = h.relay.received[0]!.tags[0]![1]!;
    assert.equal(h.q(".team.current a").getAttribute("data-channel"), id);
    h.relay.inject(relayEvent(relaySk, 39002, [["d", id], ["p", me, "", "owner"], ["p", getPublicKey(alice)]], T+2));
    await h.until(() => h.text().includes("A new member joined"), "joined");
    page.open(TEAM);
    page.open(id);
    await h.until(() => h.text().includes("No messages yet"), "notice cleared");
  } finally { page.stop(); }
});

test("create team: a member is not the owner, and stopping while pending keeps + disabled", async () => {
  const {h, page} = await world({hash: "#" + TEAM, setup({h, me, relaySk}) {
    h.relay.events.push(...team(relaySk, TEAM, "Existing", [me]));
    h.relay.refuse = e => {
      if (e.kind === 9007) h.relay.events.push(...team(relaySk, e.tags[0]![1]!, "New", [me]));
      return null;
    };
  }});
  try {
    await h.until(() => !!h.qa(".team-plus:not([disabled])").length, "ready");
    h.q(".team-plus").click();
    const input = h.q<HTMLInputElement>("#team-name");
    input.value = "New";
    submit(h.q("dialog form"));
    await h.until(() => h.text().includes("Try again"), "owner required");
    assert.equal(h.service.calls.length, 0);
    assert.equal(h.q(".team.current a").getAttribute("data-channel"), TEAM);
    h.relay.silent = true;
    input.value = "Another";
    submit(h.q("dialog form"));
    await h.until(() => h.relay.received.length === 2, "pending");
    page.stop();
    await new Promise(r => setTimeout(r, 0));
    assert.ok(h.q<HTMLButtonElement>(".team-plus").disabled);
  } finally { page.stop(); }
});

test("installed chat restores only opened teams, below explicit links", async () => {
  const w = await world({ setup: ({ h, me, relaySk, alice }) => {
    h.relay.events.push(...team(relaySk, TEAM, "One", [me]), ...team(relaySk, TEAM2, "Two", [me]),
      msg(alice, TEAM2, "newer", T + 1));
    h.env.local.setItem(OPENED_KEY, JSON.stringify([TEAM, TEAM2]));
  } });
  const { h } = w;
  await h.until(() => h.qa("#compose").length > 0, "initial room");
  w.page.stop();
  const launch = async (hash: string) => {
    const env = chatEnv(h);
    env.location.hash = hash;
    const page = new ChatPage({ ...env, standalone: true });
    await page.start();
    return page;
  };
  const first = await launch("#" + TEAM);
  assert.equal(h.env.local.getItem("chat.last." + w.me), TEAM);
  first.stop();
  const next = await launch("");
  assert.equal(h.env.location.hash, "#" + TEAM);
  next.stop();
  h.env.local.setItem(OPENED_KEY, JSON.stringify([TEAM2]));
  const pending = await launch("");
  assert.equal(h.env.location.hash, "#" + TEAM2);
  pending.stop();
});

test("installed chat without a key explains recovery before leaving chat", async () => {
  const h = harness({ url: "https://app.maxplayer.ai/chat" });
  const page = new ChatPage({ ...chatEnv(h), standalone: true });
  await page.start();
  assert.match(h.text(), /backup file/);
  assert.deepEqual(h.navigated, []);
  assert.equal(await new KeyStore(h.env.idb).load(), null);
  h.q("button").click();
  assert.deepEqual(h.navigated, ["/"]);
  assert.equal(h.env.session.getItem(RETURN_KEY), "/chat");
});

test("a draft stays in its team through disconnection and clears on send", async () => {
  const w = await world({ standalone: true, hash: "#" + TEAM, setup: ({ h, me, relaySk }) => {
    h.relay.events.push(...team(relaySk, TEAM, "One", [me]), ...team(relaySk, TEAM2, "Two", [me]));
  } });
  const { h, page } = w;
  const box = () => h.q<HTMLTextAreaElement>("#compose");
  await h.until(() => h.qa("#compose").length > 0, "composer");
  box().value = "still typing";
  box().dispatchEvent(new h.window.Event("input") as unknown as globalThis.Event);
  page.open(TEAM2);
  assert.equal(box().value, "");
  page.open(TEAM);
  assert.equal(box().value, "still typing");
  h.relay.dropAll();
  await h.until(() => h.q<HTMLButtonElement>("#send-button").disabled, "offline");
  assert.ok(!h.q(".conn").hidden, "explain disabled Send before submit");
  assert.equal(h.q(".conn").textContent, "Reconnecting…");
  submit(h.q("form.send"));
  assert.equal(box().value, "still typing");
  assert.match(h.q(".conn").textContent ?? "", /Reconnecting/, "status stays visible");
  await h.until(() => !h.q<HTMLButtonElement>("#send-button").disabled, "reconnected");
  submit(h.q("form.send"));
  assert.equal(h.env.session.getItem("maxplayer-draft:" + w.me + ":" + TEAM), null);
  page.stop();
});

test("cold offline launch stays on the cached page and resumes once online", async () => {
  const h = harness({ url: "https://app.maxplayer.ai/chat" });
  const page = new ChatPage(chatEnv(h));
  Object.defineProperty(h.window.navigator, "onLine", { value: false, configurable: true });
  await page.start();
  assert.match(h.text(), /offline/);
  assert.deepEqual(h.navigated, []);
  Object.defineProperty(h.window.navigator, "onLine", { value: true });
  h.window.dispatchEvent(new h.window.Event("online"));
  await h.until(() => h.navigated.length === 1, "resume");
  assert.deepEqual(h.navigated, ["/"]);
});

test("installed chat: background time does not trigger a banner; foreground immediately shows the outage and retries once", async () => {
  let down = false, attempts = 0;
  const { h, page } = await world({ standalone: true, hash: "#" + TEAM, setup({ h, me, relaySk }) {
    h.relay.events.push(...team(relaySk, TEAM, "Crew", [me]));
    const connect = h.relay.factory;
    h.relay.factory = url => {
      attempts++;
      if (down) throw new Error("offline");
      return connect(url);
    };
  } });
  const visibility = (value: "visible" | "hidden") => {
    Object.defineProperty(h.window.document, "visibilityState", { configurable: true, value });
    h.window.document.dispatchEvent(new h.window.Event("visibilitychange"));
  };
  try {
    await h.until(() => !!h.root.querySelector("#compose"), "room");
    const line = h.q(".conn");
    const initial = attempts;
    visibility("hidden");
    visibility("visible");
    assert.equal(attempts, initial, "leave a healthy socket alone");
    visibility("hidden");
    down = true;
    h.relay.dropAll();
    await h.until(() => attempts >= initial + 3, "background retries");
    assert.ok(line.hidden, "no banner while hidden");
    const before = attempts;
    visibility("visible");
    assert.equal(attempts, before + 1, "retry now instead of waiting out backoff");
    assert.ok(!line.hidden, "show the outage on return");
    assert.match(line.textContent ?? "", /Reconnecting/);
    down = false;
    visibility("hidden");
    visibility("visible");
    await h.until(() => !h.q<HTMLButtonElement>("#send-button").disabled, "reconnected");
    assert.ok(line.hidden);
    assert.equal(h.relay.sockets.filter(s => s.authed).length, 2);
  } finally { page.stop(); }
});

test("a push opens only an already-opened member team, highlights once, preserves drafts and unread state", async () => {
  const { h, page, me } = await world({ hash: "#" + TEAM, setup: ({ h, me, relaySk, alice }) => {
    h.relay.events.push(...team(relaySk, TEAM, "One", [me]), ...team(relaySk, TEAM2, "Two", [me]),
      ...team(relaySk, OTHER, "Unopened", [me]), msg(alice, TEAM2, "Pushed", T + 1));
  } });
  await h.until(() => h.qa("#compose").length > 0, "composer");
  const box = h.q<HTMLTextAreaElement>("#compose");
  box.value = "unfinished";
  box.dispatchEvent(new h.window.Event("input") as unknown as globalThis.Event);
  const generation = crypto.randomUUID();
  const click = async (channel: string) => {
    await pushState(h.idb, s => {
      s.active = { owner: me, generation, token: "", focus_token: "", fingerprint: "", key_id: "" };
      s.target = { generation, team: channel, event: h.relay.events.find(e => e.content === "Pushed")!.id, expires: Number.MAX_SAFE_INTEGER };
    });
    await (page as any).openPush(channel, generation);
  };
  await click(OTHER);
  assert.ok(!h.env.local.getItem(OPENED_KEY)?.includes(OTHER));
  h.env.local.setItem(OPENED_KEY, JSON.stringify([TEAM, TEAM2]));
  await click(TEAM2);
  await h.until(() => h.qa(".push-target").length > 0, "push target");
  assert.match(h.q(".push-target").textContent!, /Pushed/);
  assert.ok(!h.env.local.getItem(READ_KEY)?.includes(TEAM2));
  page.open(TEAM);
  assert.equal(h.q<HTMLTextAreaElement>("#compose").value, "unfinished");
  page.stop();
});

test("offline push waits for reconnect, then rechecks membership and consumes the click once", async () => {
  const { h, page, me } = await world({ standalone: true, hash: "#" + TEAM, setup: ({ h, me, relaySk, alice }) => {
    h.relay.events.push(...team(relaySk, TEAM, "One", [me]), ...team(relaySk, TEAM2, "Two", [me]),
      msg(alice, TEAM, "Still here", T), msg(alice, TEAM2, "Delayed", T + 1));
  } });
  try {
    await h.until(() => h.qa("#compose").length > 0, "composer");
    await h.until(() => texts(h).includes("Still here"), "current messages");
    const box = h.q<HTMLTextAreaElement>("#compose");
    box.value = "unfinished";
    box.dispatchEvent(new h.window.Event("input") as unknown as globalThis.Event);
    h.env.local.setItem(OPENED_KEY, JSON.stringify([TEAM, TEAM2]));
    const generation = crypto.randomUUID();
    const event = h.relay.events.find(e => e.content === "Delayed")!.id;
    await pushState(h.idb, s => {
      s.active = { owner: me, generation, token: "", focus_token: "", fingerprint: "", key_id: "" };
      s.target = { generation, team: TEAM2, event, expires: Number.MAX_SAFE_INTEGER };
    });
    h.relay.dropAll();
    await h.until(() => (page as any).connState !== "online", "offline");
    await (page as any).openPush(TEAM2, generation);
    assert.ok(texts(h).includes("Still here"));
    assert.ok(!texts(h).includes("Delayed"));
    assert.ok(h.q("#compose") === box);
    assert.equal(box.value, "unfinished");
    assert.ok(h.q<HTMLButtonElement>("#send-button").disabled);
    assert.ok(!h.q(".conn").hidden);
    assert.equal(await pushState(h.idb, s => s.target?.event), event);
    await h.until(() => h.qa(".push-target").length > 0, "resumed click");
    assert.match(h.q(".push-target").textContent!, /Delayed/);
    assert.equal(await pushState(h.idb, s => s.target), undefined);
    assert.equal(await (page as any).openPush(TEAM2, generation), false);
  } finally { page.stop(); }
});

test("a push during discovery waits for opened member teams before resuming without a hash", async () => {
  const sk = generateSecretKey(), relaySk = generateSecretKey(), alice = generateSecretKey();
  const me = getPublicKey(sk), generation = crypto.randomUUID();
  const h = harness({ url: "https://app.maxplayer.ai/chat" });
  await new KeyStore(h.idb).save({ type: "local", secretKey: sk, savedAt: 1 });
  h.service.relaySelf = getPublicKey(relaySk);
  h.relay.members.add(me);
  const event = msg(alice, TEAM2, "Early click", T + 1);
  h.relay.events.push(...team(relaySk, TEAM, "One", [me]), ...team(relaySk, TEAM2, "Two", [me]),
    ...team(relaySk, OTHER, "Invite", [me]), event);
  h.env.local.setItem(OPENED_KEY, JSON.stringify([TEAM, TEAM2, crypto.randomUUID()]));
  await pushState(h.idb, s => {
    s.active = { owner: me, generation, token: "", focus_token: "", fingerprint: "", key_id: "" };
    s.target = { generation, team: TEAM2, event: event.id, expires: Number.MAX_SAFE_INTEGER };
  });
  const seeded: string[][] = [];
  const bell = h.env.doc.createElement("button");
  let dialog!: { opening(): void; closed(): void };
  bell.textContent = "Notifications";
  const tip = h.env.doc.createElement("div");
  tip.className = "install-tip";
  const page = new ChatPage({ ...chatEnv(h), install: { button: h.env.doc.createElement("button"), tip }, push(ctx) {
    dialog = ctx;
    ctx.navigate(TEAM2, generation);
    return {
      guide: h.env.doc.createElement("aside"), button: bell, show() {}, stop() {}, updateFocus() {}, opened() {},
      teamsDiscovered(complete) { if (complete) seeded.push(ctx.teams().sort()); },
    };
  } });
  const read = (page as any).readMembership.bind(page);
  let release!: () => void;
  const gate = new Promise<void>(resolve => { release = resolve; });
  (page as any).readMembership = async (all: boolean) => { await gate; return read(all); };
  try {
    const started = page.start();
    await h.until(() => !!(page as any).pendingPush, "click deferred");
    assert.ok(h.env.doc.querySelector(".room-notices > .conn + .install-tip + aside"));
    assert.equal(h.q(".messages").getAttribute("aria-busy"), "true", "keep the loading frame");
    assert.deepEqual(seeded, []);
    assert.equal(await pushState(h.idb, s => s.target?.event), event.id);
    release();
    await started;
    assert.deepEqual(seeded, [[TEAM, TEAM2]]);
    await h.until(() => h.qa(".push-target").length > 0, "early push target");
    assert.ok(!h.q("#team-panel").contains(bell));
    h.button("More options").click();
    assert.equal(h.q("#more-panel").firstElementChild, bell);
    dialog.opening();
    assert.equal(h.qa("#more-panel").length, 0, "the menu closes before the dialog opens");
    assert.equal(h.env.doc.activeElement, h.q("#more-toggle"));
    (page as any).renderHeaderQuietly(); // A name loads behind the dialog and replaces the toggle.
    h.env.doc.body.focus();
    dialog.closed();
    assert.equal(h.env.doc.activeElement, h.q("#more-toggle"));
    assert.match(h.q(".push-target").textContent!, /Early click/);
    assert.equal(await pushState(h.idb, s => s.target), undefined);
  } finally { release(); page.stop(); }
});
