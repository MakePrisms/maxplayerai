/**
 * Experts in the chat page (docs/specs/web-chat-experts.md): add one, address it, see it think and
 * answer; it is never a member and never gets messages not addressed to it.
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { IDBFactory } from "fake-indexeddb";
import { finalizeEvent, generateSecretKey, getPublicKey, verifyEvent, type Event } from "nostr-tools/pure";
import { ChatPage, EXPERTS_KEY } from "../src/chat.ts";
import { KeyStore } from "../src/store.ts";
import type { Expert } from "../src/expert.ts";
import { tag } from "../src/private-job.ts";
import { chatEnv, harness, submit, type Harness } from "./fakes.ts";
import { FakeMarket, type MarketOptions } from "./market.ts";

const T = 1_796_900_000;
const TEAM = "aaaaaaaa-1111-4000-8000-000000000001";

function teamEvents(relaySk: Uint8Array, members: string[]): Event[] {
  const ev = (kind: number, tags: string[][]) => finalizeEvent({ kind, created_at: T, tags, content: "" }, relaySk);
  return [
    ev(9000, [["h", TEAM], ["p", members[0]!]]),
    ev(39000, [["d", TEAM], ["name", "Launch crew"], ["private"], ["closed"]]),
    ev(39002, [["d", TEAM], ...members.map((m) => ["p", m, "", "member"])]),
  ];
}

interface OpenOptions {
  others?: number;
  extension?: boolean;
  market?: MarketOptions;
  /** The expert's marketplace profile name (kind 0) and heartbeat tags (kind 30340). */
  profile?: string;
  heartbeat?: string[][];
  /** The expert's marketplace profile description (kind 0 about). */
  about?: string;
  /** The catalog, from the market's expert (default: just it). */
  experts?: (expert: Expert) => Expert[];
  /** Events on the relay before the page opens, made with the other members' keys. */
  before?: (others: Uint8Array[], market: FakeMarket) => Event[];
}

async function open(opts: OpenOptions = {}) {
  const sk = generateSecretKey();
  const me = getPublicKey(sk);
  const idb = new IDBFactory();
  const nostr = opts.extension ? {
    getPublicKey: async () => me,
    signEvent: async (t: any) => finalizeEvent(t, sk),
  } : undefined;
  await new KeyStore(idb).save(opts.extension ? { type: "extension", pubkey: me } : { type: "local", secretKey: sk, savedAt: 1 });
  const h = harness({ idb, url: "https://app.maxplayer.ai/chat#" + TEAM, nostr: () => nostr });
  const relaySk = generateSecretKey();
  h.service.relaySelf = getPublicKey(relaySk);
  h.relay.members.add(me);
  const otherSks = Array.from({ length: opts.others ?? 0 }, () => generateSecretKey());
  const others = otherSks.map((k) => getPublicKey(k));
  h.relay.events.push(...teamEvents(relaySk, [me, ...others]));
  const market = new FakeMarket(h.relay, opts.market);
  if (opts.profile) h.relay.events.push(finalizeEvent({ kind: 0, created_at: T, tags: [], content: JSON.stringify({ name: opts.profile, ...(opts.about ? { about: opts.about } : {}) }) }, market.sellerSk));
  if (opts.heartbeat) h.relay.events.push(finalizeEvent({ kind: 30340, created_at: T, tags: [["d", "maxplayer-seller"], ...opts.heartbeat], content: "" }, market.sellerSk));
  if (opts.before) h.relay.events.push(...opts.before(otherSks, market));
  const env = chatEnv(h);
  env.experts = opts.experts ? opts.experts(market.expert) : [market.expert];
  env.serviceKey = market.service;
  env.fetch = (u, i) => u.startsWith("/api/jobs/private/") ? market.fetch(u, i) : h.service.fetch(u, i);
  const page = new ChatPage(env);
  void page.start();
  await h.until(() => !!h.root.querySelector("#compose"), "the room");
  /** The same browser opening the page again (a reload): same storage, same relay. */
  const reopen = () => {
    const again = chatEnv(h);
    again.experts = env.experts;
    again.serviceKey = env.serviceKey;
    again.fetch = env.fetch;
    const p = new ChatPage(again);
    void p.start();
    return p;
  };
  return { h, page, market, me, sk, otherSks, reopen };
}

function say(h: Harness, text: string): void {
  (h.q("#compose") as HTMLTextAreaElement).value = text;
  submit(h.q("form.send"));
}

const added = (h: Harness) => h.until(() => h.qa("#experts-toggle").some((b) => b.textContent === "Add more experts"), "expert added");
const lines = (h: Harness) => h.qa(".msg.roster").map((e) => e.textContent);

