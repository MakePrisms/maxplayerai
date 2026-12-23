import { runInNewContext } from "node:vm";
/**
 * What keeps the key in the browser is that no foreign script runs on this origin (spec §6, §10):
 * the exact CSP, no inline or third-party script, and no HTML built from strings.
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFileSync, readdirSync } from "node:fs";

const root = new URL("../", import.meta.url);
const read = (p) => readFileSync(new URL(p, root), "utf8");

// docs/specs/web-team-chat.md §6, verbatim, with blob: images for attachments (web-chat-attachments.md §7).
const SPEC_CSP =
  "default-src 'none'; script-src 'self'; worker-src 'self'; manifest-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' data: blob:; connect-src 'self' wss://relay.maxplayer.ai https://relay.maxplayer.ai https://www.maxplayer.ai/legal/versions.json; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

function headersFor(path) {
  const v = JSON.parse(read("vercel.json"));
  const out = {};
  for (const rule of v.headers) {
    if (rule.has) continue;
    if (new RegExp("^" + rule.source + "$").test(path)) for (const h of rule.headers) out[h.key] = h.value;
  }
  return out;
}

test("vercel.json sends the spec's CSP exactly, and no-referrer, on every page", () => {
  for (const p of ["/", "/index.html", "/account", "/account.js", "/chat", "/chat.html", "/chat.js", "/anything"]) {
    const h = headersFor(p);
    assert.equal(h["Content-Security-Policy"], SPEC_CSP, p);
    assert.equal(h["Referrer-Policy"], "no-referrer", p);
    assert.equal(h["X-Frame-Options"], "DENY", p);
  }
});

test("/account is the account page (index.html), the chat's Account link points there, and nothing links to Buzz", () => {
  const v = JSON.parse(read("vercel.json"));
  assert.equal(headersFor("/v1/chat/push/key")["Cache-Control"], "private, no-store");
  assert.deepEqual(v.rewrites, [
    { source: "/v1/chat/push/:action(key|register|confirm|settings|test|revoke|focus)", destination: "https://relay.maxplayer.ai/v1/chat/push/:action" },
    { source: "/account", destination: "/" },
    { source: "/account/team/invite", destination: "https://relay.maxplayer.ai/account/team/invite" },
    // Experts (docs/specs/web-chat-experts.md §4): one fixed path, a 64-hex job id, the relay's private job API.
    { source: "/api/jobs/private/:job([0-9a-f]{64})", destination: "https://relay.maxplayer.ai/api/jobs/private/:job" },
  ]);
  for (const rule of v.headers) for (const h of rule.headers) assert.deepEqual(Object.keys(h).sort(), ["key", "value"]);
  assert.deepEqual(v.headers.find(r => r.source === "/account/team/invite").headers, [{key: "Cache-Control", value: "private, no-store"}]);
  assert.deepEqual(v.headers.find(r => r.source === "/api/jobs/private/:job([0-9a-f]{64})").headers, [{key: "Cache-Control", value: "private, no-store"}]);
  assert.match(read("public/chat.html"), /<a class="btn primary sm" href="\/account">Account<\/a>/);
  for (const f of ["src/app.ts", "src/chat.ts", "src/config.ts", "public/index.html", "public/chat.html"]) assert.doesNotMatch(read(f), /buzz:\/\/|buzz\.xyz|Open in Buzz/i, f);
});

test("the production origins the page talks to are exactly the CSP's connect-src", () => {
  const cfg = read("src/config.ts");
  const connect = SPEC_CSP.match(/connect-src ([^;]+)/)[1].split(" ");
  for (const name of ["CONFIG_RELAY_URL", "CONFIG_REGISTRATION_URL", "CONFIG_LEGAL_VERSIONS_URL"]) {
    const m = cfg.match(new RegExp(`typeof ${name} === "string" \\? ${name} : "([^"]+)"`));
    assert.ok(m, name);
    assert.ok(connect.includes(m[1]), `${m[1]} is not in connect-src`);
  }
});

test("index.html and chat.html each load one same-origin module and nothing inline or third-party", () => {
  for (const [page, script] of [["public/index.html", "/account.js"], ["public/chat.html", "/chat.js"]]) {
  const html = read(page);
  const scripts = [...html.matchAll(/<script\b[^>]*>/g)].map((m) => m[0]);
  assert.deepEqual(scripts, [`<script type="module" src="${script}">`]);
  assert.ok(!/<script\b[^>]*>[^<\s]/.test(html), "no inline script");
  assert.ok(!/\sstyle=/.test(html), "no inline style");
  assert.ok(!/\son[a-z]+=/.test(html), "no inline handler");
  for (const m of html.matchAll(/<link\b[^>]*href="([^"]+)"/g)) assert.ok(m[1].startsWith("/"), m[1]);
  }
});

test("no source file builds HTML from strings or evaluates code", () => {
  for (const f of readdirSync(new URL("src/", root))) {
    const src = read("src/" + f);
    for (const bad of [/\.innerHTML\b/, /\.outerHTML\s*=/, /insertAdjacentHTML/, /document\.write/, /\beval\(/, /new Function\(/]) {
      assert.ok(!bad.test(src), `${f} uses ${bad}`);
    }
  }
});

test("main.ts takes the invite token before anything else runs", () => {
  const body = read("src/main.ts").split("\n").filter((l) => l.trim() && !l.trim().startsWith("//") && !l.trim().startsWith("*") && !l.trim().startsWith("/**"));
  const firstCode = body.find((l) => !l.startsWith("import "));
  assert.equal(firstCode, "const join = takeJoinToken(location, history);");
});

test("the build stamps asset URLs and the bundle names no origin outside the CSP besides links", () => {
  // A production build: none of the test-deploy overrides.
  const env = { ...process.env };
  for (const k of ["RELAY_URL", "REGISTRATION_URL", "LEGAL_VERSIONS_URL"]) delete env[k];
  execFileSync(process.execPath, ["scripts/build.mjs"], { cwd: new URL(".", root), stdio: "pipe", env });
  const html = read("dist/index.html");
  assert.match(html, /src="\/account\.js\?v=[0-9a-f]{12}"/);
  assert.match(html, /href="\/account\.css\?v=[0-9a-f]{12}"/);
  const chat = read("dist/chat.html");
  assert.match(chat, /src="\/chat\.js\?v=[0-9a-f]{12}"/);
  assert.match(chat, /href="\/account\.css\?v=[0-9a-f]{12}"/);
  for (const file of ["dist/account.js", "dist/chat.js"]) {
  const js = read(file);
  // connect-src origins, plus links the person may open (navigation, not fetch). Compared by origin,
  // so a look-alike host such as www.maxplayer.ai.example does not pass.
  const origins = ["wss://relay.maxplayer.ai", "https://relay.maxplayer.ai", "https://www.maxplayer.ai", "https://buzz.xyz"];
  // The account page checks the legacy origin for direct recovery; no new connect-src.
  if (file === "dist/account.js") origins.push("https://account.maxplayer.ai");
  const found = [...js.matchAll(/(?:https?|wss?):\/\/[A-Za-z0-9.-]+[^"'\s`)]*/g)].map((m) => m[0]);
  assert.ok(found.length > 0);
  for (const url of found) {
    let origin;
    try {
      origin = new URL(url).origin;
    } catch {
      assert.fail("unparseable URL in the bundle: " + url);
    }
    assert.ok(origins.includes(origin), "unexpected URL in the bundle: " + url);
  }
  }
});

