/**
 * Build account.maxplayer.ai into dist/: one minified ES module for the page plus the static shell.
 * Asset URLs are stamped with a content hash (?v=…), as web/app does, so a deploy never mixes a
 * fresh index.html with a stale script.
 *
 * RELAY_URL, REGISTRATION_URL and LEGAL_VERSIONS_URL override the production origins for a test
 * deploy. vercel.json's CSP only allows the production ones, so a test deploy serves its own CSP.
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

rmSync(dist, { recursive: true, force: true });
mkdirSync(dist, { recursive: true });
cpSync(join(root, "public"), dist, { recursive: true });
await build({
  entryPoints: { account: join(root, "src/main.ts") },
  bundle: true,
  define: {
    CONFIG_RELAY_URL: JSON.stringify(relay),
    CONFIG_REGISTRATION_URL: JSON.stringify(registration),
    CONFIG_LEGAL_VERSIONS_URL: JSON.stringify(versions),
  },
  minify: true,
  format: "esm",
  target: "es2022",
  sourcemap: true,
  outdir: dist,
  logLevel: "info",
});

const hash = createHash("sha256");
for (const f of ["account.js", "account.css", "index.html"]) hash.update(readFileSync(join(dist, f)));
const stamp = hash.digest("hex").slice(0, 12);
const html = readFileSync(join(dist, "index.html"), "utf8");
const stamped = html.replace('src="/account.js"', `src="/account.js?v=${stamp}"`).replace('href="/account.css"', `href="/account.css?v=${stamp}"`);
if (stamped === html || !stamped.includes(stamp)) throw Error("index.html: asset URLs not found to stamp");
writeFileSync(join(dist, "index.html"), stamped);
console.log(`stamped assets ?v=${stamp}`);
