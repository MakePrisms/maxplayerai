/**
 * account.maxplayer.ai wears the nav and footer of www.maxplayer.ai. This origin loads nothing from www (CSP), so
 * the markup is a copy; these checks fail when www's nav or footer links change and this copy does not, and
 * check the phone-size menu the copy needs.
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { Window } from "happy-dom";
import { wireMenu } from "../src/menu.ts";

const WWW = "https://www.maxplayer.ai";
const account = (p: string) => readFileSync(new URL("../public/" + p, import.meta.url), "utf8");
const app = (p: string) => readFileSync(new URL("../../app/public/" + p, import.meta.url), "utf8");

/** The current terms page: a plain www page with the site's nav and footer and no anchors of its own. */
function wwwPage(): string {
  const terms = readdirSync(new URL("../../app/public/", import.meta.url)).filter((f) => /^terms-\d{8}\.html$/.test(f)).sort();
  assert.ok(terms.length > 0, "no terms page in web/app/public");
  return app(terms.at(-1)!);
}

function links(html: string, open: RegExp, close: string, base?: string): string[] {
  const m = open.exec(html);
  assert.ok(m, "block not found: " + open);
  const block = html.slice(m.index, html.indexOf(close, m.index));
  return [...block.matchAll(/<a\b[^>]*href="([^"]+)"[^>]*>([^<]*)<\/a>/g)].map(([, href, text]) => {
    const abs = base && href!.startsWith("/") ? base + href : href;
    return text!.trim() + " " + abs;
  });
}
const tabs = (html: string, base?: string) => links(html, /<nav class="tabs"/, "</nav>", base);
const footer = (html: string, base?: string) => links(html, /<nav class="ft-cols"/, "</nav>", base);

for (const page of ["index.html", "chat.html"]) {
  test(page + ": the nav tabs and any footer links are www's, made absolute", () => {
    const www = wwwPage();
    const mine = account(page);
    assert.deepEqual(tabs(mine), tabs(www, WWW));
    if (page === "chat.html") assert.doesNotMatch(mine, /<footer/);
    else assert.deepEqual(footer(mine), footer(www, WWW));
    // The main pages carry the same nav and footer; their own tab is an anchor (#market), so compare names only.
    for (const p of ["index.html", "market.html", "swarm.html"]) {
      const names = (l: string[]) => l.map((x) => x.split(" ")[0]);
      assert.deepEqual(names(tabs(mine)), names(tabs(app(p))), p + " tabs");
      if (page !== "chat.html") assert.deepEqual(names(footer(mine)), names(footer(app(p))), p + " footer");
    }
    assert.deepEqual(tabs(mine).map((l) => l.split(" ")[0]), ["Team", "Market", "Swarm"]);
    // The logo goes home to www, in the nav and in the footer, with the site's mark and word.
    const logos = [...mine.matchAll(/<a class="logo" href="([^"]+)"[^>]*>.*?<\/a>/g)];
    assert.equal(logos.length, page === "chat.html" ? 1 : 2);
    for (const l of logos) {
      assert.equal(l[1], WWW + "/");
      assert.match(l[0], /<use href="#i-mark"\/><\/svg><span class="wm">Maxplayer<\/span>/);
    }
    // The same three-slash mark as www.
    const mark = (h: string) => /<symbol id="i-mark"[^>]*>.*?<\/symbol>/.exec(h)?.[0];
    assert.equal(mark(mine), mark(www));
    assert.ok(!mine.includes("stays in this browser"), "the footer is www's, without the key line");
    assert.match(mine, /<button type="button" class="menu-btn" id="menu-btn" aria-label="Menu" aria-expanded="false" aria-controls="tabs">/);
  });
}

