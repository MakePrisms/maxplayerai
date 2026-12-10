/**
 * Origins this page talks to. The build sets them (scripts/build.mjs, from RELAY_URL,
 * REGISTRATION_URL and LEGAL_VERSIONS_URL); tests and an unbundled import get production.
 * vercel.json's connect-src must allow exactly these (test/static.test.mjs).
 */
declare const CONFIG_RELAY_URL: string | undefined;
declare const CONFIG_REGISTRATION_URL: string | undefined;
declare const CONFIG_LEGAL_VERSIONS_URL: string | undefined;
declare const CONFIG_INVITE_PUBKEY: string | undefined;

export const RELAY_URL: string = typeof CONFIG_RELAY_URL === "string" ? CONFIG_RELAY_URL : "wss://relay.maxplayer.ai";
/** The signup service's public origin. NIP-98 `u` tags are this plus the path, exactly. */
export const REGISTRATION_URL: string =
  typeof CONFIG_REGISTRATION_URL === "string" ? CONFIG_REGISTRATION_URL : "https://relay.maxplayer.ai";
/** The same file the service reads its accepted versions from (reg/legal.rs). */
export const LEGAL_VERSIONS_URL: string =
  typeof CONFIG_LEGAL_VERSIONS_URL === "string" ? CONFIG_LEGAL_VERSIONS_URL : "https://www.maxplayer.ai/legal/versions.json";
export const SITE_ORIGIN = "https://www.maxplayer.ai";
/**
 * A test deployment's own team invite key (INVITE_PUBKEY at build time, refused with the production
 * relay, as maxplayer team refuses MAXPLAYER_TEAM_INVITE_PUBKEY). Null: maxplayer-team's INVITE_PUBKEY.
 */
export const INVITE_PUBKEY_OVERRIDE: string | null = typeof CONFIG_INVITE_PUBKEY === "string" && CONFIG_INVITE_PUBKEY ? CONFIG_INVITE_PUBKEY : null;
/** Buzz adds the community without an invite code; the linked key is already a member. */
export function buzzConnectUrl(relay: string = RELAY_URL): string {
  return `buzz://connect?relay=${encodeURIComponent(relay)}`;
}
export const SUPPORT_EMAIL = "support@maxplayer.ai";
/** Set once the §3.4 explainer was shown; until then neither page links straight to Buzz. */
export const BUZZ_EXPLAINER_SEEN = "maxplayer-account.buzz-explainer-seen";
export const BUZZ_DOWNLOAD_URL = "https://buzz.xyz/";
/**
 * /chat sends a person without a usable key to / and sets this (this tab only), so the account
 * page comes back to /chat once the key is linked. A path on this origin, never a URL.
 */
export const RETURN_KEY = "maxplayer-account.return";
export const CHAT_PATH = "/chat";
