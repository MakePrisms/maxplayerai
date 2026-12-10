/**
 * Origins this page talks to. The build sets them (scripts/build.mjs, from RELAY_URL,
 * REGISTRATION_URL and LEGAL_VERSIONS_URL); tests and an unbundled import get production.
 * vercel.json's connect-src must allow exactly these (test/static.test.mjs).
 */
declare const CONFIG_RELAY_URL: string | undefined;
declare const CONFIG_REGISTRATION_URL: string | undefined;
declare const CONFIG_LEGAL_VERSIONS_URL: string | undefined;

export const RELAY_URL: string = typeof CONFIG_RELAY_URL === "string" ? CONFIG_RELAY_URL : "wss://relay.maxplayer.ai";
/** The signup service's public origin. NIP-98 `u` tags are this plus the path, exactly. */
export const REGISTRATION_URL: string =
  typeof CONFIG_REGISTRATION_URL === "string" ? CONFIG_REGISTRATION_URL : "https://relay.maxplayer.ai";
/** The same file the service reads its accepted versions from (reg/legal.rs). */
export const LEGAL_VERSIONS_URL: string =
  typeof CONFIG_LEGAL_VERSIONS_URL === "string" ? CONFIG_LEGAL_VERSIONS_URL : "https://www.maxplayer.ai/legal/versions.json";
export const SITE_ORIGIN = "https://www.maxplayer.ai";
/** Buzz adds the community without an invite code; the linked key is already a member. */
export function buzzConnectUrl(relay: string = RELAY_URL): string {
  return `buzz://connect?relay=${encodeURIComponent(relay)}`;
}
export const SUPPORT_EMAIL = "support@maxplayer.ai";
