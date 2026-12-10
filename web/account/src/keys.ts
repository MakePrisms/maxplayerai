/**
 * Keys in the page (spec §3). Decoding, the checksum check and deriving the npub all run here;
 * nothing in this file talks to a network.
 */
import { generateSecretKey, getPublicKey } from "nostr-tools/pure";
import * as nip19 from "nostr-tools/nip19";

export type KeyParse =
  | { ok: true; secretKey: Uint8Array; pubkey: string; npub: string }
  | { ok: false; error: string };

export const NCRYPTSEC_REFUSED = "This is a password-protected backup. Paste the plain nsec.";
export const NOT_AN_NSEC = "That is not a valid nsec. It starts with nsec1 and is 63 characters long.";
export const NPUB_NOT_NSEC = "That is a public key (npub). Paste the secret key, which starts with nsec1.";
/** Buzz's rule for a key file: small, first non-blank line is the key. */
export const KEY_FILE_MAX_BYTES = 1024;
export const KEY_FILE_TOO_BIG = "That file is too big to be a key file. Choose the small .txt file that starts with nsec1.";

export function createKey(): Uint8Array {
  return generateSecretKey();
}

export function parseNsec(raw: string): KeyParse {
  const text = raw.trim();
  const lower = text.toLowerCase();
  if (lower.startsWith("ncryptsec1")) return { ok: false, error: NCRYPTSEC_REFUSED };
  if (lower.startsWith("npub1")) return { ok: false, error: NPUB_NOT_NSEC };
  if (!lower.startsWith("nsec1")) return { ok: false, error: NOT_AN_NSEC };
  let decoded: ReturnType<typeof nip19.decode>;
  try {
    decoded = nip19.decode(lower);
  } catch {
    // A bad checksum, a wrong length or a stray character.
    return { ok: false, error: NOT_AN_NSEC };
  }
  if (decoded.type !== "nsec" || decoded.data.length !== 32) return { ok: false, error: NOT_AN_NSEC };
  let pubkey: string;
  try {
    pubkey = getPublicKey(decoded.data);
  } catch {
    // Zero or ≥ the curve order: not a usable secret key.
    return { ok: false, error: NOT_AN_NSEC };
  }
  return { ok: true, secretKey: decoded.data, pubkey, npub: nip19.npubEncode(pubkey) };
}

/** A key file: under 1 KiB, and its first non-blank line is the key (spec §3.1, Buzz's rule). */
export function parseKeyFile(bytes: Uint8Array): KeyParse {
  if (bytes.length >= KEY_FILE_MAX_BYTES) return { ok: false, error: KEY_FILE_TOO_BIG };
  let text: string;
  try {
    text = new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } catch {
    return { ok: false, error: NOT_AN_NSEC };
  }
  const first = text.split(/\r?\n/).find((line) => line.trim() !== "");
  return parseNsec(first ?? "");
}

export function nsecOf(secretKey: Uint8Array): string {
  return nip19.nsecEncode(secretKey);
}

export function npubOf(pubkeyHex: string): string {
  return nip19.npubEncode(pubkeyHex);
}

/** The 8 characters after `npub1`, used in the key file's name. */
export function npub8(pubkeyHex: string): string {
  return npubOf(pubkeyHex).slice(5, 13);
}

export function keyFileName(pubkeyHex: string): string {
  return `maxplayer-key-${npub8(pubkeyHex)}.txt`;
}

/** First line is the nsec, so Buzz ("Use an existing key" → choose file) imports it as is. */
export function keyFileText(secretKey: Uint8Array): string {
  return (
    nsecOf(secretKey) +
    "\n\nThis is your Maxplayer key (a Nostr secret key). Anyone who has it can post as you.\n" +
    "Keep this file private. Never paste it into a chat or send it to anyone.\n"
  );
}
