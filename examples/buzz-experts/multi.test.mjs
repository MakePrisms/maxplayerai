import test from "node:test";
import assert from "node:assert/strict";
import { mkdir, mkdtemp, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  finalizeEvent,
  generateSecretKey,
  getPublicKey,
  verifyEvent,
} from "nostr-tools/pure";
import { serveMulti } from "./multi.mjs";

async function fixture(t) {
  const start = 1900000000;
  let now = start;
  t.mock.method(Date, "now", () => now * 1000);
  const base = await mkdtemp(join(tmpdir(), "multi-"));
  t.after(() => rm(base, { recursive: true, force: true }));
  const signer = generateSecretKey(),
    user = generateSecretKey();
  const viewer = getPublicKey(user),
    authority = getPublicKey(signer);
  const channel = "00000000-0000-4000-8000-000000000001";
  const sign = (kind, tags, content = "", key = signer, created_at = start) =>
    finalizeEvent({ kind, tags, content, created_at }, key);
  const stream = [
    ["d", channel],
    ["t", "stream"],
  ];
  const data = {
    39000: [sign(39000, [...stream, ["public"]])],
    44100: [],
    9: [],
  };
  const connections = [],
    posts = [],
    calls = [],
    reports = [];
  async function expert(handle, id) {
    const secret = generateSecretKey(),
      seller = getPublicKey(secret);
    const root = join(base, handle),
      results = join(base, handle + "-results");
    await mkdir(root, { mode: 0o700 });
    await mkdir(results, { mode: 0o700 });
    const notice = sign(
      44100,
      [
        ["h", channel],
        ["p", seller],
        ["t", "stream"],
      ],
      JSON.stringify({ actor: viewer }),
    );
    data[44100].push(notice);
    const open = async (origin, key) => {
      connections.push(getPublicKey(key));
      assert.equal(getPublicKey(key), seller);
      return {
        signer: authority,
        query: async (filter) => {
          if (filter.kinds[0] === 9) assert.deepEqual(filter["#p"], [seller]);
          // Deliberately overdeliver: signed routing must be checked locally.
          return data[filter.kinds[0]];
        },
        publish: async (body) => {
          const event = JSON.parse(body);
          assert(verifyEvent(event));
          assert.equal(event.pubkey, seller);
          posts.push(event);
          return { accepted: true, event_id: event.id };
        },
      };
    };
    const buyerKey = getPublicKey(generateSecretKey());
    const sellerKey = getPublicKey(generateSecretKey());
    let turn = 0;
    const free = {
      seller_pubkey: sellerKey,
      amount_sats: 0,
      payment_mode: "none",
    };
    async function call(method, args) {
      if (method === "post_job") {
        calls.push([handle, method, args.task]);
        assert.equal(args.seller_pubkey, sellerKey);
        assert.equal(args.max_sats, 0);
        turn = 1;
        return { job_id: id };
      }
      assert.equal(args.job_id, id);
      if (method === "reply") {
        calls.push([handle, method, args.text]);
        return { ok: true, turn: ++turn };
      }
      assert.equal(method, "get_job");
      const path = join(results, id + (turn === 1 ? "" : "-t" + turn));
      await mkdir(path);
      await writeFile(join(path, "answer.txt"), handle + " " + turn);
      return {
        job_id: id,
        offer: { ...free, author_pubkey: buyerKey, targeted: true },
        accepted: { ...free, job_id: id },
        session: { turn, turn_status: "done" },
        results: Array(turn).fill(free),
        settlement: {
          turn,
          state: "settled",
          delivery: "inline",
          pay: { state: "none", amount_sats: 0 },
          results_path: path,
        },
      };
    }
    return {
      seller,
      handle,
      secret,
      grant: notice.id,
      start,
      open,
      root,
      market: { sellerKey, buyerKey, results, call, screen: async () => true },
    };
  }
  const a = await expert("alpha", "1".repeat(64));
  const b = await expert("beta", "2".repeat(64));
  data[39002] = [
    sign(39002, [
      ...stream,
      ["p", viewer, "", "owner"],
      ["p", a.seller, "", "member"],
      ["p", b.seller, "", "member"],
    ]),
  ];
  function ask(expert, prompt, thread, target = expert) {
    const tags = [
      ["h", channel],
      ["p", target.seller],
    ];
    if (thread) tags.push(["e", thread, "", "reply"]);
    const e = sign(9, tags, "@" + expert.handle + " " + prompt, user, ++now);
    data[9].push(e);
    return e.id;
  }
  // Stop after the first poll by each worker, never wait for another interval.
  async function run() {
    const stop = new AbortController(),
      seen = new Set();
    const timer = setTimeout(() => stop.abort(), 15000);
    try {
      await serveMulti(
        {
          origin: "https://test.communities.buzz.xyz",
          authority,
          viewer,
          channel,
          experts: [a, b],
          report: (event) => {
            reports.push(event);
            seen.add(event.handle);
            if (seen.size === 2) stop.abort();
          },
        },
        stop.signal,
      );
      assert.equal(seen.size, 2);
    } finally {
      clearTimeout(timer);
    }
  }
  return { a, b, ask, run, connections, reports, posts, calls };
}