/** A key press in the message box, as a person makes it. */
function press(h: Harness, key: string): void {
  h.q("#compose").dispatchEvent(new (h.window as any).KeyboardEvent("keydown", { key, bubbles: true, cancelable: true }));
}

/** Type into the box with the caret at the end, firing input as a browser does. */
function typeInBox(h: Harness, text: string): HTMLTextAreaElement {
  const box = h.q("#compose") as HTMLTextAreaElement;
  box.focus();
  box.value = text;
  box.setSelectionRange(text.length, text.length);
  box.dispatchEvent(new (h.window as any).Event("input", { bubbles: true }));
  return box;
}

const rows = (h: Harness) => h.qa(".msg").map((e) => ({ cls: e.className, who: e.querySelector(".who")?.textContent, text: e.querySelector(".text")?.textContent, via: e.querySelector(".via")?.textContent }));

test("experts: add Advisor from the header; @advisor goes to Advisor alone; its checked answer is posted under its name, asked by me", async () => {
  const { h, page, market } = await open({ others: 1 });
  h.button("Add an expert").click();
  assert.match(h.q("#experts-panel").textContent!, /Experts only see messages you address to them/);
  h.button("Add Advisor").click();
  await added(h);
  assert.equal((h.q("#compose") as HTMLTextAreaElement).placeholder, "Message");
  // Everyone in the team is told, in a line of its own, that Advisor is an expert and not a member.
  await h.until(() => lines(h).some((t) => t === "You added Advisor as an expert. It is not a member: it sees only messages that mention @advisor."), "the roster line");
  const line = h.relay.events.find((e) => e.kind === 9 && e.tags.some((t) => t[0] === "expert_roster"))!;
  assert.deepEqual(line.tags, [["h", TEAM], ["a", "30340:" + market.seller + ":maxplayer-seller"], ["expert_roster", "added", market.seller]]);
  assert.match(line.content, /^Added the expert Advisor to this team\. It is not a member: it sees only messages that mention @advisor/);

  say(h, "a note for the team only");
  await h.until(() => rows(h).some((r) => r.text === "a note for the team only" && !r.cls.includes("pending")), "team message");
  say(h, "@advisor is our launch plan sound?");
  await h.until(() => h.qa(".msg.asking").length > 0, "Advisor thinking");
  assert.equal(h.q(".msg.asking").getAttribute("role"), "status");
  await h.until(() => rows(h).some((r) => r.cls.includes("expert") && r.text === "Noted: is our launch plan sound?" && !r.cls.includes("pending")), "Advisor's answer", 8000);
  const answer = rows(h).find((r) => r.text === "Noted: is our launch plan sound?")!;
  assert.equal(answer.who, "Advisor");
  assert.equal(h.q(".msg.mine .inline-expert").textContent, "@advisor");
  assert.equal(answer.via, "asked by You");
  assert.equal(h.qa(".msg.asking").length, 0, "the thinking row is gone");

  // Advisor received only the addressed text, never the team note, and is never a member.
  assert.deepEqual(market.questions, ["is our launch plan sound?"]);
  assert.ok(!h.relay.events.some((e) => [9000, 9001].includes(e.kind) && e.tags.some((t) => t[0] === "p" && t[1] === market.seller)));
  // The team gets the answer as a kind 9: the expert's name first (plain clients), tagged with the expert and its result.
  const posted = h.relay.events.find((e) => e.kind === 9 && e.tags.some((t) => t[0] === "expert"))!;
  assert.equal(posted.content, "Advisor:\nNoted: is our launch plan sound?");
  assert.equal(posted.tags.find((t) => t[0] === "expert")![1], market.seller);
  assert.equal(tag(posted, "h"), TEAM);
  // The member list shows Advisor by name, in the experts' color, counted apart from the members.
  assert.equal(h.q("#members-toggle").textContent, "2 members and 1 expert");
  h.q("#members-toggle").click();
  const li = h.qa("#members-list li").find((x) => x.textContent === "Advisor");
  assert.ok(li, "Advisor is listed by name only");
  assert.equal(li!.className, "expert");
  page.stop();
});

