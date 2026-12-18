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

async function fixture(t, viewer = "a".repeat(64)) {
  t.mock.method(Date,"now",()=>1900000000000);
  const root = await mkdtemp(join(tmpdir(), "buzz-enroll-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const secret = generateSecretKey(),
    relay = generateSecretKey(),
    key = getPublicKey(secret),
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

async function threads(t) {
  const user = generateSecretKey(), f = await fixture(t, getPublicKey(user));
  const { channel, viewer } = f.input;
  const tags = f.data[9][0].tags;
  f.data[39000] = [f.sign(39000, [["d",channel],["t","stream"],["public"]])];
  const client = await f.config.open();
  let original;
  const service = pilot({
    ...f.config, publicThreads: true, attempts: 3,
    open: async () => ({
      ...client,
      query: async filter => {
        if (!filter.ids) return client.query(filter);
        assert.deepEqual(filter, { ids: [original.id], kinds: [9], authors: [viewer], "#h": [channel], limit: 1 });
        return [original];
      },
    }),
  });
  const request = { ...f.input, threaded: true };
  await assert.rejects(f.p.pair({ ...request, phase: "check" }));
  for (const phase of ["check","listen"]) await service.pair({ ...request, phase });
  async function send(text, links = [], key = user, at = 1900000000, tamper = false) {
    const content = "@alpha " + text;
    original = finalizeEvent({
      kind: 9, created_at: at, content, tags: [["h",channel], ...links, ["client-id","random"]],
    }, key);
    if (tamper) original.sig = "0".repeat(128);
    f.data[9] = [f.sign(9,tags,"vps-thread-v1 " + channel + " " + original.id + " " + content)];
    await service.tick();
    return original.id;
  }
  return { ...f, send, service };
}
for (const nested of [false, true]) {
  test("signed thread lookup and reply to older root; nested=" + nested, async t => {
    const f = await threads(t);
    const a = await f.send("France"), answer = JSON.parse(f.sent.at(-1));
    const b = await f.send("Italy");
    const event = await f.send("river?", nested
      ? [["e",a,"","root"],["e",answer.id,"","reply"]]
      : [["e",a,"","reply"]]);
    await f.service.tick();
    assert.deepEqual(f.jobs.map(j=>j.source.thread), [a,b,a]);
    const reply = JSON.parse(f.sent.at(-1));
    assert(verifyEvent(reply));
    assert.equal(f.jobs[2].source.event, event);
    assert.deepEqual(reply.tags.filter(t=>t[0]==="e"), [["e",a,"","reply"]]);
  });
}
test("unknown, mismatched, stale, tampered, self and private replies cannot run", async t => {
  const f = await threads(t), a = await f.send("France");
  const links = [["e",a,"","reply"]];
  await f.service.tick();
  await f.send("unknown", [["e","0".repeat(64),"","reply"]]);
  await f.send("wrong parent", [["e",a,"","root"],...links]);
  await f.send("old",links,undefined,1899999000);
  await f.send("wrong author",links,generateSecretKey());
  await f.send("self",links,f.config.secret);
  await f.send("bad signature",links,undefined,1900000000,true);
  assert.equal(f.jobs.length,1);
  await f.send("valid",links);
  await f.send("another",links);
  assert.equal(f.jobs.length,2);
  f.data[39000] = [f.sign(39000,[["d",f.input.channel],["t","stream"],["private"]])];
  await f.send("new root");
  assert.equal(f.jobs.length,2);
  assert.equal(f.reports.at(-1).status,412);
});

test("private tagged follow-up shares session and stays flat under the original question", async t => {
  const f = await fixture(t);
  await f.listen();
  await f.p.tick();
  const first = JSON.parse(f.sent.at(-1));
  assert.equal(first.tags[1][3], "reply");
  const follow = text => f.sign(9, f.data[9][0].tags,
    "vps-channel-v2 " + f.input.channel + " " + "e".repeat(64) + " " + text);
  f.data[9] = [follow("untagged"), follow("@other hi")];
  await f.p.tick();
  assert.equal(f.jobs.length, 1);
  f.data[9] = [follow("@alpha river?")];
  await f.p.tick();
  await f.p.tick();
  assert.equal(f.jobs.length, 2);
  assert.equal(f.jobs[1].prompt, "river?");
  const scope = ({ viewer, source: { event, ...rest } }) => ({ viewer, ...rest });
  assert.deepEqual(scope(f.jobs[0]), scope(f.jobs[1]));
  assert.equal(f.jobs[1].source.thread, undefined);
  assert.equal(f.sent.length, 3); // first answer retried once
  const reply = JSON.parse(f.sent.at(-1));
  assert(verifyEvent(reply));
  assert.equal(f.jobs[1].source.event, "e".repeat(64));
  assert.deepEqual(reply.tags, [["h",f.input.channel],["e","f".repeat(64),"","reply"],["p",f.input.viewer]]);
  assert.deepEqual(reply.tags, first.tags);
});

for (const roots of [0,1,2]) test("private channel fallback with "+roots+" roots (one uses legacy workflow)", async t => {
  const f = await fixture(t);
  const p = pilot({...f.config, publicThreads:true, attempts:3});
  await p.pair({...f.input,phase:"listen"});
  const {tags,content} = f.data[9][0];
  if (roots) await p.tick();
  if (roots===2) {
    f.data[9]=[f.sign(9,tags,content.replace("f".repeat(64),"b".repeat(64)))];
    await p.tick();
  }
  const version = roots===1 ? "vps-channel-v1" : "vps-channel-v2";
  f.data[9]=[f.sign(9,tags,version+" "+f.input.channel+" "+"e".repeat(64)+" @alpha river?")];
  await p.tick();
  assert.equal(f.jobs.length, roots+1);
  assert.deepEqual(JSON.parse(f.sent.at(-1)).tags,[["h",f.input.channel],["p",f.input.viewer]]);
});

for (const lost of [false,true]) test("flat follow-up never redirects after "+(lost?"timeout":"rejection"),async t=>{
  const f=await fixture(t), client=await f.config.open(), sent=[];
  const p=pilot({...f.config,open:async()=>({...client,publish:async body=>{
    const e=JSON.parse(body);
    sent.push(body);
    assert(verifyEvent(e));
    if(sent.length===2) {
      if(lost) throw new DOMException("lost","TimeoutError");
      return {accepted:false};
    }
    return {accepted:true,event_id:e.id};
  }})});
  await p.pair({...f.input,phase:"listen"});
  await p.tick();
  f.data[9]=[f.sign(9,f.data[9][0].tags,"vps-channel-v2 "+f.input.channel+" "+"e".repeat(64)+" @alpha river?")];
  await p.tick();
  await p.tick();
  assert.equal(f.jobs.length,2);
  assert.equal(sent.length,lost?3:2);
  assert.deepEqual(JSON.parse(sent[1]).tags,JSON.parse(sent[0]).tags);
  if(lost) assert.equal(sent[2],sent[1]);
});

test("public thread survives failure before a follow-up settles", async t=>{
 const f=await threads(t);
 const a=await f.send("France");
 const original=f.jobs.push;
 f.jobs.push=()=>{throw Error("before settlement")};
 await f.send("failed",[["e",a,"","reply"]]);
 f.jobs.push=original;
 await f.send("retry",[["e",a,"","reply"]]);
 assert.equal(f.jobs[1].source.thread,a);
 assert.equal(f.jobs[1].prompt,"retry");
});
