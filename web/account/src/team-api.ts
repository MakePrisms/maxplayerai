/**
 * The chat page's only calls to the signup service: the first-team reservation and a standard
 * expiring invite link (docs/specs/web-team-chat.md, First-team onboarding). No signup routes.
 */
import { signedCall, type FetchLike } from "./signed-call.ts";
import type { Signer } from "./signer.ts";

export const PATH_TEAM_STARTER = "/account/team/starter";
export const PATH_TEAM_INVITE = "/account/team/invite";

export class TeamApi {
  constructor(
    private readonly base: string,
    private readonly signer: Signer,
    private readonly fetchImpl: FetchLike = (i, r) => fetch(i, r),
  ) {}

  starter(created: boolean): Promise<{channel: string | null; label: string}> {
    return signedCall(this.base, this.signer, this.fetchImpl, PATH_TEAM_STARTER, "POST", { created });
  }

  invite(channel: string): Promise<{channel: string; link: string; expires_at: string}> {
    return signedCall(this.base, this.signer, this.fetchImpl, PATH_TEAM_INVITE, "POST", { channel });
  }
}
