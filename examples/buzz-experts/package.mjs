// node package.mjs /private/path/catalog.json /new/folder
import fs from "node:fs";
import { valid, validSeller } from "./plugin.js";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
const src = fileURLToPath(new URL(".", import.meta.url));
const [input, dir, endpoint] = process.argv.slice(2);
const rows = JSON.parse(fs.readFileSync(input, "utf8"));
const keys = new Set(),
  names = new Set();
if (!Array.isArray(rows) || !rows.length || rows.length > 50)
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
    !/^https:\/\/[a-z0-9.-]+$/.test(endpoint) ||
    new URL(endpoint).origin !== endpoint ||
    rows.length !== 1 ||
    rows[0].scope !== "active" ||
    !rows[0].enabled
  )
    throw Error(
      "Pairing requires one live portable seller and an exact HTTPS origin",
    );
  manifest.host = { networkOrigins: [endpoint] };
}
let js = fs
  .readFileSync(join(src, "plugin.js"), "utf8")
  .replace("PINNED_LOGO", "data:image/png;base64," + icon.toString("base64"))
  .replace("/* PINNED */ []", () => JSON.stringify(rows));
if (endpoint)
  js = js
    .replace("/* PAIR */ null", () => JSON.stringify(endpoint))
    .replace(
      '["react", "pages", "relay"]',
      '["react", "pages", "relay", "host", "navigation"]',
    );
fs.mkdirSync(dir, { mode: 0o700 });
fs.writeFileSync(
  join(dir, "manifest.json"),
  JSON.stringify(manifest, null, 2),
  { mode: 0o600 },
);
fs.writeFileSync(join(dir, "plugin.js"), js, { mode: 0o600 });
fs.writeFileSync(join(dir, "icon.png"), icon, { mode: 0o600 });