test("the chat page's bundle calls only the invite route (spec §2: no signup code on /chat)", () => {
  // Built by the test above; build again in case it runs alone.
  const env = { ...process.env };
  for (const k of ["RELAY_URL", "REGISTRATION_URL", "LEGAL_VERSIONS_URL", "INVITE_PUBKEY"]) delete env[k];
  execFileSync(process.execPath, ["scripts/build.mjs"], { cwd: new URL(".", root), stdio: "pipe", env });
  const chat = read("dist/chat.js");
  const paths = [...chat.matchAll(/\/account\/[A-Za-z0-9_/-]*/g)].map((m) => m[0]);
  assert.deepEqual([...new Set(paths)].sort(), ["/account/team/invite"], "only the invite route in chat.js");
  for (const p of ["/account/link/", "/account/status", "/account/team/join"]) assert.ok(!chat.includes(p), "a signup path in chat.js: " + p);
  assert.ok(!chat.includes("versions.json"), "the legal versions file in chat.js");
  assert.ok(read("dist/account.js").includes("/account/link/request"), "the check would see the signup paths if they were bundled");
  // And by source: chat.ts and its entry import nothing that calls the signup service.
  for (const f of ["src/chat.ts", "src/chat-main.ts", "src/connection.ts", "src/teams.ts", "src/starter.ts", "src/team-api.ts", "src/signed-call.ts", "src/expert.ts", "src/private-job.ts"]) {
    const src = read(f);
    assert.ok(!/from "\.\/(api|app|wait|legal)\.ts"/.test(src.replace(/import type [^;]+;/g, "")), f + " imports signup code");
  }
});

test("INVITE_PUBKEY is for test deployments only", () => {
  const env = { ...process.env, INVITE_PUBKEY: "a".repeat(64) };
  for (const k of ["RELAY_URL", "REGISTRATION_URL", "LEGAL_VERSIONS_URL"]) delete env[k];
  assert.throws(() => execFileSync(process.execPath, ["scripts/build.mjs"], { cwd: new URL(".", root), stdio: "pipe", env }), /test deployments/);
  assert.throws(() => execFileSync(process.execPath, ["scripts/build.mjs"], { cwd: new URL(".", root), stdio: "pipe", env: { ...env, RELAY_URL: "wss://relay.test.example", INVITE_PUBKEY: "XYZ" } }), /64 lowercase hex/);
});

