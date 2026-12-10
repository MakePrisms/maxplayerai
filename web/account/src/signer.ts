/**
 * Who signs: a key held by this page, or a NIP-07 extension (spec §3.1). The rest of the page
 * only sees `Signer`, so it never needs to know which one it has.
 */
import { finalizeEvent, getPublicKey, verifyEvent, type EventTemplate, type VerifiedEvent } from "nostr-tools/pure";
import type { WindowNostr } from "nostr-tools/nip07";

export interface Signer {
  readonly kind: "local" | "extension";
  readonly pubkey: string;
  sign(template: EventTemplate): Promise<VerifiedEvent>;
}

export function localSigner(secretKey: Uint8Array): Signer {
  const pubkey = getPublicKey(secretKey);
  return {
    kind: "local",
    pubkey,
    async sign(template) {
      return finalizeEvent(template, secretKey);
    },
  };
}

export class ExtensionError extends Error {}

/**
 * An extension's answer is checked before it is used: the right key, the event we asked for and a
 * valid signature. A locked or removed extension throws ExtensionError; the page never falls back
 * to making a key of its own (spec §8).
 */
export function extensionSigner(nostr: WindowNostr, pubkey: string): Signer {
  return {
    kind: "extension",
    pubkey,
    async sign(template) {
      let signed: VerifiedEvent;
      try {
        signed = await nostr.signEvent({ ...template, tags: template.tags.map((t) => [...t]) });
      } catch (e) {
        throw new ExtensionError(`Your Nostr extension did not sign (${e instanceof Error ? e.message : String(e)}). Unlock it and allow this site, then try again.`);
      }
      const fresh = {
        id: signed?.id, pubkey: signed?.pubkey, created_at: signed?.created_at, kind: signed?.kind,
        tags: signed?.tags, content: signed?.content, sig: signed?.sig,
      } as VerifiedEvent;
      if (fresh.pubkey !== pubkey) throw new ExtensionError("Your Nostr extension signed with a different key than the one this page uses. Switch it back, or sign out here and start again.");
      if (fresh.kind !== template.kind || fresh.content !== template.content || JSON.stringify(fresh.tags) !== JSON.stringify(template.tags) || !verifyEvent(fresh)) {
        throw new ExtensionError("Your Nostr extension returned an event that does not match the request.");
      }
      return fresh;
    },
  };
}

export async function extensionPubkey(nostr: WindowNostr): Promise<string> {
  let pk: string;
  try {
    pk = await nostr.getPublicKey();
  } catch (e) {
    throw new ExtensionError(`Your Nostr extension did not share its key (${e instanceof Error ? e.message : String(e)}). Unlock it and allow this site.`);
  }
  if (typeof pk !== "string" || !/^[0-9a-f]{64}$/.test(pk)) throw new ExtensionError("Your Nostr extension returned a key this page cannot read.");
  return pk;
}
