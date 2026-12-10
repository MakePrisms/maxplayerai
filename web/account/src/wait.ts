/**
 * After the code is confirmed, the service adds the key to the relay (a NIP-43 add). The page waits
 * for that (spec §4 step 4): it polls /account/status every second, backing off, for up to 60 s,
 * and tries the relay sign-in alongside it. The relay decides membership, so an accepted sign-in
 * ends the wait whatever the status says.
 */
import type { RelayMember } from "./api.ts";

export type WaitOutcome =
  | { state: "added"; signedIn: boolean }
  /** Still `pending` at the deadline: say so and keep trying in the background. */
  | { state: "pending" }
  /** `unknown` and the relay still refuses: waiting will not fix it. */
  | { state: "stuck" };

export interface WaitDeps {
  status(): Promise<RelayMember | "error">;
  trySignIn(): Promise<boolean>;
  sleep(ms: number): Promise<void>;
  now(): number;
}

export const WAIT_LIMIT_MS = 60_000;

export function nextDelay(prev: number): number {
  return prev === 0 ? 1000 : Math.min(prev * 2, 8000);
}

export async function waitForMembership(deps: WaitDeps, limitMs = WAIT_LIMIT_MS): Promise<WaitOutcome> {
  const start = deps.now();
  let delay = 0;
  let last: RelayMember | "error" = "pending";
  for (;;) {
    const [st, signedIn] = await Promise.all([deps.status().catch(() => "error" as const), deps.trySignIn().catch(() => false)]);
    last = st === "error" ? last : st;
    if (signedIn) return { state: "added", signedIn: true };
    if (st === "added") {
      // The service has the add on record and the relay may lag by a moment. The caller retries
      // the sign-in for the name; the Open panel works without a relay session.
      return { state: "added", signedIn: false };
    }
    delay = nextDelay(delay);
    if (deps.now() - start + delay > limitMs) break;
    await deps.sleep(delay);
  }
  return last === "unknown" ? { state: "stuck" } : { state: "pending" };
}