test("experts: alone in a team with one expert, every message goes to it; Remove ends its session", async () => {
  const { h, page, market, me } = await open();
  h.button("Add an expert").click();
  h.button("Add Advisor").click();
  await h.until(() => (h.q("#compose") as HTMLTextAreaElement).placeholder === "Ask Advisor", "alone placeholder");
  say(h, "first question");
  await h.until(() => rows(h).some((r) => r.text === "Noted: first question" && !r.cls.includes("pending")), "answer 1", 8000);
  say(h, "second question");
  await h.until(() => rows(h).some((r) => r.text?.startsWith("Earlier you said: first question") && !r.cls.includes("pending")), "answer 2 in the same session", 8000);
  assert.equal(h.relay.events.filter((e) => e.kind === 3401).length, 1);
  assert.ok(h.env.local.getItem("maxplayer-expert:" + me + ":" + TEAM + ":advisor"));
  h.button("Add more experts").click();
  h.button("Remove").click();
  await h.until(() => market.closed.length === 1, "close follow-up");
  await h.until(() => lines(h).includes("You removed the expert Advisor."), "the removal line");
  assert.equal(h.button("Add an expert").textContent, "Add an expert");
  assert.equal(h.env.local.getItem("maxplayer-expert:" + me + ":" + TEAM + ":advisor"), null);
  assert.deepEqual(JSON.parse(h.env.local.getItem(EXPERTS_KEY + ":" + me)!), {});
  say(h, "after removal");
  await h.until(() => rows(h).some((r) => r.text === "after removal" && !r.cls.includes("pending")), "plain message");
  await new Promise((r) => setTimeout(r, 20));
  assert.deepEqual(market.questions, ["first question", "second question"]);
  page.stop();
});

test("experts: a question queued behind a running one is dropped by Remove and never runs after Add again", async () => {
  const { h, page, market } = await open({ others: 1, market: { delayMs: 600 } });
  h.button("Add an expert").click();
  h.button("Add Advisor").click();
  await added(h);
  say(h, "@advisor first");
  await h.until(() => market.questions.length === 1, "first question sent", 8000);
  say(h, "@advisor second");
  await h.until(() => rows(h).filter((r) => r.cls.includes("asking")).length === 2, "second queued");
  h.button("Add more experts").click();
  h.button("Remove").click();
  // Removed once its line is signed (a moment): then added again at once.
  await h.until(() => h.qa("#experts-panel button").some((b) => b.getAttribute("aria-label") === "Add Advisor"), "removed");
  h.button("Add Advisor").click();
  await new Promise((r) => setTimeout(r, 1200));
  assert.deepEqual(market.questions, ["first"], "the queued question went nowhere");
  assert.equal(rows(h).filter((r) => r.cls.includes("expert")).length, 0, "no answer from the removed session is posted");
  page.stop();
});

