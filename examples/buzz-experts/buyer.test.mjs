import test from "node:test";
import assert from "node:assert/strict";
import { buyer } from "./buyer.mjs";
import { mkdtemp, mkdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
const sellerKey = "b".repeat(64),
  buyerKey = "a".repeat(64),
  firstId = "c".repeat(64);
const req = {
  source: { seller: sellerKey, channel: "first", relay: "example" },
  viewer: "d".repeat(64),
  prompt: "question",
};
async function setup(t, change = () => {}, pending = false, continuity) {
  const results = await mkdtemp(join(tmpdir(), "pilot-"));
  t.after(() => rm(results, { recursive: true, force: true }));
  const calls = [];
  const turns = new Map(), ids = [];
  const execute = buyer({
    sellerKey,
    continuity,
    buyerKey,
    results,
    until: Math.floor(Date.now() / 1000) + 600,
    screen: async () => true,
    call: async (method, args) => {
      calls.push(method);
      if (method === "post_job") {
        assert.deepEqual(
          [
            args.seller_pubkey,
            args.visibility,
            args.payment,
            args.max_sats,
            args.max_session_sats,
            args.accepts_delivery,
          ],
          [sellerKey, "private", "none", 0, 0, ["inline"]],
        );
        const next = turns.size ? "e".repeat(64) : firstId;
        turns.set(next, 1);
        return { job_id: next };
      }
      const id = args.job_id;
      assert(turns.has(id));
      let n = turns.get(id);
      if (method === "collect") {
        assert.deepEqual(args, { job_id: id, turn: n });
        return { ok: true };
      }
      if (method === "reply") {
        ids.push(id);
        turns.set(id, ++n);
        return { ok: true, turn: n };
      }
      if (pending) {
        pending = false;
        throw Error("private result content is pending; retry the read");
      }
      const path = join(results, id + (n > 1 ? "-t" + n : ""));
      await mkdir(path, { recursive: true });
      await writeFile(join(path, "answer.txt"), "answer " + n);
      const j = {
        job_id: id,
        accepted: {
          job_id: id,
          seller_pubkey: sellerKey,
          amount_sats: 0,
          payment_mode: "none",
        },
        offer: {
          author_pubkey: buyerKey,
          targeted: true,
          seller_pubkey: sellerKey,
          payment_mode: "none",
          amount_sats: 0,
        },
        session: { turn: n, turn_status: "done" },
        results: Array(n).fill({ seller_pubkey: sellerKey, amount_sats: 0 }),
        settlement: {
          state: "settled",
          turn: n,
          delivery: "inline",
          pay: { state: "none", amount_sats: 0 },
          results_path: path,
        },
      };
      change(j);
      return j;
    },
  });
  return { calls, execute, ids };
}
test("private free settlement, same-channel follow-up only", async (t) => {
  const { execute, calls } = await setup(t);
  assert.equal(await execute(req), "answer 1");
  assert.equal(await execute(req), "answer 2");
  assert.deepEqual(calls, ["post_job", "get_job", "reply", "get_job"]);
  await assert.rejects(execute(req));
});
test("another channel starts independently", async (t) => {
  const { execute, calls } = await setup(t);
  await execute(req);
  await execute({ ...req, source: { ...req.source, channel: "other" } });
  assert.equal(calls[2], "post_job");
});
test("reject mismatched seller, state, amount, turn or path", async (t) => {
  for (const mutate of [
    (j) => (j.results[0].seller_pubkey = buyerKey),
    (j) => (j.settlement.state = "failed"),
    (j) => (j.settlement.pay.amount_sats = 1),
    (j) => (j.session.turn = 5),
    (j) => (j.settlement.results_path = "/tmp"),
  ]) {
    const { execute } = await setup(t, mutate);
    await assert.rejects(execute(req));
  }
});
test("transient private result retries only get_job", async (t) => {
  const { execute, calls } = await setup(t, () => {}, true);
  assert.equal(await execute(req), "answer 1");
  assert.deepEqual(calls, ["post_job", "get_job", "get_job"]);
});

test("interleaved roots resume the older job, never the most recent", async t => {
  const { execute, calls, ids } = await setup(t);
  const a = "1".repeat(64), b = "2".repeat(64), c = "3".repeat(64);
  const ask = (thread, event = thread, viewer = req.viewer) =>
    execute({ ...req, viewer, source: { ...req.source, event, thread } });
  await ask(a);
  await ask(b);
  await assert.rejects(ask(a));
  await assert.rejects(ask(a, c, buyerKey));
  await assert.rejects(ask("4".repeat(64), c));
  assert.equal(await ask(a, c), "answer 2");
  await assert.rejects(ask(a, c));
  assert.deepEqual(ids, [firstId]);
  assert.deepEqual(calls, ["post_job","get_job","post_job","get_job","reply","get_job"]);
});

test("standing buyer validates turn three; ambiguous state never reopens a job", async t => {
  const sessions = new Map();
  const { execute, calls } = await setup(t, () => {}, false, sessions);
  for (let n = 1; n <= 3; n++) assert.equal(await execute(req), "answer " + n);
  sessions.set([...sessions.keys()][0], null);
  await assert.rejects(execute(req));
  assert.deepEqual(calls, ["post_job","get_job","reply","get_job","reply","get_job"]);
});

const race = "collect: job lifecycle relay: private result content is pending; retry the read";
test("failed auto-collection retries just the pinned free turn", async t => {
  let retry = true;
  const f = await setup(t, j => {
    if (retry) j.settlement = {state:"failed",error:race,turn:1};
    retry = false;
  });
  assert.equal(await f.execute(req),"answer 1");
  assert.deepEqual(f.calls,["post_job","get_job","collect","get_job"]);
});
test("never collect review refusals, wrong turns, paid or misdirected results", async t => {
  for(const change of [
    j=>j.settlement.error="review refused",
    j=>j.settlement.turn=2,
    j=>j.offer.payment_mode="sat",
    j=>j.results[0].seller_pubkey=buyerKey,
    j=>j.results[0].amount_sats=1,
  ]){
    const f=await setup(t,j=>{ j.settlement={state:"failed",error:race,turn:1};change(j) });
    await assert.rejects(f.execute(req));
    assert.deepEqual(f.calls,["post_job","get_job"]);
  }
});
