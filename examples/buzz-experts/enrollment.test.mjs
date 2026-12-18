import test from "node:test";
import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  finalizeEvent,
  getPublicKey,
  generateSecretKey,
  verifyEvent,
} from "nostr-tools/pure";
import { pilot, pairingServer } from "./enrollment.mjs";
import { pairing } from "./plugin.js";

async function fixture(t) {
  t.mock.method(Date,"now",()=>1900000000000);
  const root = await mkdtemp(join(tmpdir(), "buzz-enroll-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const secret = generateSecretKey(),
    relay = generateSecretKey(),
    key = getPublicKey(secret),
    viewer = "a".repeat(64),
    channel = "00000000-0000-4000-8000-000000000001",
    dm = channel.slice(0, -1) + "2",
    event = "f".repeat(64),
    handle = "alpha",
    until = Math.floor(Date.now() / 1000) + 600;
  const input = {
    viewer,
    channel,
    key,
    origin: "https://example.communities.buzz.xyz",
    handle,
    until,
  };
  const sent = [],
    jobs = [],
    reports = [],
    data = {};
  const sign = (
    kind,
    tags,
    content = "",
    created_at = Math.floor(Date.now() / 1000),
  ) => finalizeEvent({ kind, tags, content, created_at }, relay);
  const setup = () => {
    data[13534] = [
      sign(13534, [
        ["member", viewer, "admin"],
        ["member", key, "member"],
      ]),
    ];
    data[44100] = [
      sign(
        44100,
        [
          ["h", channel],
          ["p", key],
          ["t", "stream"],
        ],
        JSON.stringify({ actor: viewer }),
      ),
    ];
    data[39002] = [
      sign(39002, [
        ["t", "dm"],
        ["d", dm],
        ["p", viewer],
        ["p", key],
      ]),
    ];
    data[9] = [
      sign(
        9,
        [
          ["h", dm],
          ["buzz:workflow", "true"],
          ["buzz:workflow-owner", viewer],
          ["p", viewer, "", "owner"],
        ],
        "vps-ai-v1 " + channel + " " + event + " @alpha hello",
      ),
    ];
  };
  const config = {
    root,
    allowedViewer: viewer,
    secret,
    handle,
    until,
    open: async () => ({
      signer: getPublicKey(relay),
      query: async (f) => data[f.kinds[0]],
      publish: async (body) => {
        sent.push(body);
        if (sent.length === 1) throw new DOMException("lost", "TimeoutError");
        return { accepted: true, event_id: JSON.parse(body).id };
      },
    }),
    execute: async (req) => {
      jobs.push(req);
      return "hello";
    },
    report: (r) => reports.push(r),
  };
  const p = pilot(config);
  setup();
  const check = () => p.pair({ ...input, phase: "check" }),
    listen = () => p.pair({ ...input, phase: "listen" });
  return {
    p,
    config,
    input,
    check,
    listen,
    setup,
    data,
    sent,
    jobs,
    reports,
    sign,
  };
}
test("code-free setup, verified inbox, reconnect, no duplicate job", async (t) => {
  const f = await fixture(t),
    server = pairingServer(f.p);
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  t.after(() => server.close());
  const url = "http://127.0.0.1:" + server.address().port;
  const host = {
    request: async (req) => {
      const r = await fetch(req.url, req);
      return { status: r.status, body: await r.text() };
    },
  };
  const pair = pairing(host, url);
  await assert.rejects(
    pair("check", {...f.input, viewer: "b".repeat(64)}, () => {}),
    /not enabled/,
  );
  await pair("check", f.input, () => {});
  await f.p.tick();
  assert.equal(f.jobs.length, 0);
  await pair("listen", f.input, () => {});
  f.data[9] = [f.sign(9, f.data[9][0].tags, f.data[9][0].content)];
  await Promise.all([f.p.tick(), f.p.tick()]);
  await f.p.tick();
  assert.equal(f.jobs.length, 1);
  assert.equal(f.jobs[0].prompt, "hello");
  assert.equal(f.sent.length, 2);
  assert.equal(f.sent[0], f.sent[1]);
  const reply = JSON.parse(f.sent[0]);
  assert.equal(verifyEvent(reply), true);
  assert.equal(reply.pubkey, f.input.key);
  assert.equal(reply.tags[0][1], f.input.channel);
  assert.equal(f.reports.at(-1).result, "confirmed");
});
test("reject untrusted destinations before network", async (t) => {
  const f = await fixture(t);
  let calls = 0;
  const p = pilot({
    ...f.config,
    open: () => {
      calls++;
    },
  });
  for (const origin of [
    "http://example.communities.buzz.xyz",
    "https://localhost",
    "https://example.communities.buzz.xyz.bad",
    "https://evil@x.communities.buzz.xyz",
    "https://x.communities.buzz.xyz/path",
  ])
    await assert.rejects(p.pair({ ...f.input, origin, phase: "check" }));
  assert.equal(calls, 0);
});
test("reject missing admission, stale notice and other actor", async (t) => {
  const f = await fixture(t);
  f.data[13534] = [];
  await assert.rejects(f.check());
  f.setup();
  await f.check();
  const n = f.data[44100][0];
  f.data[44100] = [f.sign(44100, n.tags, n.content, 1)];
  await assert.rejects(f.listen());
  f.data[44100] = [
    f.sign(44100, n.tags, JSON.stringify({ actor: f.input.key })),
  ];
  await assert.rejects(f.listen());
});
for (const mode of [
  "removal",
  "tamper",
  "group DM",
  "wrong owner",
  "wrong channel",
  "old request",
  "revoked while executing",
]) {
  test("fail closed: " + mode, async (t) => {
    const f = await fixture(t);
    let p = f.p;
    if (mode === "revoked while executing") {
      p = pilot({
        ...f.config,
        execute: async () => {
          f.revokeChecked=true;
          f.data[44100] = [];
          return "answer";
        },
      });
      for (const phase of ["check", "listen"])
        await p.pair({ ...f.input, phase });
    } else {
      await f.check();
      await f.listen();
    }
    const e = f.data[9][0];
    if (mode === "removal")
      f.data[44100].push(f.sign(44101, f.data[44100][0].tags));
    if (mode === "tamper") e.content += "!";
    if (mode === "group DM")
      f.data[39002] = [
        f.sign(39002, [...f.data[39002][0].tags, ["p", "c".repeat(64)]]),
      ];
    if (mode === "wrong owner")
      f.data[9] = [
        f.sign(9, [...e.tags, ["buzz:workflow-owner", f.input.key]], e.content),
      ];
    if (mode === "wrong channel")
      f.data[9] = [
        f.sign(9, e.tags, e.content.replace(f.input.channel, "other")),
      ];
    if (mode === "old request") f.data[9] = [f.sign(9, e.tags, e.content, 1)];
    await p.tick();
    if(mode==="revoked while executing")assert.equal(f.revokeChecked,true);
    assert.deepEqual(f.jobs, []);
    assert.deepEqual(f.sent, []);
  });
}

import { connect } from "./enrollment.mjs";
test("two identical calls in one second have distinct valid NIP-98 IDs", async (t) => {
  const ids = new Set(),
    secret = generateSecretKey(),
    origin = "https://example.communities.buzz.xyz";
  t.mock.method(Date, "now", () => 1900000000000);
  t.mock.method(globalThis, "fetch", async (url, options) => {
    if (url === origin + "/")
      return Response.json({ self: "c".repeat(64), requires_nip_fi: false });
    const event = JSON.parse(
      Buffer.from(options.headers.Authorization.slice(6), "base64").toString(),
    );
    assert.equal(verifyEvent(event), true);
    assert.equal(event.kind, 27235);
    assert.equal(event.pubkey, getPublicKey(secret));
    assert.equal(event.created_at, 1900000000);
    ids.add(event.id);
    return Response.json([]);
  });
  const client = await connect(origin, secret);
  await client.query({ kinds: [13534] });
  await client.query({ kinds: [13534] });
  assert.equal(ids.size, 2);
});

test("preflights cannot reserve routes; only a signed addition can",async t=>{
 const f=await fixture(t);
 assert.throws(()=>pilot({...f.config,allowedViewer:undefined}));
 for(let i=2;i<9;i++){
   const input={...f.input,channel:f.input.channel.slice(0,-1)+i};
   await f.p.pair({...input,phase:"check"});
   await assert.rejects(f.p.pair({...input,phase:"listen"}));
 }
 await f.p.tick();
 assert.equal(f.jobs.length,0);
 await f.listen();
 await f.p.tick();
 assert.equal(f.jobs.length,1);
});
