import test from "node:test";
import assert from "node:assert/strict";
import { buyer } from "./buyer.mjs";
import { mkdtemp, mkdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
const sellerKey = "b".repeat(64),
  buyerKey = "a".repeat(64),
  id = "c".repeat(64);
const req = {
  source: { seller: sellerKey, channel: "first", relay: "example" },
  viewer: "d".repeat(64),
  prompt: "question",
};
async function setup(t, change = () => {}, pending = false) {
  const results = await mkdtemp(join(tmpdir(), "pilot-"));
  t.after(() => rm(results, { recursive: true, force: true }));
  const calls = [];
  let n = 1;
  const execute = buyer({
    sellerKey,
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
        return { job_id: id };
      }
      assert.equal(args.job_id, id);
      if (method === "reply") {
        n++;
        return { ok: true, turn: n };
      }
      if (pending) {
        pending = false;
        throw Error("private result content is pending; retry the read");
      }
      const path = join(results, id + (n > 1 ? "-t2" : ""));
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
  return { calls, execute };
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
