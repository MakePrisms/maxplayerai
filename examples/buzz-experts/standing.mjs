// Public by default; a private stream needs a trusted, fixed-scope reader. No HTTP listener, plugin workflow or DM.
// One supervised process and one private journal per grant. Node >=22.13.
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { statSync } from "node:fs";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { finalizeEvent, getPublicKey, verifyEvent } from "nostr-tools/pure";
import { connect } from "./enrollment.mjs";
import { buyer } from "./buyer.mjs";
import { deliver } from "./delivery.mjs";

const hex = /^[a-f0-9]{64}$/;
const now = () => Math.floor(Date.now() / 1000);
const tags = (e, name) => e.tags.filter((t) => t[0] === name);
function single(e, name, value) {
  const list = tags(e, name);
  return list.length === 1 && list[0][1] === value;
}
function authentic(row, signer, kind) {
  const e = structuredClone(row);
  assert(e.pubkey === signer && e.kind === kind && verifyEvent(e));
  return e;
}

function streamCheck(
  { query, authority, channel, viewer, seller },
  restricted,
) {
  async function latest(kind, filter) {
    const rows = await query({
      authors: [authority],
      kinds: [kind],
      ...filter,
      limit: 1,
      consistency: "strong",
    });
    assert(Array.isArray(rows) && rows.length === 1);
    return authentic(rows[0], authority, kind);
  }
  return async function check() {
    const meta = await latest(39000, { "#d": [channel] });
    assert(
      single(meta, "d", channel) &&
        tags(meta, "t")[0]?.[1] === "stream" &&
        tags(meta, restricted ? "private" : "public").some(
          (t) => t.length === 1,
        ) &&
        !tags(meta, restricted ? "public" : "private").length,
    );
    const roster = await latest(39002, { "#d": [channel] });
    assert(
      single(roster, "d", channel) && tags(roster, "t")[0]?.[1] === "stream",
    );
    const role = (key) => {
      const rows = tags(roster, "p").filter((t) => t[1] === key);
      assert(rows.length === 1 && rows[0].length === 4 && rows[0][2] === "");
      return rows[0][3];
    };
    assert(
      ["owner", "admin"].includes(role(viewer)) &&
        role(seller) === (restricted ? "writer" : "member"),
    );

    return true;
  };
}

// Run inside the already-authorized reader's trust boundary. Never give
// the seller a reader key, generic query function, channel roster or admin API.
// Both calls are zero-argument: the consumer cannot widen the filter.
export function privateMentions({
  origin,
  authority,
  channel,
  viewer,
  seller,
  handle,
  start,
  query,
}) {
  const scope = Object.freeze({
    origin,
    authority,
    channel,
    viewer,
    seller,
    handle,
    start,
  });
  assert(
    hex.test(viewer) &&
      hex.test(seller) &&
      viewer !== seller &&
      /^[a-z][a-z0-9-]{1,30}$/.test(handle),
  );
  const check = streamCheck(
    { query, authority, channel, viewer, seller },
    true,
  );
  return Object.freeze({
    scope,
    check,
    async mentions() {
      await check();
      const rows = await query(mentionFilter(scope));
      assert(Array.isArray(rows) && rows.length < 50);
      return rows
        .map((e) => authentic(e, viewer, 9))
        .filter((post) => addressed(post, scope));
    },
  });
}
function mentionFilter({ viewer, channel, seller, start }) {
  return {
    kinds: [9],
    authors: [viewer],
    "#h": [channel],
    "#p": [seller],
    since: Math.max(start + 1, now() - 300),
    limit: 50,
  };
}
function addressed(post, { viewer, channel, seller, handle, start }) {
  const prefix = "@" + handle + " ";
  return (
    post.pubkey === viewer &&
    single(post, "h", channel) &&
    single(post, "p", seller) &&
    post.content.startsWith(prefix) &&
    !!post.content.slice(prefix.length).trim() &&
    Buffer.byteLength(post.content) <= 400 &&
    Number.isSafeInteger(post.created_at) &&
    post.created_at > start &&
    post.created_at >= now() - 300 &&
    post.created_at <= now()
  );
}