test("the account footer disappears while the chat skeleton takes over on desktop", () => {
  // happy-dom caches sibling styles across class changes, so render each state afresh.
  for (const chat of [false, true]) {
    const win = new Window({ width: 1280 });
    const doc = win.document;
    doc.body.innerHTML = account("index.html").match(/<body>([\s\S]*?)<script/)![1]!;
    if (chat) doc.getElementById("app")!.className = "chat-root";
    const style = doc.createElement("style");
    style.textContent = account("account.css");
    doc.head.appendChild(style);
    assert.equal(win.getComputedStyle(doc.getElementById("site-foot")!).display, chat ? "none" : "flex");
    assert.equal(win.getComputedStyle(doc.querySelector(".nav")!).display, "flex");
  }
});

test("only outgoing timestamps hide at the live edge of the conversation", () => {
  for (const history of [false, true]) {
    const win = new Window();
    const doc = win.document;
    const style = doc.createElement("style");
    style.textContent = account("account.css");
    doc.head.appendChild(style);
    doc.body.innerHTML = `<div class="messages${history ? " reading-history" : ""}">
      <article class="msg mine"><div class="meta"><time>10:00</time></div></article>
      <article class="msg expert"><div class="meta"><time>10:01</time></div></article>
    </div>`;
    const css = (selector: string) => win.getComputedStyle(doc.querySelector(selector)!);
    assert.equal(css(".mine time").opacity, history ? "1" : "0");
    assert.equal(css(".mine .meta").position, "absolute");
    assert.notEqual(css(".expert time").opacity, "0");
    assert.notEqual(css(".expert .meta").position, "absolute");
  }
});

test("the stylesheet's fonts are served from this origin", () => {
  const css = account("account.css");
  const urls = [...css.matchAll(/url\("([^"]+)"\)/g)].map((m) => m[1]!).filter(url => !url.startsWith("data:image/svg+xml,"));
  assert.deepEqual(urls.sort(), ["/fonts/instrument-sans-normal-latin.woff2", "/fonts/work-sans-italic-logo.woff2"]);
  for (const u of urls) {
    const name = u.replace("/fonts/", "");
    assert.deepEqual(readFileSync(new URL("../public/fonts/" + name, import.meta.url)), readFileSync(new URL("../../app/public/fonts/" + name, import.meta.url)), name + " differs from www's");
  }
});

test("the phone-size menu opens from its button and closes on a link, a tap outside or Escape", () => {
  const window = new Window({ url: "https://account.maxplayer.ai/" });
  const doc = window.document as unknown as Document;
  const body = account("index.html").match(/<body>([\s\S]*)<\/body>/)![1]!.replace(/<script[^>]*><\/script>/g, "");
  doc.body.innerHTML = body;
  wireMenu(doc, window as never);
  const nav = doc.querySelector(".nav")!;
  const btn = doc.getElementById("menu-btn")!;
  const open = () => nav.classList.contains("open");

  (btn as HTMLElement).click();
  assert.ok(open());
  assert.equal(btn.getAttribute("aria-expanded"), "true");
  assert.equal(btn.getAttribute("aria-label"), "Close menu");
  // A tap inside the panel but not on a link keeps it open; a link closes it.
  (doc.getElementById("tabs") as HTMLElement).click();
  assert.ok(open());
  (doc.querySelector("#tabs a") as HTMLElement).click();
  assert.ok(!open());
  assert.equal(btn.getAttribute("aria-expanded"), "false");

  (btn as HTMLElement).click();
  (doc.querySelector("main") as HTMLElement).click();
  assert.ok(!open(), "a tap outside closes it");

  (btn as HTMLElement).click();
  window.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Escape" }) as never);
  assert.ok(!open(), "Escape closes it");

  (btn as HTMLElement).click();
  window.scrollTo(0, 10);
  window.dispatchEvent(new window.Event("scroll") as never);
  assert.ok(open(), "a small scroll keeps it open");
  window.scrollTo(0, 200);
  window.dispatchEvent(new window.Event("scroll") as never);
  assert.ok(!open(), "a scroll of more than 24 px closes it");

  (btn as HTMLElement).click();
  (btn as HTMLElement).click();
  assert.ok(!open(), "the button toggles");
  window.close();
});
