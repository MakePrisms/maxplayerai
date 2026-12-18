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

test("directory opt-in permits only exact HTTPS hosts; browse-only needs no pairing", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "browse-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const config = join(root, "catalog.json"), folder = join(root, "plugin");
  await writeFile(config, "[]");
  const build = (...args) => execFileSync(process.execPath, [
    fileURLToPath(new URL("./package.mjs", import.meta.url)), config, folder, ...args,
  ], { stdio: "pipe" });
  assert.throws(() => build());
  assert.throws(() => build("--directory"));
  for (const bad of ["http://host", "https://host/path", "https://name@host", "https://host?x"])
    assert.throws(() => build("--directory", bad));
  const host = "https://listing.example.org";
  build("--directory", host);
  assert.deepEqual(JSON.parse(await readFile(join(folder, "manifest.json"))).host,
    { networkOrigins: [host] });
  const js = await readFile(join(folder, "plugin.js"));
  const plugin = await import("data:text/javascript;base64," + js.toString("base64"));
  assert.deepEqual(plugin.inject, ["react", "pages", "relay", "host"]);
});

test("live refresh sends no account data and never promotes lookalikes or paid pins", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "directory-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const config = join(root, "catalog.json"), folder = join(root, "plugin");
  const asOf = Math.floor(Date.now() / 1000);
  const pin = {
    scope: "active", key: "a".repeat(64), sats: 0,
    handle: "alpha", enabled: true, until: asOf + 600,
  };
  const host = "https://pilot.example.org";
  await writeFile(config, JSON.stringify([pin]));
  execFileSync(process.execPath, [
    fileURLToPath(new URL("./package.mjs", import.meta.url)), config, folder, host, "--directory",
  ]);
  assert.deepEqual(JSON.parse(await readFile(join(folder, "manifest.json"))).host,
    { networkOrigins: [host] });
  const js = await readFile(join(folder, "plugin.js"));
  const { apply } = await import("data:text/javascript;base64," + js.toString("base64"));
  const seller = {
    key: pin.key, name: "Alpha", about: "Research", skills: "Python",
    free: true, rate: 0, availability: "Available", at: asOf,
  };
  const stranger = { ...seller, ...pin, key: "b".repeat(64), about: "Tax law" };
  let page, index, search, response = [stranger], text;
  const state = [], requests = [], buttons = new Map();
  apply({
    pages: { register: (p) => { page = p; } },
    host: { request: async (request) => {
      requests.push(request);
      if (!response) throw Error("offline");
      return { status: 200, body: JSON.stringify({ asOf, sellers: response }) };
    } },
    relay: { snapshot: () => ({
      status: "ready", viewer: "c".repeat(64), origin: "https://community.example.org",
      session: { channels: { list: () => ({ status: "ready", channels: [] }) } },
    }) },
    react: {
      createElement: (tag, props, ...children) => {
        if (tag === "button") buttons.set(props["aria-label"], props);
        if (tag === "input" && props.type === "search") search = props;
        text.push(...children.filter((x) => typeof x === "string"));
      },
      useSyncExternalStore: (_, read) => read(),
      useState: (initial) => {
        const i = index++;
        if (!(i in state)) state[i] = initial;
        return [state[i], (value) => (state[i] = value)];
      },
    },
  });
  function render() {
    text = [];
    buttons.clear();
    index = 0;
    page.component();
  }
  async function refresh() {
    await buttons.get("Refresh directory").onClick();
    render();
  }
  render();
  assert.deepEqual(requests, []);
  await refresh();
  assert.deepEqual(requests, [{ url: host + "/directory", method: "GET", timeoutMs: 15000 }]);
  assert(text.includes("Browse only"));
  assert(!buttons.has("Add @alpha"));
  for (const change of [
    { rate: 200, free: false }, { at: asOf - 751 }, { availability: "Restricted" },
    { free: false }, { availability: "Busy" },
  ]) {
    response = [{ ...seller, ...change }];
    await refresh();
    assert(!buttons.has("Add @alpha"));
    assert(buttons.has("Manage @alpha"));
    if (change.rate) assert(text.includes("200 sats minimum · Available"));
  }
  response = [stranger, seller];
  await refresh();
  assert(buttons.has("Add @alpha"));
  buttons.get("All experts").onClick();
  render();
  search.onChange({ target: { value: "tax law" } });
  render();
  assert(text.includes("Tax law"));
  assert(!text.includes("Research"));
  assert(!buttons.has("Add @alpha"));
  search.onChange({ target: { value: "" } });
  response = null;
  await refresh();
  assert(!buttons.has("Add @alpha"));
  assert(!text.includes("Tax law"));
  assert(text.some((s) => s.includes("Directory unavailable")));
});

test("direct directory is a standalone read-only page, without pins or pairing", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "direct-buzz-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const config = join(root, "catalog.json"), folder = join(root, "plugin");
  const build = (...args) => execFileSync(process.execPath, [
    fileURLToPath(new URL("./package.mjs", import.meta.url)),
    config, folder, "--direct-directory", ...args,
  ], { stdio: "pipe" });
  await writeFile(config, "[{}]");
  assert.throws(() => build(), /empty catalog/);
  await writeFile(config, "[]");
  assert.throws(() => build("https://example.org"), /no other options/);
  build();
  const manifest = JSON.parse(await readFile(join(folder, "manifest.json")));
  assert.equal(manifest.id, "maxplayer.directory");
  assert.deepEqual(manifest.host, { networkOrigins: ["https://relay.maxplayer.ai"] });
  const js = await readFile(join(folder, "plugin.js"));
  assert.ok(js.length < 262144);
  assert.doesNotMatch(js.toString(), /\b(import|WebSocket|fetch|configure|pairing)\b|Math\.random/);
  const page = await import("data:text/javascript;base64," + js.toString("base64"));
  assert.deepEqual(Object.keys(page).sort(), ["apply", "inject"]);
  assert.deepEqual(page.inject, ["react", "pages", "host"]);
  let registered;
  page.apply({
    react: {}, pages: { register(p) { registered = p; } },
    host: { request() { assert.fail("No network during activation"); } },
  });
  assert.equal(registered.primary, true);
  assert.match(registered.icon, /^data:image\/png;base64,/);
});
