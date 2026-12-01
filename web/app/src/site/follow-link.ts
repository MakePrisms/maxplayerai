/**
 * The open-channel follow page (/follow/<uuid>/<owner> in a browser): the link the person hands to
 * their agent, read from the address. Kept apart from src/follow.ts so the tests can run it without a page.
 */
import { decodeNpub, npubEncode } from "../trade/nip19.js";

// Canonical lowercase UUID + 64-char lowercase hex public key or npub1…
const PATH = /^\/follow\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\/([0-9a-f]{64}|npub1[023456789acdefghjklmnpqrstuvwxyz]{58})\/?$/;

/** The full follow link for a /follow/<uuid>/<owner> path, or null for any other path. */
export function followLink(origin: string, pathname: string): string | null {
  const m = PATH.exec(pathname);
  return m ? `${origin}/follow/${m[1]}/${m[2]}` : null;
}

/** The publisher's canonical npub for a /follow/<uuid>/<owner> path, or null if invalid. */
export function followOwnerNpub(pathname: string): string | null {
  const m = PATH.exec(pathname);
  if (!m) return null;
  const owner = m[2];
  if (owner.startsWith("npub1")) {
    const hex = decodeNpub(owner);
    return hex ? npubEncode(hex) : null;
  }
  try {
    return npubEncode(owner);
  } catch {
    return null;
  }
}

/** The line the person copies for their agent. */
export function followAgentLine(link: string): string {
  return `Read ${link} and follow this Wave for me`;
}