export async function standing({
  origin,
  authority,
  channel,
  viewer,
  secret,
  handle,
  grant,
  start,
  root,
  market,
  report,
  privateFeed,
  open = connect,
}) {
  const seller = getPublicKey(secret);
  assert(/^https:\/\/[a-z0-9-]+\.communities\.buzz\.xyz$/.test(origin));
  assert(/^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(channel));
  assert(
    [authority, viewer, grant].every(
      (x) => typeof x === "string" && hex.test(x),
    ),
  );
  assert(viewer !== seller && /^[a-z][a-z0-9-]{1,30}$/.test(handle));
  assert(Number.isSafeInteger(start) && start > 0 && start <= now());
  const restricted = privateFeed !== undefined;
  if (restricted) {
    assert.deepEqual(privateFeed.scope, {
      origin,
      authority,
      channel,
      viewer,
      seller,
      handle,
      start,
    });
    assert(
      typeof privateFeed.check === "function" &&
        typeof privateFeed.mentions === "function",
    );
  }
  const dir = statSync(root);
  assert(
    dir.isDirectory() &&
      (dir.mode & 0o077) === 0 &&
      dir.uid === process.getuid(),
  );
  const client = await open(origin, secret);
  assert.equal(client.signer, authority);
  const db = new DatabaseSync(join(root, "standing.sqlite"));
  db.exec(
    "CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v TEXT NOT NULL); CREATE TABLE IF NOT EXISTS requests (id TEXT PRIMARY KEY, at INTEGER, status TEXT)",
  );
  const get = (k) => {
    const row = db.prepare("SELECT v FROM kv WHERE k=?").get(k);
    return row && JSON.parse(row.v);
  };
  const set = (k, v) =>
    db
      .prepare("INSERT OR REPLACE INTO kv VALUES (?,?)")
      .run(k, JSON.stringify(v));
  const scope = [
    origin,
    authority,
    channel,
    viewer,
    seller,
    handle,
    grant,
    start,
    market.buyerKey,
  ];
  if (restricted) scope.push("private-writer-v1");
  if (!get("scope")) set("scope", scope);
  assert.deepEqual(get("scope"), scope);
  const execute = buyer({
    ...market,
    sellerKey: seller,
    until: Infinity,
    continuity: { get, set },
  });
  const route = { origin, authority, channel, viewer, seller, handle, start };
  const check = restricted
    ? () => privateFeed.check()
    : streamCheck({ ...route, query: (f) => client.query(f) }, false);
  async function access() {
    assert((await check()) === true);
    // Notices are addressed to a key, not stored as channel posts.
    // Hosted Buzz returns no notices for a #h query. Match signed tags locally.
    const rows = await client.query({
      kinds: [44100, 44101],
      authors: [authority],
      "#p": [seller],
      limit: 100,
      consistency: "strong",
    });
    assert(Array.isArray(rows) && rows.length < 100);
    const notices = rows
      .map((row) => {
        assert([44100, 44101].includes(row.kind));
        return authentic(row, authority, row.kind);
      })
      .filter((e) => single(e, "h", channel) && single(e, "p", seller))
      .sort((a, b) => b.created_at - a.created_at);
    assert(notices.length);
    const add = authentic(notices[0], authority, 44100);
    assert(
      add.id === grant &&
        add.created_at <= start &&
        single(add, "p", seller) &&
        single(add, "h", channel) &&
        single(add, "t", "stream") &&
        JSON.parse(add.content).actor === viewer,
    );
    if (notices.length > 1) assert(notices[1].created_at < add.created_at);
  }
  async function handlePost(post) {
    const event = post.id;
    const prefix = "@" + handle + " ";
    if (!addressed(post, route)) return;
    const prompt = post.content.slice(prefix.length).trim();
    if (!prompt || db.prepare("SELECT 1 FROM requests WHERE id=?").get(event))
      return;
    const links = tags(post, "e");
    const thread = links.length ? links[0][1] : event;
    if (links.length) {
      if (
        !hex.test(thread) ||
        links.length !== 1 ||
        links[0].length !== 4 ||
        links[0][2] !== "" ||
        links[0][3] !== "reply"
      )
        return;
      const first = db
        .prepare("SELECT at FROM requests WHERE id=? AND status='root'")
        .get(thread);
      if (!first || first.at > post.created_at) return;
    }
    // Count attempts, including failures, across restarts. No delayed queue.
    const count = (since) =>
      db
        .prepare(
          "SELECT count(*) AS n FROM requests WHERE at>=? AND status!='limited'",
        )
        .get(since).n;
    if (count(now() - 60) >= 4 || count(now() - 86400) >= 40) {
      db.prepare("INSERT INTO requests VALUES (?,?,'limited')").run(
        event,
        now(),
      );
      report({ result: "rate limited" });
      return;
    }
    await access();
    db.prepare("INSERT INTO requests VALUES (?,?,'pending')").run(event, now());
    const source = { relay: origin, channel, event, seller, thread };
    const output = [
      ["h", channel],
      ["e", thread, "", "reply"],
      ["p", viewer],
    ];
    const result = await deliver({
      root,
      source,
      report,
      execute: async () => {
        const content = await execute({ source, viewer, prompt });
        return JSON.stringify(
          finalizeEvent(
            { kind: 9, tags: output, content, created_at: now() },
            secret,
          ),
        );
      },
      verify: (body) => {
        const e = authentic(JSON.parse(body), seller, 9);
        assert.deepEqual(e.tags, output);
        return e.id;
      },
      publish: async (body) => {
        await access();
        return client.publish(body);
      },
    });
    if (result === "confirmed") {
      db.prepare("UPDATE requests SET status=? WHERE id=?").run(
        thread === event ? "root" : "reply",
        event,
      );
    }
    report({ result });
  }
  let busy = false;
  async function tick() {
    if (busy) return;
    busy = true;
    try {
      await access();
      db.prepare("DELETE FROM requests WHERE status='limited' AND at<?").run(
        now() - 600,
      );
      const rows = restricted
        ? await privateFeed.mentions()
        : await client.query(mentionFilter(route));
      assert(Array.isArray(rows) && rows.length < 50);
      for (const post of rows
        .map((row) => authentic(row, viewer, 9))
        .sort((a, b) => a.created_at - b.created_at))
        await handlePost(post);
    } finally {
      busy = false;
    }
  }
  return { tick, close: () => db.close() };
}

export async function serveStanding(options, signal) {
  const worker = await standing(options);
  let delay = 10000;
  try {
    while (!signal.aborted) {
      try {
        await worker.tick();
        delay = 10000;
      } catch {
        options.report({ result: "paused: check access, job or transport" });
        delay = Math.min(300000, delay * 2);
      }
      await sleep(delay, undefined, { signal }).catch((err) => {
        if (!signal.aborted) throw err;
      });
    }
  } finally {
    worker.close();
  }
}
