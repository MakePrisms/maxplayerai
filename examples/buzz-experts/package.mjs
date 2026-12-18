// node package.mjs /private/path/catalog.json /new/folder [pairOrigin] [--directory [directoryOrigin]]
// Bare --directory reuses pairOrigin. For browse-only, pass [] and --directory https://…
import fs from "node:fs";
import { valid, validSeller } from "./plugin.js";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
const src = fileURLToPath(new URL(".", import.meta.url));
const [input, dir, ...args] = process.argv.slice(2);
// node package.mjs empty-catalog.json /new/folder --direct-directory
// Standalone browsing: no pairing, operator server, or Buzz community grants.
const direct = args.includes("--direct-directory");
if (direct && args.length !== 1) throw Error("Direct directory takes no other options");
if (direct) args.pop();
const endpoint = args[0] === "--directory" ? undefined : args.shift();
const directory = args.length ? args[1] ?? endpoint : undefined;
if (args.length && (args[0] !== "--directory" || args.length > 2 || !directory))
  throw Error("Expected --directory with an HTTPS origin or a pairing host");
function validOrigin(url) {
  return /^https:\/\/[a-z0-9.-]+$/.test(url) && new URL(url).origin === url;
}
if (directory && !validOrigin(directory)) throw Error("Invalid directory origin");
const rows = JSON.parse(fs.readFileSync(input, "utf8"));
const keys = new Set(),
  names = new Set();
if (direct && (!Array.isArray(rows) || rows.length)) throw Error("Direct directory requires an empty catalog");
if (!Array.isArray(rows) || (!rows.length && !directory && !direct) || rows.length > 50)
  throw Error("Expected 1–50 pinned sellers");
for (const row of rows) {
  const { key, handle, origin, channel, viewer, enabled, until } = row;
  if (
    (row.scope === "active"
      ? Object.keys(row).sort().join() !==
          "enabled,handle,key,sats,scope,until" || !validSeller(row)
      : !valid(row) ||
        ![key, handle, origin, channel, viewer].every(
          (x) => typeof x === "string",
        ) ||
        row.additionalChannels?.includes(channel) ||
        Object.keys(row)
          .filter((k) => k !== "additionalChannels")
          .sort()
          .join() !== "channel,enabled,handle,key,origin,sats,until,viewer") ||
    typeof enabled !== "boolean" ||
    (enabled &&
      (until * 1000 <= Date.now() || until * 1000 > Date.now() + 3600000)) ||
    rows.some(
      (r) =>
        r.origin !== origin || r.channel !== channel || r.viewer !== viewer,
    ) ||
    keys.has(key) ||
    names.has(handle)
  )
    throw Error("Invalid, mixed-scope or duplicate listing");
  keys.add(key);
  names.add(handle);
}
const icon = fs.readFileSync(join(src, "../../web/app/public/favicon-192.png"));
const manifest = JSON.parse(
  fs.readFileSync(join(src, "manifest.json"), "utf8"),
);
if (endpoint) {
  if (
    !validOrigin(endpoint) ||
    rows.length !== 1 ||
    rows[0].scope !== "active" ||
    !rows[0].enabled
  )
    throw Error(
      "Pairing requires one live portable seller and an exact HTTPS origin",
    );
}
if (directory)
  manifest.description = "Browse Maxplayer sellers on demand. Only pinned free experts support Buzz setup.";
if (endpoint || directory) {
  manifest.host = { networkOrigins: [...new Set([endpoint, directory].filter(Boolean))] };
}
let js;
if (direct) {
  const { build } = await import("esbuild");
  const { relayOrigin } = await import("./directory-direct.mjs");
  Object.assign(manifest, {
    id: "maxplayer.directory",
    name: "Maxplayer Directory",
    description: "Browse public Maxplayer seller profiles on demand. No setup, jobs or payments.",
    host: { networkOrigins: [relayOrigin] },
  });
  const result = await build({
    entryPoints: [join(src, "directory-page.mjs")],
    platform: "browser", format: "esm", bundle: true, write: false, target: "es2020",
    define: { PINNED_LOGO: JSON.stringify("data:image/png;base64," + icon.toString("base64")) },
  });
  const notices = ["nostr-tools", "@noble/curves", "@noble/hashes"].map((name) =>
    name + "\n" + fs.readFileSync(join(src, "node_modules", name, "LICENSE"), "utf8"));
  js = result.outputFiles[0].text + "\n/*!\n" + notices.join("\n") + "\n*/\n";
} else {
  js = fs
    .readFileSync(join(src, "plugin.js"), "utf8")
    .replace("PINNED_LOGO", "data:image/png;base64," + icon.toString("base64"))
    .replace("/* PINNED */ []", () => JSON.stringify(rows));
  if (directory)
    js = js.replace("/* DIRECTORY */ null", () => JSON.stringify(directory));
  if (endpoint)
    js = js.replace("/* PAIR */ null", () => JSON.stringify(endpoint));
  if (endpoint || directory)
    js = js.replace(
      '["react", "pages", "relay"]',
      endpoint
        ? '["react", "pages", "relay", "host", "navigation"]'
        : '["react", "pages", "relay", "host"]',
    );
}
fs.mkdirSync(dir, { mode: 0o700 });
fs.writeFileSync(
  join(dir, "manifest.json"),
  JSON.stringify(manifest, null, 2),
  { mode: 0o600 },
);
fs.writeFileSync(join(dir, "plugin.js"), js, { mode: 0o600 });
fs.writeFileSync(join(dir, "icon.png"), icon, { mode: 0o600 });
