import { test } from "node:test";
import assert from "node:assert/strict";
import { waitForMembership, type WaitDeps } from "../src/wait.ts";
import type { RelayMember } from "../src/api.ts";

function deps(statuses: Array<RelayMember | "error">, signIns: boolean[] = []): WaitDeps & { polls: number; slept: number[] } {
  let t = 0;
  const d = {
    polls: 0,
    slept: [] as number[],
    status: async () => {
      d.polls++;
      const s = statuses.length > 1 ? statuses.shift()! : statuses[0]!;
      if (s === "error") throw new Error("down");
      return s;
    },
    trySignIn: async () => (signIns.length > 1 ? signIns.shift()! : signIns[0] ?? false),
    sleep: async (ms: number) => {
      d.slept.push(ms);
      t += ms;
    },
    now: () => t,
  };
  return d;
}

test("pending keeps waiting with backoff until the 60 s limit, then reports pending", async () => {
  const d = deps(["pending"]);
  assert.deepEqual(await waitForMembership(d), { state: "pending" });
  assert.equal(d.slept[0], 1000);
  assert.ok(d.slept.every((ms, i) => i === 0 || ms >= d.slept[i - 1]!), "never polls faster");
  assert.ok(d.slept.reduce((a, b) => a + b, 0) <= 60_000);
  assert.ok(d.polls >= 5);
});

test("unknown with sign-in still refused is the stuck state", async () => {
  assert.deepEqual(await waitForMembership(deps(["unknown"])), { state: "stuck" });
});

test("an accepted sign-in ends the wait whatever the status says", async () => {
  const d = deps(["unknown"], [false, false, true]);
  assert.deepEqual(await waitForMembership(d), { state: "added", signedIn: true });
  assert.equal(d.polls, 3);
});

test("status added ends the wait too; a status error does not end it", async () => {
  assert.deepEqual(await waitForMembership(deps(["error", "pending", "added"])), { state: "added", signedIn: false });
});
