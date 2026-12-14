/**
 * The signup service (crates/maxplayer-registration), over the routes the page uses. Every
 * call is signed with NIP-98 for `<REGISTRATION_URL><path>` exactly; the service's CORS layer only
 * lets the browser read the answers. Errors are `{"error", "message"}` and the page shows
 * `message` as it is: it never contains an email address (reg/api.rs).
 */
import { ApiError, signedCall, type FetchLike } from "./signed-call.ts";
import type { Signer } from "./signer.ts";

export { ApiError, type FetchLike };

export const PATH_LINK_REQUEST = "/account/link/request";
export const PATH_LINK_CONFIRM = "/account/link/confirm";
export const PATH_STATUS = "/account/status";
export const PATH_TEAM_JOIN = "/account/team/join";

export type RelayMember = "added" | "pending" | "unknown";

export type Status =
  | { registered: false }
  | { registered: true; label: string; email: string; relay_member: RelayMember; terms_version?: string; privacy_version?: string };

export interface LinkRequestBody {
  email: string;
  label: string;
  terms_version: string;
  privacy_version: string;
}

export interface CodeSent { status: "code_sent"; expires_in_secs?: number; max_attempts?: number }
export interface Linked { status: "linked"; label: string; relay_member: RelayMember; first_link?: boolean }
export interface Joined { status: "joined"; channel: string }

export class Registration {
  constructor(
    private readonly base: string,
    private readonly signer: Signer,
    private readonly fetchImpl: FetchLike = (i, r) => fetch(i, r),
  ) {}

  private call<T>(path: string, method: "GET" | "POST", body?: unknown): Promise<T> {
    return signedCall<T>(this.base, this.signer, this.fetchImpl, path, method, body);
  }

  status(): Promise<Status> {
    return this.call<Status>(PATH_STATUS, "GET");
  }

  linkRequest(body: LinkRequestBody): Promise<CodeSent> {
    return this.call<CodeSent>(PATH_LINK_REQUEST, "POST", body);
  }

  /** The person typed the code, so `entered_by` is "human" (spec §4 step 3). */
  linkConfirm(code: string, invited = false): Promise<Linked> {
    return this.call<Linked>(PATH_LINK_CONFIRM, "POST", { code, entered_by: "human", web_signup: invited ? "invite" : "direct" });
  }

  teamJoin(token: string): Promise<Joined> {
    return this.call<Joined>(PATH_TEAM_JOIN, "POST", { token });
  }
}

/** One line for the person: the service's own text, plus the wait when it gave one. */
export function errorText(e: unknown): string {
  if (e instanceof ApiError) {
    let text = e.message;
    if (e.retryAfterSecs !== null && e.retryAfterSecs > 0) text += ` Try again in ${waitText(e.retryAfterSecs)}.`;
    if (e.attemptsLeft !== null) text += ` ${e.attemptsLeft} ${e.attemptsLeft === 1 ? "try" : "tries"} left.`;
    return text;
  }
  return e instanceof Error ? e.message : String(e);
}

function waitText(secs: number): string {
  if (secs < 90) return `${secs} seconds`;
  const min = Math.ceil(secs / 60);
  return min < 90 ? `${min} minutes` : `${Math.ceil(min / 60)} hours`;
}