test("interleaved signed queries resume only the addressed seller's session across restart", async (t) => {
  const { a, b, ask, run, calls, posts, reports } = await fixture(t);
  // Alpha's first job cannot complete until beta has published. A serial
  // supervisor would block the entire channel.
  const ready = Promise.withResolvers();
  const open = b.open;
  b.open = async (...args) => {
    const client = await open(...args);
    return {
      ...client,
      publish: async (body) => {
        const ack = await client.publish(body);
        ready.resolve();
        return ack;
      },
    };
  };
  const call = a.market.call;
  a.market.call = async (...args) => {
    if (args[0] === "post_job") await ready.promise;
    return call(...args);
  };
  ask(a, "crossed handle", undefined, b);
  const one = ask(a, "first");
  const two = ask(b, "second");
  await run();
  ask(a, "wrong root", two);
  ask(b, "wrong root", one);
  ask(b, "continue second", two);
  ask(a, "continue first", one);
  await run();
  assert.deepEqual(
    reports.map((r) => r.result),
    Array(4).fill("confirmed"),
  );
  for (const [expert, thread, task] of [
    [a, one, "first"],
    [b, two, "second"],
  ]) {
    const { handle, seller } = expert;
    assert.deepEqual(
      calls.filter((c) => c[0] === handle),
      [
        [handle, "post_job", task],
        [handle, "reply", "continue " + task],
      ],
    );
    const replies = posts.filter((e) => e.pubkey === seller);
    assert.deepEqual(
      replies.map((e) => e.content),
      [handle + " 1", handle + " 2"],
    );
    for (const e of replies)
      assert.deepEqual(
        e.tags.filter((t) => t[0] === "e"),
        [["e", thread, "", "reply"]],
      );
  }
});

test("reject conflicting configuration before connecting either expert", async (t) => {
  const { a, b, run, connections } = await fixture(t);
  const alias = b.root + "-alias";
  await symlink(a.root, alias);
  for (const [overrides, error] of [
    [{ seller: a.seller, secret: a.secret }, /Duplicate identity/],
    [{ secret: a.secret }, /Seller key mismatch/],
    [{ handle: a.handle }, /Duplicate handle/],
    [{ grant: a.grant }, /Duplicate grant/],
    [{ root: alias }, /Duplicate directory/],
    [{ root: a.market.results }, /Duplicate directory/],
    [
      { market: { ...b.market, results: a.market.results } },
      /Duplicate directory/,
    ],
    [
      { market: { ...b.market, buyerKey: a.market.buyerKey } },
      /Duplicate identity/,
    ],
    [{ market: { ...b.market, sellerKey: a.seller } }, /Duplicate identity/],
    [{ market: { ...b.market, buyerKey: a.seller } }, /Duplicate identity/],
    [
      { market: { ...b.market, call: a.market.call } },
      /Duplicate buyer adapter/,
    ],
  ]) {
    const saved = { ...b };
    Object.assign(b, overrides);
    await assert.rejects(run, error);
    Object.assign(b, saved);
  }
  assert.deepEqual(connections, []);
});

test("failed startup and failed job leave the other worker running", async (t) => {
  const { a, b, ask, run, posts, reports } = await fixture(t);
  const open = a.open;
  a.open = async () => {
    throw Error("private detail");
  };
  ask(a, "broken");
  const thread = ask(b, "works");
  await run();
  a.open = open;
  a.market.call = async () => {
    throw Error("private detail");
  };
  ask(b, "again", thread);
  await run();
  assert.deepEqual(
    posts.map((e) => e.content),
    ["beta 1", "beta 2"],
  );
  const failures = reports.filter((e) => e.seller === a.seller);
  assert.match(failures[0].result, /^stopped/);
  assert.match(failures[1].result, /^paused/);
  assert(!JSON.stringify(reports).includes("private detail"));
});
