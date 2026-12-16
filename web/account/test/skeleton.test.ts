/**
 * bob (2026-12-11): no "Loading…" screens between the account page and the chat, one skeleton.
 * The static first paint and the script's skeleton are the same markup, so nothing flickers.
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { Window } from "happy-dom";
import { accountSkeleton, chatSkeleton, starterSkeleton } from "../src/skeleton.ts";

const read = (p: string) => readFileSync(new URL("../" + p, import.meta.url), "utf8");

function firstPaint(page: string): { cls: string | null; html: string; text: string } {
  const main = read("public/" + page).match(/<main id="app"( class="([^"]*)")?>([\s\S]*?)<\/main>/);
  assert.ok(main, page);
  const html = main[3]!.replace(/<noscript>[\s\S]*?<\/noscript>/, "");
  return { cls: main[2] ?? null, html, text: html.replace(/<[^>]+>/g, "") };
}

test("index.html starts with the account skeleton the script shows, and no loading text in sight", () => {
  const doc = new Window().document as unknown as Document;
  const p = firstPaint("index.html");
  assert.equal(p.html, accountSkeleton(doc).outerHTML);
  assert.equal(p.cls, null);
  assert.doesNotMatch(p.html, /<h1|…/);
  assert.match(p.html, /<p class="sr-only" role="status">Loading your account<\/p>/, "screen readers still hear it");
});

test("chat.html starts with the chat skeleton the script shows, in main.chat-root", () => {
  const doc = new Window().document as unknown as Document;
  const p = firstPaint("chat.html");
  assert.equal(p.html, chatSkeleton(doc).outerHTML);
  assert.equal(p.cls, "chat-root");
  const chat = chatSkeleton(doc);
  assert.equal(chat.querySelectorAll(".sk-row").length, 1);
  assert.equal(chat.querySelectorAll(".sk-msg").length, 0);
  assert.equal(chat.querySelectorAll(".messages .connect-frame").length, 0, "team not known yet");
  assert.ok(chat.querySelector(".room-head .sk-title"));
  assert.ok(chat.querySelector(".composer .sk-compose"));
  assert.equal(chat.querySelector(".messages button, .messages textarea"), null);
  assert.doesNotMatch(p.html, /<h1|…/);
});

test("only starter setup reserves the matching agent and expert cards", () => {
  const doc = new Window().document as unknown as Document;
  const list = doc.createElement("div");
  list.append(...starterSkeleton(doc));
  assert.ok(list.querySelector(".sk-invite .invite-box"));
  assert.equal(list.querySelectorAll(".connect-frame[aria-hidden=true] .sk-btn").length, 2);
  assert.ok(list.querySelector(".sk-invite + .sk-expert .sk-expert-copy"));
  assert.equal(list.querySelector("button, textarea"), null);
});

test("no step of either page says Loading… or similar on screen", () => {
  for (const f of ["src/app.ts", "src/chat.ts"]) {
    const src = read(f);
    for (const gone of ['"Loading…"', '"Checking your account…"', '"Almost done…"', '"Opening chat…"', '"Opening web chat…"', '"Opening your account…"', '"Loading your teams…"', '"Loading messages…"']) {
      assert.ok(!src.includes(gone), f + " " + gone);
    }
  }
});
