/**
 * Experts in the chat page (docs/specs/web-chat-experts.md): add one, address it, see it think and
 * answer; it is never a member and never gets messages not addressed to it.
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { IDBFactory } from "fake-indexeddb";
import { finalizeEvent, generateSecretKey, getPublicKey, type Event } from "nostr-tools/pure";
import { ChatPage, EXPERTS_KEY } from "../src/chat.ts";
import { KeyStore } from "../src/store.ts";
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

async function open(opts: { others?: number; extension?: boolean; market?: MarketOptions } = {}) {
  const sk = generateSecretKey();
  const me = getPublicKey(sk);
  const idb = new IDBFactory();
  const nostr = opts.extension ? {
    getPublicKey: async () => me,
    signEvent: async (t: any) => finalizeEvent(t, sk),
  } : undefined;
  await new KeyStore(idb).save(opts.extension ? { type: "extension", pubkey: me } : { type: "local", secretKey: sk, savedAt: 1 });
  const h = harness({ idb, url: "https://account.maxplayer.ai/chat#" + TEAM, nostr: () => nostr });
  const relaySk = generateSecretKey();
  h.service.relaySelf = getPublicKey(relaySk);
  h.relay.members.add(me);
  const others = Array.from({ length: opts.others ?? 0 }, () => getPublicKey(generateSecretKey()));
  h.relay.events.push(...teamEvents(relaySk, [me, ...others]));
  const market = new FakeMarket(h.relay, opts.market);
  const env = chatEnv(h);
  env.experts = [market.expert];
  env.serviceKey = market.service;
  env.fetch = (u, i) => u.startsWith("/api/jobs/private/") ? market.fetch(u, i) : h.service.fetch(u, i);
  const page = new ChatPage(env);
  void page.start();
  await h.until(() => !!h.root.querySelector("#compose"), "the room");
  return { h, page, market, me, sk };
}

function say(h: Harness, text: string): void {
  (h.q("#compose") as HTMLTextAreaElement).value = text;
  submit(h.q("form.send"));
}

const rows = (h: Harness) => h.qa(".msg").map((e) => ({ cls: e.className, who: e.querySelector(".who")?.textContent, text: e.querySelector(".text")?.textContent, via: e.querySelector(".via")?.textContent }));

test("experts: add Advisor from the header; @advisor goes to Advisor alone; its checked answer is posted under its name, asked by me", async () => {
  const { h, page, market } = await open({ others: 1 });
  h.button("Add an expert").click();
  assert.match(h.q("#experts-panel").textContent!, /sees only the messages you address to it/);
  h.button("Add Advisor").click();
  await h.until(() => h.qa("#experts-toggle").some((b) => b.textContent === "Experts · Advisor"), "Advisor added");
  assert.equal((h.q("#compose") as HTMLTextAreaElement).placeholder, "Message or @advisor");

  say(h, "a note for the team only");
  await h.until(() => rows(h).some((r) => r.text === "a note for the team only" && !r.cls.includes("pending")), "team message");
  say(h, "@advisor is our launch plan sound?");
  await h.until(() => h.qa(".msg.asking").length > 0, "Advisor thinking");
  assert.equal(h.q(".msg.asking").getAttribute("role"), "status");
  await h.until(() => rows(h).some((r) => r.cls.includes("expert") && r.text === "Noted: is our launch plan sound?" && !r.cls.includes("pending")), "Advisor's answer", 8000);
  const answer = rows(h).find((r) => r.text === "Noted: is our launch plan sound?")!;
  assert.equal(answer.who, "Advisor");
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
  // The member list shows Advisor as an expert, not as a member.
  h.q("#members-toggle").click();
  assert.ok(h.qa("#members-list li").some((li) => li.textContent === "Advisor · expert"));
  assert.equal(h.q("#members-toggle").textContent, "2 members");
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
  h.button("Experts · Advisor").click();
  h.button("Remove").click();
  await h.until(() => market.closed.length === 1, "close follow-up");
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
  say(h, "@advisor first");
  await h.until(() => market.questions.length === 1, "first question sent", 8000);
  say(h, "@advisor second");
  await h.until(() => rows(h).filter((r) => r.cls.includes("asking")).length === 2, "second queued");
  h.button("Experts · Advisor").click();
  h.button("Remove").click();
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

test("experts: leaving a team removes its experts and their sessions", async () => {
  const { h, page, me } = await open({ others: 1 });
  h.button("Add an expert").click();
  h.button("Add Advisor").click();
  await h.until(() => h.qa("#experts-toggle").some((b) => b.textContent === "Experts · Advisor"), "added");
  h.button("Leave").click();
  await h.until(() => h.text().includes("You left"), "left");
  assert.deepEqual(JSON.parse(h.env.local.getItem(EXPERTS_KEY + ":" + me)!), {});
  page.stop();
});
