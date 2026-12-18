import test from "node:test";
import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { execFileSync } from "node:child_process";

test("the packaged primary page and folder use the official Maxplayer mark", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "experts-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const config = join(root, "catalog.json"),
    folder = join(root, "plugin");
  const row = {
    origin: "https://example.org",
    channel: "00000000-0000-4000-8000-000000000001",
    viewer: "a".repeat(64),
    key: "b".repeat(64),
    handle: "math--lab",
    enabled: false,
    until: 1900000000,
    sats: 0,
  };
  await writeFile(config, JSON.stringify([row]));
  execFileSync(process.execPath, [
    fileURLToPath(new URL("./package.mjs", import.meta.url)),
    config,
    folder,
  ]);
  const icon = await readFile(
    new URL("../../web/app/public/favicon-192.png", import.meta.url),
  );
  assert.deepEqual(await readFile(join(folder, "icon.png")), icon);
  const js = await readFile(join(folder, "plugin.js"));
  assert.ok(js.toString().includes(JSON.stringify([row])));
  const { apply } = await import(
    "data:text/javascript;base64," + js.toString("base64")
  );
  const snapshot = {
    status: "ready",
    viewer: row.viewer,
    origin: row.origin,
    session: {
      channels: {
        list: () => ({
          status: "ready",
          channels: [
            {
              id: row.channel,
              name: "test",
              channelType: "stream",
              visibility: "private",
              viewerRole: "owner",
            },
          ],
        }),
      },
    },
  };
  let page, index, checkbox;
  const state = [];
  const buttons = new Map();
  function render() {
    buttons.clear();
    index = 0;
    page.component();
  }
  apply({
    react: {
      createElement: (tag, props, ...children) => {
        if (tag === "input" && props.type === "checkbox") checkbox = props;
        if (tag === "button") buttons.set(children[0], props);
      },
      useSyncExternalStore: (_, read) => read(),
      useState: (initial) => {
        const i = index++;
        if (!(i in state)) state[i] = initial;
        return [state[i], (value) => (state[i] = value)];
      },
    },
    relay: { snapshot: () => snapshot },
    pages: {
      register: (p) => {
        page = p;
      },
    },
  });
  render();
  buttons.get("Add").onClick();
  render();
  assert.equal(checkbox.checked, false);
  assert.equal(buttons.get("Review").disabled, true);
  checkbox.onChange({ target: { checked: true } });
  render();
  buttons.get("Review (1)").onClick();
  render();
  assert.equal(buttons.get("Enable for me").disabled, true);
  assert.equal(buttons.has("Stop forwarding"), false);
  snapshot.viewer = "c".repeat(64);
  render();
  assert.equal(buttons.has("Add"), false);
  assert.equal(buttons.has("Enable for me"), false);
  assert.equal(page.primary, true);
  assert.equal(page.icon, "data:image/png;base64," + icon.toString("base64"));
});

test("only paired portable builds request a single HTTPS host", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "pair-build-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const config = join(root, "catalog.json"),
    folder = join(root, "plugin");
  const row = {
    scope: "active",
    key: "a".repeat(64),
    sats: 0,
    handle: "alpha",
    enabled: true,
    until: Math.floor(Date.now() / 1000) + 600,
  };
  await writeFile(config, JSON.stringify([row]));
  const build = (url) =>
    execFileSync(
      process.execPath,
      [
        fileURLToPath(new URL("./package.mjs", import.meta.url)),
        config,
        folder,
        url,
      ],
      { stdio: "pipe" },
    );
  for (const url of [
    "http://localhost",
    "https://host/path",
    "https://user@host",
  ])
    assert.throws(() => build(url));
  const origin = "https://seller.example.org";
  build(origin);
  assert.deepEqual(
    JSON.parse(await readFile(join(folder, "manifest.json"), "utf8")).host,
    { networkOrigins: [origin] },
  );
  const js = await readFile(join(folder, "plugin.js"), "utf8");
  assert(js.includes(JSON.stringify(origin)));
  assert.doesNotMatch(js,/pairing code|Bearer |selection\.code|type: "password"/i);
  assert(js.includes('"navigation"'));
  assert(
    (
      await import(
        "data:text/javascript;base64," + Buffer.from(js).toString("base64")
      )
    ).inject.includes("host"),
  );
});