test("only chat advertises the standalone app and its icons fit the declared sizes", () => {
  assert.match(read("public/chat.html"), /rel="manifest" href="\/manifest.webmanifest"/);
  assert.doesNotMatch(read("public/index.html"), /rel="manifest"/);
  const app = JSON.parse(read("public/manifest.webmanifest"));
  assert.equal(app.start_url, "/chat");
  assert.equal(app.display, "standalone");
  const size = path => {
    const png = readFileSync(new URL("public" + path, root));
    return png.readUInt32BE(16) + "x" + png.readUInt32BE(20);
  };
  assert.equal(size("/apple-touch-icon.png"), "180x180");
  const dock = app.icons.find(i => i.purpose === "maskable" && i.sizes === "1024x1024");
  assert.equal(size(dock.src), "1024x1024");
  for (const purpose of ["any", "maskable"]) {
    for (const sizes of ["192x192", "512x512"]) {
      const icon = app.icons.find(i => i.purpose === purpose && i.sizes === sizes);
      assert.equal(size(icon.src), sizes);
    }
  }
});

test("built worker only precaches pinned shell files and bypasses private requests", async () => {
  execFileSync(process.execPath, ["scripts/build.mjs"], { cwd: root, stdio: "pipe" });
  const origin = "https://app.maxplayer.ai";
  const handlers = {};
  const removed = [];
  let files, active, task, activated = false;
  const cache = { addAll: requests => { files = [...requests]; }, match: () => "cached" };
  runInNewContext(read("dist/chat-worker.js"), {
    fetch: async () => "network",
    URL, Request: class extends Request { constructor(path, init) { super(new URL(path, origin), init); } },
    self: { location: { origin }, addEventListener: (type, fn) => { handlers[type] = fn; },
      skipWaiting: () => { activated = true; } },
    caches: { open: async key => { active = key; return cache; },
      keys: async () => [active, "unrelated", "maxplayer-chat-shell-old"], delete: key => removed.push(key) },
  });
  const waitUntil = promise => { task = promise; };
  handlers.install({ waitUntil });
  await task;
  assert.ok(!activated);
  const stamp = read("dist/chat.html").match(/chat\.js(\?v=[a-f0-9]{12})/)[1];
  const paths = ["/chat", "/chat.js" + stamp, "/account.css" + stamp, "/manifest.webmanifest",
    "/fonts/instrument-sans-normal-latin.woff2", "/fonts/work-sans-italic-logo.woff2",
    "/favicon-32.png", "/apple-touch-icon.png", "/app-192.png", "/app-512.png",
    "/app-192-maskable.png", "/app-512-maskable.png", "/app-1024-maskable.png"];
  assert.deepEqual(files.map(r => r.url).sort(), paths.map(path => origin + path).sort());
  for (const file of files) {
    assert.match(file.integrity, /^sha256-/);
    assert.equal(file.credentials, "omit");
    assert.equal(file.redirect, "error");
  }
  const intercept = (path, init) => {
    let reply;
    handlers.fetch({ request: new Request(new URL(path, origin), init), respondWith: p => { reply = p; } });
    return reply;
  };
  assert.equal(await intercept("/chat"), "cached");
  for (const path of ["/", "/account", "/account/team/invite", "/api/jobs/private/" + "a".repeat(64),
    "https://relay.maxplayer.ai/chat", "/chat?token=x", "/chat.js?v=other"]) {
    assert.equal(intercept(path), undefined);
  }
  assert.equal(intercept("/chat", { method: "POST" }), undefined);
  assert.equal(intercept("/chat", { headers: { authorization: "test" } }), undefined);
  cache.match = async () => undefined;
  assert.equal(await intercept("/chat"), "network");
  cache.match = async () => { throw Error("cache unavailable"); };
  assert.equal(await intercept("/chat"), "network");
  for (const path of ["/chat", "/chat-worker.js", "/manifest.webmanifest"]) {
    assert.equal(headersFor(path)["Cache-Control"], "no-cache");
  }
  handlers.message({ data: "activate", waitUntil });
  assert.ok(activated);
  handlers.activate({ waitUntil });
  await task;
  assert.deepEqual(removed, ["maxplayer-chat-shell-old"]);
});

test("installed phone chat has the strip that keeps iOS from blurring the top of the page", () => {
  assert.match(read("public/chat.html"), /<div class="top-edge" aria-hidden="true"><\/div>/);
  const css = read("public/account.css");
  const at = css.indexOf("@media (display-mode: standalone) and (max-width: 899px)");
  const rule = css.slice(at).match(/\.top-edge \{([^}]*)\}/)[1];
  // iOS reads background-color only from a fixed, full-width box over 10px tall.
  assert.match(rule, /display: block; position: fixed;/);
  assert.match(rule, /inset: 0 0 auto;/);
  assert.ok(Number(rule.match(/height: (\d+)px/)[1]) > 10);
  assert.match(rule, /background-color: var\(--well\)/);
  assert.match(rule, /[^-]background-clip: text/);
  assert.match(rule, /pointer-events: none/);
  const top = Number(rule.match(/z-index: (\d+)/)[1]);
  const others = [...css.replace(rule, "").matchAll(/z-index: (\d+)/g)].map(m => Number(m[1]));
  assert.ok(top > Math.max(...others), "nothing on the page may cover it");
});
