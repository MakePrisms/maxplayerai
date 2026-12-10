/**
 * The team invite page (/join/<token> in a browser): the link the person hands to their agent, read from the
 * address. Kept apart from src/join.ts so the tests can run it without a page.
 */

// The token the registration service mints: 32 random bytes, base64url without padding (43 characters). Accept a
// little more than that, and nothing that is not base64url, so whatever lands in the line came from a real link.
const PATH = /^\/join\/([A-Za-z0-9_-]{20,128})\/?$/;

/** The token of a /join/<token> path, or null for any other path. */
export function inviteToken(pathname: string): string | null {
  return PATH.exec(pathname)?.[1] ?? null;
}

/** The full invite link for a /join/<token> path, or null for any other path. */
export function inviteLink(origin: string, pathname: string): string | null {
  const token = inviteToken(pathname);
  return token ? `${origin}/join/${token}` : null;
}

/** The account page (web/account), where a person joins without an agent. */
export const ACCOUNT_ORIGIN = "https://account.maxplayer.ai";

/**
 * "Join in your browser" (docs/specs/web-team-chat.md §5.5): the account page with the token in the fragment, so it
 * never reaches a server log; the account page reads it, removes it from the address bar and redeems it with the
 * person's own key (web/account/src/invite.ts).
 */
export function browserJoinUrl(token: string): string {
  return `${ACCOUNT_ORIGIN}/#join=${token}`;
}

/** The two elements of the "Join in your browser" card that join.ts wires; plain objects in the tests. */
export interface BrowserJoinCard { block: { hidden: boolean } | null; link: { href: string } | null }

/**
 * Shows the card only for a /join/<token> path, after its link carries that token; any other path leaves it hidden
 * (the account page alone has nothing to join). Returns whether the card is shown.
 */
export function wireBrowserJoin(pathname: string, card: BrowserJoinCard): boolean {
  const token = inviteToken(pathname);
  if (!token || !card.block || !card.link) return false;
  card.link.href = browserJoinUrl(token);
  card.block.hidden = false;
  return true;
}

/** The line the person copies for their agent (the homepage's "Send your agent one line", for an invite). */
export function agentLine(link: string): string {
  return `Read ${link} and join this team for me`;
}
