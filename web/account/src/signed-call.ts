/**
 * One NIP-98 signed call to the signup service (crates/maxplayer-registration), signed for
 * `<base><path>` exactly. Errors are `{"error", "message"}`; the page shows `message` as it is.
 * Shared by the account page (api.ts) and the chat page (team-api.ts) so the chat bundle never
 * carries the signup routes.
 */
import { authorizationHeader } from "./nip98.ts";
import type { Signer } from "./signer.ts";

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

export async function signedCall<T>(base: string, signer: Signer, fetchImpl: FetchLike,
                                    path: string, method: "GET" | "POST", body?: unknown): Promise<T> {
  const url = base.replace(/\/+$/, "") + path;
  const bytes = body === undefined ? null : new TextEncoder().encode(JSON.stringify(body));
  const headers: Record<string, string> = { authorization: await authorizationHeader(signer, url, method, bytes) };
  if (bytes) headers["content-type"] = "application/json";
  let res: Response;
  try {
    res = await fetchImpl(url, {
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
    const message = typeof json?.message === "string" ? json.message : "The signup service answered " + res.status + ".";
    const retry = typeof json?.retry_after_secs === "number" ? json.retry_after_secs : null;
    const left = typeof json?.attempts_left === "number" ? json.attempts_left : null;
    throw new ApiError(res.status, code, message, retry, left);
  }
  if (json === null || typeof json !== "object") throw new ApiError(res.status, "bad_answer", "The signup service sent an answer this page cannot read.");
  return json as T;
}
