/**
 * The signup service (crates/maxplayer-registration), over the routes the page uses. Every
 * call is signed with NIP-98 for `<REGISTRATION_URL><path>` exactly; the service's CORS layer only
 * lets the browser read the answers. Errors are `{"error", "message"}` and the page shows
 * `message` as it is: it never contains an email address (reg/api.rs).
 */
import { authorizationHeader } from "./nip98.ts";
import type { Signer } from "./signer.ts";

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

export class ApiError extends Error {
  constructor(
    readonly status: number,
    readonly code: string,
    message: string,
    readonly retryAfterSecs: number | null = null,
    readonly attemptsLeft: number | null = null,
  ) {
    super(message);
  }
}

export type FetchLike = (input: string, init: RequestInit) => Promise<Response>;

export class Registration {
  constructor(
    private readonly base: string,
    private readonly signer: Signer,
    private readonly fetchImpl: FetchLike = (i, r) => fetch(i, r),
  ) {}

  private async call<T>(path: string, method: "GET" | "POST", body?: unknown): Promise<T> {
    const url = this.base.replace(/\/+$/, "") + path;
    const bytes = body === undefined ? null : new TextEncoder().encode(JSON.stringify(body));
    const headers: Record<string, string> = { authorization: await authorizationHeader(this.signer, url, method, bytes) };
    if (bytes) headers["content-type"] = "application/json";
    let res: Response;
    try {
      res = await this.fetchImpl(url, {
        method,
        headers,
        body: bytes ?? undefined,
        mode: "cors",
        credentials: "omit",
        cache: "no-store",
        referrerPolicy: "no-referrer",
      });
    } catch {
      throw new ApiError(0, "network", "Could not reach the Maxplayer signup service. Check your connection and try again.");
    }
    let json: any = null;
    try {
      json = await res.json();
    } catch {
      /* not JSON: handled below */
    }
    if (!res.ok) {
      const code = typeof json?.error === "string" ? json.error : "http_" + res.status;
      const message = typeof json?.message === "string" ? json.message : `The signup service answered ${res.status}.`;
      const retry = typeof json?.retry_after_secs === "number" ? json.retry_after_secs : null;
      const left = typeof json?.attempts_left === "number" ? json.attempts_left : null;
      throw new ApiError(res.status, code, message, retry, left);
    }
    if (json === null || typeof json !== "object") throw new ApiError(res.status, "bad_answer", "The signup service sent an answer this page cannot read.");
    return json as T;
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

  starter(created: boolean): Promise<{channel: string | null; label: string}> {
    return this.call("/account/team/starter", "POST", { created });
  }

  invite(channel: string): Promise<{channel: string; link: string; expires_at: string}> {
    return this.call("/account/team/invite", "POST", { channel });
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
