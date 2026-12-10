/**
 * NIP-98 HTTP auth, built the way the CLI builds it (`authorization` in
 * crates/maxplayer-core/src/registration.rs): kind 27235, empty content, tags in the order
 * `u`, `method`, `payload` (only with a body), `nonce`. testdata/web-rules/nip98.json pins the
 * event id for fixed inputs on both sides. nostr-tools' nip98 module adds no nonce, so it is not used.
 */
import { sha256 } from "@noble/hashes/sha2.js";
import { bytesToHex } from "@noble/hashes/utils.js";
import type { EventTemplate } from "nostr-tools/pure";
import type { Signer } from "./signer.ts";

export const HTTP_AUTH_KIND = 27235;

export function payloadHash(body: Uint8Array): string {
  return bytesToHex(sha256(body));
}

export function randomNonce(): string {
  const b = new Uint8Array(16);
  crypto.getRandomValues(b);
  return bytesToHex(b);
}

export function authTemplate(url: string, method: string, body: Uint8Array | null, createdAt: number, nonce: string): EventTemplate {
  const tags: string[][] = [["u", url], ["method", method]];
  if (body) tags.push(["payload", payloadHash(body)]);
  tags.push(["nonce", nonce]);
  return { kind: HTTP_AUTH_KIND, content: "", tags, created_at: createdAt };
}

export function base64(bytes: Uint8Array): string {
  let bin = "";
  for (const b of bytes) bin += String.fromCharCode(b);
  return btoa(bin);
}

export async function authorizationHeader(signer: Signer, url: string, method: string, body: Uint8Array | null, now = Math.floor(Date.now() / 1000)): Promise<string> {
  const event = await signer.sign(authTemplate(url, method, body, now, randomNonce()));
  return "Nostr " + base64(new TextEncoder().encode(JSON.stringify(event)));
}
