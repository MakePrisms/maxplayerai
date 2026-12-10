import { test } from "node:test";
import assert from "node:assert/strict";
import { takeJoinToken } from "../src/invite.ts";

const TOKEN = "AbC-dEf_0123456789abcdefghijklmnopqrstuvwxy";

function loc(hash: string) {
  const calls: Array<string | null | undefined> = [];
  return { loc: { hash, pathname: "/", search: "" }, hist: { replaceState: (_d: unknown, _u: string, url?: string | null) => calls.push(url) }, calls };
}

test("#join=<token> is read and removed from the address bar", () => {
  const { loc: l, hist, calls } = loc("#join=" + TOKEN);
  assert.deepEqual(takeJoinToken(l, hist), { token: TOKEN });
  assert.deepEqual(calls, ["/"]);
});

test("a cut-off or garbled token is reported, and still removed", () => {
  for (const h of ["#join=", "#join=abc", "#join=" + TOKEN + "<x>", "#join=%E0%A4%A"]) {
    const { loc: l, hist, calls } = loc(h);
    assert.deepEqual(takeJoinToken(l, hist), { invalid: true }, h);
    assert.equal(calls.length, 1, h);
  }
});

test("no fragment, or another fragment, is left alone", () => {
  for (const h of ["", "#", "#settings"]) {
    const { loc: l, hist, calls } = loc(h);
    assert.equal(takeJoinToken(l, hist), null);
    assert.equal(calls.length, 0);
  }
});
