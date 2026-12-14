/**
 * The chat page's only call to the signup service: a standard
 * expiring invite link (docs/specs/web-team-chat.md, First-team onboarding). No signup routes.
 */
import { signedCall, type FetchLike } from "./signed-call.ts";
import type { Signer } from "./signer.ts";

export const PATH_TEAM_INVITE = "/account/team/invite";

export class TeamApi {
  constructor(
    private readonly base: string,
    private readonly signer: Signer,
    private readonly fetchImpl: FetchLike = (i, r) => fetch(i, r),
  ) {}

  invite(channel: string): Promise<{channel: string; link: string; expires_at: string}> {
    // Sign the actual registration URL. Only the production endpoint has a fixed
    // same-origin rewrite; never route a custom service's signed requests to production.
    const viaSite = this.base.replace(/\/+$/, "") === "https://relay.maxplayer.ai";
    const send: FetchLike = viaSite
      ? (_, init) => this.fetchImpl(PATH_TEAM_INVITE, { ...init, mode: "same-origin", redirect: "error" })
      : this.fetchImpl;
    return signedCall(this.base, this.signer, send, PATH_TEAM_INVITE, "POST", { channel });
  }
}
