/**
 * Build app.maxplayer.ai into dist/: one minified ES module for the page plus the static shell.
 * Asset URLs are stamped with a content hash (?v=…), as web/app does, so a deploy never mixes a
 * fresh index.html with a stale script.
 *
 * Two pages share the stylesheet: index.html (account.js) and chat.html (chat.js, served as /chat).
 *
 * RELAY_URL, REGISTRATION_URL and LEGAL_VERSIONS_URL override the production origins for a test
 * deploy. vercel.json's CSP only allows the production ones, so a test deploy serves its own CSP.
 * INVITE_PUBKEY names a test deployment's team invite key (whose messages the chat page drops);
 * it is refused with the production relay, as maxplayer team refuses MAXPLAYER_TEAM_INVITE_PUBKEY.
 */
import { build } from "esbuild";
import { createHash } from "node:crypto";
import { cpSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const dist = join(root, "dist");

function origin(name, value, schemes) {
  const u = new URL(value);
  if (!schemes.includes(u.protocol)) throw Error(`${name} must use ${schemes.join(" or ")}`);
  return value.replace(/\/+$/, "");
}
const relay = origin("RELAY_URL", process.env.RELAY_URL ?? "wss://relay.maxplayer.ai", ["wss:", "ws:"]);
const registration = origin("REGISTRATION_URL", process.env.REGISTRATION_URL ?? "https://relay.maxplayer.ai", ["https:", "http:"]);
const versions = process.env.LEGAL_VERSIONS_URL ?? "https://www.maxplayer.ai/legal/versions.json";
origin("LEGAL_VERSIONS_URL", versions, ["https:", "http:"]);
const invite = process.env.INVITE_PUBKEY ?? "";
if (invite) {
  if (!/^[0-9a-f]{64}$/.test(invite)) throw Error("INVITE_PUBKEY must be 64 lowercase hex characters");
  if (new URL(relay).hostname.replace(/\.$/, "").toLowerCase() === "relay.maxplayer.ai") throw Error("INVITE_PUBKEY is for test deployments; unset it to use relay.maxplayer.ai");
}

rmSync(dist, { recursive: true, force: true });
mkdirSync(dist, { recursive: true });
cpSync(join(root, "public"), dist, { recursive: true });
await build({
  entryPoints: { account: join(root, "src/main.ts"), chat: join(root, "src/chat-main.ts") },
  bundle: true,
  define: {
    CONFIG_WEB_CHAT_PUSH: JSON.stringify(process.env.WEB_CHAT_PUSH === "1"),
    CONFIG_RELAY_URL: JSON.stringify(relay),
    CONFIG_REGISTRATION_URL: JSON.stringify(registration),
    CONFIG_LEGAL_VERSIONS_URL: JSON.stringify(versions),
    CONFIG_INVITE_PUBKEY: JSON.stringify(invite),
  },
  minify: true,
  format: "esm",
  target: "es2022",
  sourcemap: true,
  outdir: dist,
  logLevel: "info",
});

const hash = createHash("sha256");
for (const f of ["account.js", "chat.js", "account.css", "index.html", "chat.html"]) hash.update(readFileSync(join(dist, f)));
const stamp = hash.digest("hex").slice(0, 12);
for (const [page, script] of [["index.html", "account.js"], ["chat.html", "chat.js"]]) {
  const html = readFileSync(join(dist, page), "utf8");
  const stamped = html.replace(`src="/${script}"`, `src="/${script}?v=${stamp}"`).replace('href="/account.css"', `href="/account.css?v=${stamp}"`);
  if (stamped.split(stamp).length !== 3) throw Error(`${page}: asset URLs not found to stamp`);
  writeFileSync(join(dist, page), stamped);
}
console.log(`stamped assets ?v=${stamp}`);

// Pin the complete chat shell, not the account page or any runtime requests.
const manifest = JSON.parse(readFileSync(join(dist, "manifest.webmanifest"), "utf8"));
const files = {};
for (const path of [
  "/chat", "/chat.js?v=" + stamp, "/account.css?v=" + stamp,
  "/fonts/instrument-sans-normal-latin.woff2", "/fonts/work-sans-italic-logo.woff2",
  "/manifest.webmanifest", "/favicon-32.png", "/apple-touch-icon.png",
  ...manifest.icons.map(icon => icon.src),
]) {
  const file = path === "/chat" ? "chat.html" : path.split("?")[0];
  files[path] = "sha256-" + createHash("sha256").update(readFileSync(join(dist, file))).digest("base64");
}
const version = createHash("sha256").update(JSON.stringify(files)).digest("hex").slice(0, 20);
await build({
  entryPoints: [join(root, "scripts/chat-worker.js")],
  bundle: true,
  outfile: join(dist, "chat-worker.js"),
  define: { __CHAT_SHELL__: JSON.stringify({ version, files }) },
});
