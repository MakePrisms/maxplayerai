import test from "node:test";
import assert from "node:assert/strict";
import {
  generateSecretKey,
  getPublicKey,
  finalizeEvent,
  verifyEvent,
} from "nostr-tools/pure";
import { mkdtemp, mkdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { standing, privateMentions } from "./standing.mjs";

async function fixture(t, restricted = false) {
  const start = 1900000000;
  t.mock.method(Date, "now", () => 1000 * (start + 10));
  const secret = generateSecretKey(),
    signer = generateSecretKey(),
    user = generateSecretKey();
  const viewer = getPublicKey(user),
    seller = getPublicKey(secret),
    authority = getPublicKey(signer);
  const channel = "00000000-0000-4000-8000-000000000001";
  const root = await mkdtemp(join(tmpdir(), "standing-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const sign = (kind, tags, content = "", key = signer, created_at = start) =>
    finalizeEvent({ kind, tags, content, created_at }, key);
  const stream = [
    ["d", channel],
    ["t", "stream"],
  ];
  const notice = [
    ["h", channel],
    ["p", seller],
    ["t", "stream"],
  ];
  const data = {
    39000: [sign(39000, [...stream, ["public"]])],
    39002: [
      sign(39002, [
        ...stream,
        ["p", viewer, "", "owner"],
        ["p", seller, "", "member"],
      ]),
    ],
    44100: [sign(44100, notice, JSON.stringify({ actor: viewer }))],
    9: [],
  };
  const posts = [],
    calls = [],
    reports = [];
  const open = async () => ({
    signer: authority,
    query: async (f) => {
      if (f.kinds[0] === 44100) assert.equal(f["#h"], undefined);
      if (f.kinds[0] === 9) {
        assert.deepEqual(f.authors, [viewer]);
        assert.deepEqual(f["#h"], [channel]);
        assert.deepEqual(f["#p"], [seller]);
      } else assert.equal(f.consistency, "strong");
      return data[f.kinds[0]];
    },
    publish: async (body) => {
      const e = JSON.parse(body);
      assert(verifyEvent(e));
      assert.equal(e.pubkey, seller);
      posts.push(e);
      return { accepted: true, event_id: e.id };
    },
  });
  const buyerKey = "b".repeat(64),
    id = "a".repeat(64);
  let turn = 0;
  const sellerKey = getPublicKey(generateSecretKey());
  const payloads = [];
  const market = {
    sellerKey,
    buyerKey,
    results: root,
    screen: async () => true,
    call: async (method, args) => {
      calls.push(method);
      payloads.push(args);
      if (method === "post_job") {
        assert.equal(args.max_sats, 0);
        assert.equal(args.visibility, "private");
        assert.equal(args.seller_pubkey, sellerKey);
        turn = 1;
        return { job_id: id };
      }
      assert.equal(args.job_id, id);
      if (method === "reply") return { ok: true, turn: ++turn };
      assert.equal(method, "get_job");
      const path = join(root, id + (turn === 1 ? "" : "-t" + turn));
      await mkdir(path);
      await writeFile(join(path, "answer.txt"), "answer " + turn);
      return {
        job_id: id,
        offer: {
          author_pubkey: buyerKey,
          seller_pubkey: sellerKey,
          targeted: true,
          amount_sats: 0,
          payment_mode: "none",
        },
        accepted: {
          job_id: id,
          seller_pubkey: sellerKey,
          amount_sats: 0,
          payment_mode: "none",
        },
        session: { turn, turn_status: "done" },
        results: Array(turn).fill({ seller_pubkey: sellerKey, amount_sats: 0 }),
        settlement: {
          turn,
          state: "settled",
          delivery: "inline",
          pay: { state: "none", amount_sats: 0 },
          results_path: path,
        },
      };
    },
  };
  const config = {
    origin: "https://test.communities.buzz.xyz",
    authority,
    channel,
    viewer,
    secret,
    handle: "alpha",
    grant: data[44100][0].id,
    start,
    root,
    market,
    open,
    report: (x) => reports.push(x),
  };
  if (restricted) {
    data[39000] = [sign(39000, [...stream, ["private"]])];
    data[39002] = [
      sign(39002, [
        ...stream,
        ["p", viewer, "", "owner"],
        ["p", seller, "", "writer"],
      ]),
    ];
    const reader = await open();
    config.privateFeed = privateMentions({
      sellerKey,
      origin: config.origin,
      authority,
      channel,
      viewer,
      seller,
      handle: config.handle,
      start,
      query: reader.query,
    });
    config.open = async () => ({
      ...reader,
      query: async (f) => {
        assert.deepEqual(
          f.kinds,
          [44100, 44101],
          "seller may only read its own notices",
        );
        return reader.query(f);
      },
    });
  }
  let worker = await standing(config);
  t.after(() => worker.close());
  const ask = (
    text,
    links = [],
    key = user,
    at = start + 10,
    recipients = [["p", seller]],
  ) => sign(9, [["h", channel], ...recipients, ...links], text, key, at);
  return {
    config,
    ask,
    posts,
    calls,
    payloads,
    data,
    market,
    reports,
    sign,
    notice,
    start,
    stream,
    secret,
    tick: () => worker.tick(),
    restart: async () => {
      worker.close();
      worker = await standing(config);
    },
  };
}
test("signed public mentions: no workflow DM, restart keeps job and quota", async (t) => {
  const f = await fixture(t);
  const root = f.ask("@alpha France");
  f.data[9] = [root];
  await Promise.all([f.tick(), f.tick()]);
  const link = [["e", root.id, "", "reply"]];
  for (let i = 2; i <= 5; i++) {
    await f.restart();
    f.data[9].push(f.ask("@alpha question " + i, link));
    await f.tick();
  }
  assert.equal(f.posts.length, 4);
  assert.deepEqual(
    f.calls.filter((x) => x !== "get_job"),
    ["post_job", "reply", "reply", "reply"],
  );
  assert.equal(f.reports.at(-1).result, "rate limited");
  assert.equal(f.posts.at(-1).content, "answer 4");
});
test("reject plain text, stale, wrong handle, unknown root and forged mentions", async (t) => {
  const f = await fixture(t);
  f.data[9] = [
    f.ask("@alpha hi", [], undefined, f.start),
    f.ask("@alpha hi", [], undefined, undefined, []),
    f.ask("@alphabet hi"),
    f.ask("@alpha hi", [["e", "a".repeat(64), "", "reply"]]),
  ];
  await f.tick();
  f.data[9] = [f.ask("@alpha hi", [], f.secret)];
  await assert.rejects(f.tick());
  f.data[9] = [{ ...f.ask("@alpha hi"), content: "@alpha forged" }];
  await assert.rejects(f.tick());
  assert.deepEqual(f.calls, []);
});
test("private visibility, absent member and revoked grant block execution", async (t) => {
  const f = await fixture(t);
  f.data[9] = [f.ask("@alpha hi")];
  for (const [kind, row] of [
    [39000, f.sign(39000, [...f.stream, ["private"]])],
    [39002, f.sign(39002, f.stream)],
    [44100, f.sign(44101, f.notice)],
  ]) {
    const before = f.data[kind];
    f.data[kind] = [row];
    await assert.rejects(f.tick());
    f.data[kind] = before;
  }
  assert.deepEqual(f.calls, []);
});
test("removal during compute stops delivery and restart does not replay", async (t) => {
  const f = await fixture(t);
  const previous = f.data[39002];
  f.data[9] = [f.ask("@alpha hi")];
  const call = f.market.call;
  f.market.call = async (...args) => {
    f.data[39002] = [];
    return call(...args);
  };
  await f.restart();
  await assert.rejects(f.tick());
  f.data[39002] = previous;
  await f.restart();
  await f.tick();
  assert.deepEqual(f.calls, ["post_job", "get_job"]);
  assert.deepEqual(f.posts, []);
});

test("other channel notices do not mask a later removal; full page fails closed", async (t) => {
  const f = await fixture(t);
  f.data[9] = [f.ask("@alpha hi")];
  const notices = f.data[44100];
  const other = f.sign(44100, [["h", "elsewhere"], ...f.notice.slice(1)]);
  notices.unshift(other);
  notices.push(f.sign(44101, f.notice, "", undefined, f.start + 1));
  await assert.rejects(f.tick());
  notices.pop();
  f.data[44100] = [...notices, ...Array(98).fill(other)];
  await assert.rejects(f.tick());
  assert.deepEqual(f.calls, []);
  f.data[44100] = notices;
  await f.tick();
  assert.equal(f.posts.length, 1);
});

test("private writer: reader forwards only signed explicit mentions, not roster or unrelated messages", async (t) => {
  const f = await fixture(t, true);
  const mention = f.ask("@alpha hello");
  f.data[9] = [
    f.ask("unrelated"),
    f.ask("@alphabet nope"),
    f.ask("@alpha no tag", [], undefined, undefined, []),
    mention,
  ];
  const feed = f.config.privateFeed;
  assert.deepEqual(
    (await feed.mentions({ authors: [] })).map((e) => e.id),
    [mention.id],
  );
  await f.tick();
  assert.equal(f.posts.length, 1);
  assert.deepEqual(f.calls, ["post_job", "get_job"]);
  f.data[39002] = [
    f.sign(
      39002,
      f.data[39002][0].tags.map((row) =>
        row[3] === "writer" ? [...row.slice(0, 3), "member"] : row,
      ),
    ),
  ];
  f.data[9] = [f.ask("@alpha changed")];
  await assert.rejects(f.tick());
  assert.equal(f.posts.length, 1);
  await assert.rejects(
    standing({ ...f.config, channel: "10000000-0000-4000-8000-000000000001" }),
  );
});
test("private reader cannot continue after visibility change", async (t) => {
  const f = await fixture(t, true);
  f.data[39000] = [f.sign(39000, [...f.stream, ["public"]])];
  f.data[9] = [f.ask("@alpha hello")];
  await assert.rejects(f.tick());
  assert.equal(f.calls.length, 0);
});

for (const restricted of [false, true]) {
  const mode = restricted ? "private" : "public";
  test(mode + ": only addressed text reaches a separate seller; no DM or thread history", async (t) => {
    const f = await fixture(t, restricted);
    const connector = getPublicKey(f.secret);
    if (!restricted) {
      f.data[39002] = [f.sign(39002, [...f.stream,
        ["p", f.config.viewer, "", "owner"], ["p", connector, "", "bot"]])];
    }
    const first = f.ask("@alpha first");
    const link = [["e", first.id, "", "reply"]];
    f.data[9] = [
      f.ask("hidden channel text", [], undefined, undefined, []),
      f.ask("@alpha hidden plain text", [], undefined, undefined, []),
      f.ask("@alpha hidden wrong", [], undefined, undefined, [["p", f.market.sellerKey]]),
      f.ask("@alpha hidden multiple", [], undefined, undefined, [["p", connector], ["p", "1".repeat(64)]]),
      first,
    ];
    await f.tick();
    f.data[9] = [
      f.ask("hidden follow-up", link),
      f.ask("@alpha second", link),
    ];
    await f.tick();
    assert.deepEqual(f.payloads.map(x => x.task ?? x.text).filter(Boolean), ["first", "second"]);
    for (const value of ["hidden", connector, first.id, f.config.viewer, f.config.channel, f.config.origin])
      assert(!JSON.stringify(f.payloads).includes(value));
    assert.equal(f.posts.length, 2);
    for (const e of f.posts) {
      assert.equal(e.kind, 9);
      assert.equal(e.pubkey, connector);
      assert.deepEqual(e.tags[1], ["e", first.id, "", "reply"]);
    }
  });

  test(mode + ": reject shared keys and a seller in the Buzz roster", async (t) => {
    const f = await fixture(t, restricted);
    for (const sellerKey of [undefined, getPublicKey(f.secret), f.market.buyerKey, f.config.viewer])
      await assert.rejects(standing({...f.config, market: {...f.market, sellerKey}}), /Distinct/);
    f.data[39002] = [f.sign(39002, [...f.data[39002][0].tags, ["p", f.market.sellerKey, "", "bot"]])];
    f.data[9] = [f.ask("@alpha blocked")];
    await assert.rejects(f.tick(), /Remove the marketplace seller/);
    assert.deepEqual(f.calls, []);
  });
}

test("Desktop reads only the pinned private mention, not local intent, and fences session changes", async (t) => {
  const { desktopMentions } = await import("./mention-feed.mjs");
  const f = await fixture(t, true);
  const scope = f.config.privateFeed.scope;
  const message = f.ask("@alpha hello");
  f.data[9] = [message, {...f.ask("@alpha local"), delivery: "pending"},
    {...f.ask("@alpha unsigned"), sig: undefined}, f.ask("unrelated")];
  let swap = false;
  const session = {
    relayAuthor: scope.authority,
    channels: { list: () => ({status: "ready", channels: [
      { id: scope.channel, visibility: "private", viewerRole: "owner", channelType: "stream" },
    ]}) },
    async readPage([filter], options) {
      assert(options.fresh && filter.consistency === "strong");
      assert([39000, 39002, 9].includes(filter.kinds[0]));
      if (filter.kinds[0] === 9) {
        assert.deepEqual(filter["#p"], [scope.seller]);
        assert.deepEqual(filter["#h"], [scope.channel]);
        assert.deepEqual(filter.authors, [scope.viewer]);
        if (swap) state.session = {...session};
      }
      const events = f.data[filter.kinds[0]];
      return {events, relayCount: events.length};
    },
  };
  const state = {session, status: "ready", viewer: scope.viewer, origin: scope.origin};
  const feed = desktopMentions({snapshot: () => state}, scope);
  assert.deepEqual((await feed.mentions()).map(e => e.id), [message.id]);
  swap = true;
  await assert.rejects(feed.mentions());
  await assert.rejects(feed.check());
});
