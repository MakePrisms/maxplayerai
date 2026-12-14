/**
 * Invite links (spec §5.5): https://account.maxplayer.ai/#join=<token>. The token is in the
 * fragment so it never reaches a server log, and the page removes it from the address bar before
 * anything else runs (app.ts calls takeJoinToken first, before any network call).
 *
 * Keep this file free of imports: web/app/test/join-link.test.ts imports it to check that every
 * token the www invite page links here is one this page accepts, and web/app has none of this
 * package's dependencies.
 */
export interface LocationLike { hash: string; pathname: string; search: string }
export interface HistoryLike { replaceState(data: unknown, unused: string, url?: string | null): void }

// Tokens the service issues are URL-safe (reg/validate.rs); anything else is not ours.
const TOKEN = /^[A-Za-z0-9_-]{16,128}$/;

export type JoinFragment = { token: string } | { invalid: true } | null;

export function takeJoinToken(loc: LocationLike, hist: HistoryLike): JoinFragment {
  const hash = loc.hash.startsWith("#") ? loc.hash.slice(1) : loc.hash;
  if (!hash.startsWith("join=")) return null;
  hist.replaceState(null, "", loc.pathname + loc.search);
  let token = hash.slice("join=".length);
  try {
    token = decodeURIComponent(token);
  } catch {
    return { invalid: true };
  }
  token = token.trim();
  return TOKEN.test(token) ? { token } : { invalid: true };
}

/** The pending token survives a reload during signup, but only in this tab. */
export const PENDING_JOIN_KEY = "maxplayer-account.pending-join";

/** An expired or incomplete invite should not fall through to team creation in this tab. */
export const SKIP_STARTER_KEY = "maxplayer-account.invite-key";