test("experts: Escape closes the experts panel and returns focus to its button", async () => {
  const { h, page } = await open();
  h.button("Add an expert").click();
  assert.equal(h.qa("#experts-panel").length, 1);
  h.q("#experts-panel button").dispatchEvent(new (h.window as any).KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  assert.equal(h.qa("#experts-panel").length, 0);
  assert.equal(h.window.document.activeElement?.id, "experts-toggle");
  page.stop();
});

test("experts: a key in a browser extension cannot open private answers, so adding is off and says why", async () => {
  const { h, page } = await open({ extension: true });
  h.button("Add an expert").click();
  assert.match(h.q("#experts-panel").textContent!, /browser extension/);
  assert.equal(h.button("Add Advisor").disabled, true);
  page.stop();
});

test("experts: leaving a team ends my sessions with its experts, and tells nobody they were removed", async () => {
  const { h, page, me } = await open({ others: 1 });
  h.button("Add an expert").click();
  h.button("Add Advisor").click();
  await added(h);
  if (!h.qa("#more-panel").length) h.button("More options").click();
  h.button("Leave").click();
  await h.until(() => h.text().includes("You left"), "left");
  assert.deepEqual(JSON.parse(h.env.local.getItem(EXPERTS_KEY + ":" + me)!), {});
  // The others keep Advisor: leaving posts no removal line.
  assert.ok(!h.relay.events.some((e) => e.tags.some((t) => t[0] === "expert_roster" && t[1] === "removed")));
  page.stop();
});

test("experts: named and described as on the marketplace (profile name and about, @handle from the name); heartbeat details are not shown", async () => {
  const { h, page, market } = await open({ others: 1, profile: "opus-mp", about: "Claude Opus 5.5 High via OpenRouter · coding and automation.",
    heartbeat: [["agents", "opencode"], ["harness_model", "opencode", "openrouter/anthropic/claude-opus-5.5[effort=high]"]] });
  h.button("Add an expert").click();
  await h.until(() => h.qa(".expert-card strong").some((e) => e.textContent === "opus-mp"), "the marketplace name");
  const card = h.qa(".expert-card").find((c) => c.querySelector("strong")?.textContent === "opus-mp")!;
  assert.equal(card.querySelector(".expert-handle")?.textContent, "@opus-mp");
  assert.equal(card.querySelector(".fine")?.textContent, "Claude Opus 5.5 High via OpenRouter · coding and automation.");
  assert.doesNotMatch(card.textContent!, /OpenCode|openrouter\/|Runs on/);
  h.button("Add opus-mp").click();
  await added(h);
  assert.equal((h.q("#compose") as HTMLTextAreaElement).placeholder, "Message");
  await h.until(() => lines(h).some((t) => t?.startsWith("You added opus-mp as an expert. It is not a member")), "the roster line");
  say(h, "@advisor not the handle any more");
  say(h, "@opus-mp is this sound?");
  await h.until(() => rows(h).some((r) => r.cls.includes("expert") && r.text === "Noted: is this sound?" && !r.cls.includes("pending")), "the answer", 8000);
  assert.equal(rows(h).find((r) => r.text === "Noted: is this sound?")!.who, "opus-mp");
  assert.deepEqual(market.questions, ["is this sound?"]);
  const posted = h.relay.events.find((e) => e.kind === 9 && e.tags.some((t) => t[0] === "expert"))!;
  assert.equal(posted.content, "opus-mp:\nNoted: is this sound?");
  page.stop();
});

test("incoming handles: preserve text, skip emails, unknown handles, markup and links", async () => {
  const content = "Hey (@SaGe), me@sage @sage-2 https://example.com/@sage <b>hi</b>";
  const { h, page } = await open({ others: 2, before: ([sender, sage]) => [
    finalizeEvent({ kind: 0, created_at: T, tags: [], content: JSON.stringify({ name: "Sage" }) }, sage!),
    finalizeEvent({ kind: 9, created_at: T, tags: [["h", TEAM]], content }, sender!),
  ] });
  try {
    await h.until(() => !!h.root.querySelector(".msg .inline-member"), "inline mention");
    assert.deepEqual(h.qa(".msg .inline-member").map(el => el.textContent), ["@SaGe"]);
    assert.equal(h.q(".msg .text").textContent, content);
    assert.equal(h.q(".msg .text a").textContent, "https://example.com/@sage");
    assert.equal(h.qa(".msg .text b").length, 0);
  } finally { page.stop(); }
});

test("member mentions: select two members, notify once each, and never infer from pasted text", async () => {
  const { h, page, market, otherSks } = await open({ others: 2, extension: true, before: keys =>
    keys.map((sk, i) => finalizeEvent({ kind: 0, created_at: T, tags: [], content: JSON.stringify({ name: i ? "Sage" : "Bob Browser" }) }, sk)) });
  try {
    await h.until(() => page.displayName(getPublicKey(otherSks[0]!)) === "Bob Browser", "member names");
    const box = typeInBox(h, "@bo");
    assert.equal(h.q("#mention-list [role=option]").textContent, "@bob-browserMember");
    press(h, "Enter");
    assert.equal(box.value, "@bob-browser ");
    typeInBox(h, box.value + "@sa");
    h.q("#mention-list [role=option]").click();
    assert.equal(box.value, "@bob-browser @sage ");
    typeInBox(h, box.value + "@sage hi");
    const posts = () => h.relay.events.filter(e => e.kind === 9);
    submit(h.q("form.send"));
    await h.until(() => posts().length === 1, "signed mention");
    const event = posts()[0]!;
    assert.ok(verifyEvent(JSON.parse(JSON.stringify(event))));
    assert.deepEqual(event.tags, [["h", TEAM], ...otherSks.map(sk => ["p", getPublicKey(sk)])]);
    assert.equal(event.content, "@bob-browser @sage @sage hi");
    assert.deepEqual(h.qa(".msg.mine .inline-member").map(el => el.textContent), ["@bob-browser", "@sage", "@sage"]);
    typeInBox(h, "@sa");
    press(h, "Tab");
    typeInBox(h, "plain message");
    typeInBox(h, "quoted @sage and user@bob-browser");
    submit(h.q("form.send"));
    await h.until(() => posts().length === 2, "ordinary message");
    assert.deepEqual(posts()[1]!.tags, [["h", TEAM]]);
    assert.deepEqual(market.questions, []);
  } finally { page.stop(); }
});

test("member mentions: a restored draft keeps a renamed member but prunes a stale selection", async () => {
  const { h, page, me, otherSks, reopen } = await open({ others: 2 });
  const old = h.q("#compose");
  page.stop();
  const key = "maxplayer-draft:" + me + ":" + TEAM;
  const [kept, stale] = otherSks.map(sk => getPublicKey(sk));
  h.env.session.setItem(key, "@old-name hi");
  h.env.session.setItem(key + ":mentions", JSON.stringify([["old-name", kept], ["gone", stale]]));
  const again = reopen();
  try {
    await h.until(() => !!h.root.querySelector("#compose") && h.q("#compose") !== old, "restored draft");
    submit(h.q("form.send"));
    const post = () => h.relay.events.find(e => e.kind === 9 && e.content === "@old-name hi");
    await h.until(() => !!post(), "restored post");
    assert.deepEqual(post()!.tags, [["h", TEAM], ["p", kept]]);
  } finally { again.stop(); }
});

test("member mentions: duplicate labels cannot take the expert handle or start an expert job", async () => {
  const { h, page, market, otherSks } = await open({ others: 2, before: keys =>
    keys.map(sk => finalizeEvent({ kind: 0, created_at: T, tags: [], content: JSON.stringify({ name: "Advisor" }) }, sk)) });
  try {
    h.button("Add an expert").click();
    h.button("Add Advisor").click();
    await added(h);
    await h.until(() => otherSks.every(sk => page.displayName(getPublicKey(sk)) === "Advisor"), "both names");
    const box = typeInBox(h, "@advisor");
    const handles = h.qa("#mention-list .member-handle").map(e => e.textContent);
    assert.equal(new Set(handles).size, 2);
    for (const handle of handles) assert.match(handle!, /^@advisor-[0-9]{4}$/);
    assert.equal(h.q("#mention-list .expert-handle").textContent, "@advisor");
    press(h, "Enter");
    const content = box.value + "hi";
    say(h, content);
    const sent = () => h.relay.events.find(e => e.kind === 9 && e.content === content);
    await h.until(() => !!sent(), "member post");
    assert.deepEqual(sent()!.tags, [["h", TEAM], ["p", otherSks.map(sk => getPublicKey(sk)).sort()[0]]]);
    assert.deepEqual(market.questions, []);
  } finally { page.stop(); }
});

test("experts: @ in the box lists the team's experts; typing narrows it, Enter puts the whole handle in and does not send", async () => {
  const { h, page } = await open({ others: 1, profile: "opus-mp" });
  h.button("Add an expert").click();
  await h.until(() => h.qa(".expert-card strong").some((e) => e.textContent === "opus-mp"), "the name");
  h.button("Add opus-mp").click();
  await added(h);
  typeInBox(h, "hey @");
  assert.equal(h.q("#mention-list").hidden, false);
  assert.deepEqual(h.qa("#mention-list .mention-role").map(o => o.textContent), ["Member", "Expert"]);
  assert.equal(h.q("#mention-list .expert-handle").textContent, "@opus-mp");
  assert.equal(h.q("#mention-list .expert-handle").parentElement!.textContent, "@opus-mpExpert");
  typeInBox(h, "hey @zz-no-such-handle");
  assert.equal(h.q("#mention-list").hidden, true, "nothing matches: no list");
  const box = typeInBox(h, "hey @op");
  assert.equal(box.getAttribute("aria-activedescendant"), "mention-0");
  const before = h.relay.events.filter((e) => e.kind === 9).length;
  press(h, "Enter");
  assert.equal(box.value, "hey @opus-mp ");
  assert.equal(h.q("#mention-list").hidden, true);
  assert.equal(h.relay.events.filter((e) => e.kind === 9).length, before, "Enter chose the expert; nothing was sent");
  typeInBox(h, "@");
  press(h, "Escape");
  assert.equal(h.q("#mention-list").hidden, true);
  typeInBox(h, "mail me@op");
  assert.equal(h.q("#mention-list").hidden, true, "an address is not a mention");
  page.stop();
});

test("experts: another member's roster line, however old, adds the expert here too; their removal ends my session", async () => {
  const { h, page, market, otherSks } = await open({ others: 1, market: {},
    before: (sks, m) => [
      finalizeEvent({ kind: 9, created_at: T + 1, tags: [["h", TEAM], ["a", "30340:" + m.seller + ":maxplayer-seller"], ["expert_roster", "added", m.seller]], content: "Added the expert Advisor to this team." }, sks[0]!),
      // More than a page of messages after it: the line is not in the newest 50.
      ...Array.from({ length: 60 }, (_, i) => finalizeEvent({ kind: 9, created_at: T + 2 + i, tags: [["h", TEAM]], content: "chatter " + i }, sks[0]!)),
    ] });
  await added(h);
  assert.equal(h.q("#members-toggle").textContent, "2 members and 1 expert");
  assert.equal((h.q("#compose") as HTMLTextAreaElement).placeholder, "Message");
  say(h, "@advisor what do you think?");
  await h.until(() => rows(h).some((r) => r.text === "Noted: what do you think?" && !r.cls.includes("pending")), "my own answer", 8000);
  // The other member removes Advisor: it goes for me too, and my session with it is closed.
  h.relay.inject(finalizeEvent({ kind: 9, created_at: T + 500, tags: [["h", TEAM], ["a", "30340:" + market.seller + ":maxplayer-seller"], ["expert_roster", "removed", market.seller]], content: "Removed the expert Advisor from this team." }, otherSks[0]!));
  await h.until(() => h.qa("#experts-toggle").some((b) => b.textContent === "Add an expert"), "Advisor gone here");
  await h.until(() => market.closed.length === 1, "my session closed");
  assert.ok(lines(h).some((t) => t?.endsWith("removed the expert Advisor.")));
  page.stop();
});

test("experts: a refused removal changes nothing (the team still has the expert, my session stays); a second click does not post twice", async () => {
  const { h, page, market } = await open({ others: 1 });
  h.button("Add an expert").click();
  h.button("Add Advisor").click();
  await added(h);
  say(h, "@advisor hello");
  await h.until(() => rows(h).some((r) => r.text === "Noted: hello" && !r.cls.includes("pending")), "an answer, so a session to close", 8000);
  h.relay.refuse = (e: Event) => e.tags.some((t) => t[0] === "expert_roster" && t[1] === "removed") ? "blocked: try later" : null;
  h.button("Add more experts").click();
  // Remove is off while the added line is still on its way.
  await h.until(() => h.qa("#experts-panel button").some((b) => b.textContent === "Remove" && !(b as HTMLButtonElement).disabled), "Remove ready");
  const remove = h.button("Remove");
  remove.click();
  remove.click();
  await h.until(() => h.qa(".msg.roster.failed").length === 1, "the refused removal");
  assert.equal(h.qa(".msg.roster.failed").length, 1, "one removal line, not two");
  assert.equal(h.q("#members-toggle").textContent, "2 members and 1 expert", "the refused line did not remove Advisor");
  await new Promise((r) => setTimeout(r, 100));
  assert.deepEqual(market.closed, [], "this browser's session with Advisor is still open");
  // Retry stores the removal: now it goes, here too.
  h.relay.refuse = () => null;
  h.button("Retry").click();
  await h.until(() => h.q("#members-toggle").textContent === "2 members", "removed on retry");
  await h.until(() => market.closed.length === 1, "the session closed");
  page.stop();
});

test("experts: a refused roster line is retried with its tags, so it stays a roster line", async () => {
  const { h, page } = await open({ others: 1 });
  h.relay.refuse = (e: Event) => e.tags.some((t) => t[0] === "expert_roster") ? "blocked: try later" : null;
  h.button("Add an expert").click();
  h.button("Add Advisor").click();
  await h.until(() => h.qa(".msg.roster.failed").length === 1, "the refused line");
  // Refused: the team never heard, so Advisor is not added here either.
  assert.equal(h.q("#experts-toggle").textContent, "Add an expert");
  h.relay.refuse = () => null;
  const retry = h.button("Retry");
  retry.click();
  retry.click();
  await h.until(() => h.relay.events.some((e) => e.tags.some((t) => t[0] === "expert_roster")), "stored on retry");
  await added(h);
  await new Promise((r) => setTimeout(r, 50));
  assert.equal(h.relay.events.filter((e) => e.tags.some((t) => t[0] === "expert_roster")).length, 1, "a double click on Retry posts once");
  page.stop();
});

test("experts: a page reloaded mid-question picks the question up again for an expert another member added", async () => {
  const { h, page, market, reopen } = await open({ others: 1, before: (sks, m) => [
    finalizeEvent({ kind: 9, created_at: T + 1, tags: [["h", TEAM], ["a", "30340:" + m.seller + ":maxplayer-seller"], ["expert_roster", "added", m.seller]], content: "Added the expert Advisor to this team." }, sks[0]!),
  ] });
  await added(h);
  const release = market.hold();
  say(h, "@advisor still there?");
  await h.until(() => h.relay.events.some((e) => e.kind === 3401), "the question offered", 8000);
  // A reload: storage as the page left it (a closed tab runs nothing more; a stopped page here
  // still settles its in-flight work, so its last writes are undone).
  const local = h.env.local as Storage;
  const saved = Array.from({ length: local.length }, (_, i) => local.key(i)!).map((k) => [k, local.getItem(k)!] as const);
  page.stop();
  await new Promise((r) => setTimeout(r, 100));
  for (const [k, v] of saved) local.setItem(k, v);
  const again = reopen();
  await h.until(() => rows(h).some((r) => r.cls.includes("asking")), "the saved question picked up again", 8000);
  release();
  await h.until(() => rows(h).some((r) => r.cls.includes("expert") && r.text === "Noted: still there?" && !r.cls.includes("pending")), "the answer", 8000);
  assert.deepEqual(market.questions, ["still there?"], "asked once");
  again.stop();
});

test("experts: a handle another expert has (its name or its catalog id) falls back to the catalog id", async () => {
  const twinSk = generateSecretKey(), twin: Expert = { id: "researcher", name: "Researcher", pubkey: getPublicKey(twinSk), about: "Research." };
  const thirdSk = generateSecretKey(), third: Expert = { id: "fable", name: "Fable", pubkey: getPublicKey(thirdSk), about: "Code." };
  const { h, page } = await open({ others: 1, profile: "researcher", before: () => [
    finalizeEvent({ kind: 0, created_at: T, tags: [], content: JSON.stringify({ name: "twin-mp" }) }, twinSk),
    finalizeEvent({ kind: 0, created_at: T, tags: [], content: JSON.stringify({ name: "twin-mp" }) }, thirdSk),
  ], experts: (m) => [m, twin, third] });
  h.button("Add an expert").click();
  await h.until(() => h.qa(".expert-card strong").some((e) => e.textContent === "twin-mp"), "the names");
  const handles = h.qa(".expert-card").map((c) => c.querySelector("strong")!.textContent + " " + c.querySelector(".expert-handle")!.textContent);
  assert.deepEqual(handles, ["researcher @advisor", "twin-mp @researcher", "twin-mp @fable"]);
  page.stop();
});

test("experts: Retry of a refused answer posts it once, however fast it is clicked", async () => {
  const { h, page } = await open({ others: 1 });
  h.button("Add an expert").click();
  h.button("Add Advisor").click();
  await added(h);
  h.relay.refuse = (e: Event) => e.tags.some((t) => t[0] === "expert") ? "blocked: try later" : null;
  say(h, "@advisor ok?");
  await h.until(() => h.qa(".msg.failed").length === 1, "the refused answer", 8000);
  h.relay.refuse = () => null;
  const retry = h.button("Retry");
  retry.click();
  await new Promise((r) => setTimeout(r, 1100));
  retry.click();
  await h.until(() => h.relay.events.some((e) => e.tags.some((t) => t[0] === "expert")), "stored on retry");
  await new Promise((r) => setTimeout(r, 100));
  assert.equal(h.relay.events.filter((e) => e.tags.some((t) => t[0] === "expert")).length, 1);
  page.stop();
});

const free = [["rate", "0"], ["takes_payment", "none"], ["accepting", "y"], ["admits_targeted", "open"]];

test("community: search, back, explicit mention only, private answer, reload and remove", async () => {
  const { h, page, market, reopen } = await open({
    experts: () => [], profile: "Pixel", about: "Accessibility and design", heartbeat: free,
  });
  let active = page;
  try {
    const handle = "@pixel";
    h.button("Add an expert").click();
    assert.equal(h.qa(".expert-card").length, 0);
    h.button("All experts").click();
    await h.until(() => h.qa(".expert-handle").some(x => x.textContent === handle), "community profile");
    const search = h.q("#expert-search") as HTMLInputElement;
    const type = (value: string) => {
      search.value = value;
      search.dispatchEvent(new (h.window as any).Event("input", { bubbles: true }));
    };
    type("missing");
    assert.equal(h.q(".expert-empty").textContent, "No matching experts.");
    for (const q of ["ACCESSIBILITY", "pixel", handle]) {
      type(q);
      assert.equal(h.qa(".expert-card").length, 1);
    }
    h.button("Back to Maxplayer experts").click();
    assert.equal(h.window.document.activeElement?.id, "experts-all");
    h.button("All experts").click();
    h.button("Add Pixel " + handle).click();
    await added(h);
    assert.equal((h.q("#compose") as HTMLTextAreaElement).placeholder, "Message");
    say(h, "team only");
    await h.until(() => rows(h).some(r => r.text === "team only" && !r.cls.includes("pending")), "normal message");
    say(h, handle + " review the layout");
    await h.until(() => rows(h).some(r => r.text === "Noted: review the layout"), "community reply", 8000);
    assert.deepEqual(market.questions, ["review the layout"]);
    assert.equal(h.q(".msg.expert .tag").textContent, "Community expert");
    page.stop();
    active = reopen();
    await added(h);
    h.button("Add more experts").click();
    h.button("All experts").click();
    await h.until(() => h.qa(".expert-handle").some(x => x.textContent === handle), "profile after reload");
    h.button("Remove Pixel " + handle).click();
    await h.until(() => !active.addedExperts(TEAM).length, "removed");
  } finally { active.stop(); }
});

test("community: excludes official keys and withdraws a listing when the seller switches to paid", async () => {
  const { h, page, market } = await open({ heartbeat: free });
  try {
    h.button("Add an expert").click();
    h.button("All experts").click();
    await h.until(() => h.q("#experts-panel").textContent!.includes("No free"), "no duplicate official");
    const sk = generateSecretKey();
    const update = (tags: string[][], at: number) => h.relay.inject(finalizeEvent({ kind: 30340, created_at: at,
      tags: [["d", "maxplayer-seller"], ...tags], content: "" }, sk));
    update(free, T);
    await h.until(() => h.qa(".expert-card").length === 1, "free seller");
    assert.ok(!h.q(".expert-handle").textContent!.includes(market.seller.slice(0, 12)));
    update([["rate", "20"], ["takes_payment", "sat"], ...free.slice(2)], T + 1);
    await h.until(() => !h.qa(".expert-card").length, "paid listing removed");
  } finally { page.stop(); }
});

test("community: a copied official name cannot intercept an official mention", async () => {
  const { h, page, market } = await open({
    profile: "Advisor", heartbeat: free,
    experts: e => [{ ...e, pubkey: getPublicKey(generateSecretKey()) }],
  });
  try {
    h.button("Add an expert").click();
    h.button("All experts").click();
    await h.until(() => h.qa(".expert-handle").some(x => /^@advisor-[0-9]{4}$/.test(x.textContent!)), "distinct handle");
    const handle = h.q(".expert-handle").textContent!;
    h.button("Add Advisor " + handle).click();
    await added(h);
    say(h, "@advisor official only");
    await h.until(() => rows(h).some(r => r.text === "@advisor official only" && !r.cls.includes("pending")), "team copy");
    say(h, handle + " community only");
    await h.until(() => rows(h).some(r => r.text === "Noted: community only"), "reply", 8000);
    assert.deepEqual(market.questions, ["community only"]);
  } finally { page.stop(); }
});

test("community: Retry rechecks free availability and never stores a local roster override", async () => {
  const { h, page, market } = await open({ experts: () => [], profile: "Pixel", heartbeat: free });
  try {
    h.relay.refuse = e => e.tags.some(t => t[0] === "expert_roster") ? "try later" : null;
    h.button("Add an expert").click();
    h.button("All experts").click();
    await h.until(() => h.qa(".expert-card strong").some(x => x.textContent === "Pixel"), "free seller");
    h.button("Add Pixel @pixel").click();
    await h.until(() => !!h.qa(".msg.roster.failed").length, "refused add");
    h.relay.refuse = null;
    const update = (tags: string[][], at: number) => h.relay.inject(finalizeEvent({ kind: 30340, created_at: at,
      tags: [["d", "maxplayer-seller"], ...tags], content: "" }, market.sellerSk));
    h.button("Add an expert").click();
    h.button("All experts").click();
    update([["rate", "20"], ["takes_payment", "sat"], ...free.slice(2)], T + 1);
    await h.until(() => !h.qa(".expert-card").length, "no longer free");
    h.button("Retry").click();
    assert.match(h.q(".composer .error").textContent!, /not available for free/);
    assert.equal(page.addedExperts(TEAM).length, 0);
    assert.equal(h.relay.received.filter(e => e.tags.some(t => t[0] === "expert_roster")).length, 1);
    update(free, T + 2);
    h.button("Add an expert").click();
    h.button("All experts").click();
    await h.until(() => !!h.qa(".expert-card").length, "available again");
    h.button("Retry").click();
    await added(h);
    await h.until(() => !h.qa(".msg.roster.failed, .msg.pending").length, "stored");
    assert.equal(page.addedExperts(TEAM)[0]?.pubkey, market.seller);
    assert.equal((page as any).localExperts(TEAM).length, 0);
  } finally { page.stop(); }
});

test("community: a new seller cannot inherit a rostered mention after reload", async () => {
  const { h, page, market, reopen, me } = await open({ experts: () => [], profile: "Pixel", heartbeat: free });
  let active = page;
  try {
    h.button("Add an expert").click();
    h.button("All experts").click();
    await h.until(() => h.qa(".expert-handle").some(x => x.textContent === "@pixel"), "original");
    const pins = () => JSON.parse(h.env.local.getItem(EXPERTS_KEY + ":" + me + ":handles") ?? "{}");
    assert.deepEqual(pins(), {});
    h.button("Add Pixel @pixel").click();
    await added(h);
    assert.equal(pins().pixel, market.seller);
    page.stop();
    h.relay.events = h.relay.events.filter(e => e.pubkey !== market.seller);
    const other = generateSecretKey();
    h.relay.events.push(
      finalizeEvent({ kind: 0, created_at: T, tags: [], content: JSON.stringify({ name: "Pixel" }) }, other),
      finalizeEvent({ kind: 30340, created_at: T, tags: [["d", "maxplayer-seller"], ...free], content: "" }, other));
    active = reopen();
    await h.until(() => !!h.root.querySelector("#compose"), "reload");
    h.button("Add an expert").click();
    h.button("All experts").click();
    await h.until(() => h.qa(".expert-card strong").some(x => x.textContent === "Pixel"), "new seller");
    assert.match(h.q(".expert-handle").textContent!, /^@pixel-[0-9]{4}$/);
  } finally { active.stop(); }
});
