// Inject a bounded, dedicated staging MCP client. Never use the operator's
// production account or convert a failed follow-up into another offer.
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import assert from "node:assert/strict";
const hex = /^[a-f0-9]{64}$/;
const now = () => Math.floor(Date.now() / 1000);
export function buyer({ call, buyerKey, sellerKey, results, screen, until, continuity }) {
  assert(hex.test(buyerKey) && hex.test(sellerKey) && buyerKey !== sellerKey);
  const sessions = continuity ?? new Map();
  const maxTurns = continuity ? 32 : 2;
  async function answer(j, id, n) {
    const a = j.offer,
      s = j.settlement;
    assert(
      j.job_id === id &&
        j.accepted?.job_id === id &&
        j.accepted.seller_pubkey === sellerKey &&
        j.accepted.amount_sats === 0 &&
        j.accepted.payment_mode === "none" &&
        a.author_pubkey === buyerKey &&
        a.targeted === true &&
        a.seller_pubkey === sellerKey &&
        a.payment_mode === "none" &&
        a.amount_sats === 0,
    );
    assert(
      j.session.turn === n &&
        !j.session.context_reset &&
        j.session.turn_status === "done" &&
        s.turn === n &&
        s.state === "settled" &&
        s.delivery === "inline" &&
        s.pay.state === "none" &&
        s.pay.amount_sats === 0,
    );
    assert(
      j.results.length === n &&
        j.results.every(
          (x) => x.seller_pubkey === sellerKey && x.amount_sats === 0,
        ),
    );
    const path = join(results, id + (n === 1 ? "" : "-t" + n));
    assert.equal(s.results_path, path);
    const text = (await readFile(join(path, "answer.txt"), "utf8")).trim();
    assert(
      text &&
        Buffer.byteLength(text) <= 1400 &&
        !text.includes("<think>") &&
        (await screen(text)) === true,
    );
    return text;
  }
  return async ({ source, viewer, prompt }) => {
    assert(
      source.seller === sellerKey &&
        hex.test(viewer) &&
        prompt.trim() &&
        Buffer.byteLength(prompt) <= 400,
    );
    const { thread, event } = source;
    if (thread !== undefined) assert(hex.test(thread) && hex.test(event));
    const scope = JSON.stringify([
      source.relay,
      source.channel,
      sellerKey,
      viewer,
      thread ?? null,
    ]);
    const previous = sessions.get(scope);
    assert(previous === undefined || (previous && hex.test(previous.id) &&
      Number.isSafeInteger(previous.turn) && previous.turn >= 1 && previous.turn < maxTurns));
    // Never turn an unknown follow-up into an offer, or a root into a reply.
    if (thread !== undefined) assert.equal(thread === event, previous === undefined);
    sessions.set(scope, null);
    assert((await screen(prompt)) === true);
    const deadline = Math.min(until, now() + 420);
    assert(deadline > now() + 30);
    const n = previous ? previous.turn + 1 : 1;
    let id = previous?.id;
    if (n === 1) {
      const r = await call("post_job", {
        seller_pubkey: sellerKey,
        amount_sats: 0,
        max_sats: 0,
        max_session_sats: 0,
        payment: "none",
        visibility: "private",
        accepts_delivery: ["inline"],
        output_category: "text",
        output: "A short plain text answer.",
        task: prompt,
        deadline_unix: deadline,
      });
      id = r.job_id ?? r.preparation_id;
    } else {
      const r = await call("reply", {
        job_id: id,
        text: prompt,
        deadline_secs: deadline - now(),
        max_session_sats: 0,
      });
      assert(r.ok && r.turn === n);
    }
    while (now() < deadline) {
      assert(
        typeof id === "string" && /^(preparation:)?[0-9a-f]{64}$/.test(id),
      );
      let j;
      try {
        j = await call("get_job", { job_id: id });
      } catch (error) {
        if (
          !/private result content is pending|deadline exceeded/i.test(
            error.message,
          )
        )
          throw error;
        await sleep(2500);
        continue;
      }
      if (id.startsWith("preparation:")) {
        if (j.status === "posted" && hex.test(j.job_id)) id = j.job_id;
        else assert.equal(j.status, "preparing");
      } else {
        assert(
          !j.seller_failure &&
            j.session?.status !== "failed" &&
            j.settlement?.state !== "failed",
        );
        if (j.settlement?.state === "settled" && j.settlement.turn === n) {
          const text = await answer(j, id, n);
          if (n < maxTurns) sessions.set(scope, { id, turn: n });
          return text;
        }
      }
      await sleep(2500);
    }
    throw Error("Settlement timeout");
  };
}
