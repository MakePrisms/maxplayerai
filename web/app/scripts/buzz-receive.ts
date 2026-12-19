// Receiver-side reference for the pilot, not bundled into the site. An
// anonymous request is NOT authorization to sign in, grant consent or join.
import { getEventHash, getPublicKey, verifyEvent } from "nostr-tools/pure";
import { unwrapEvent } from "nostr-tools/nip59";
import { community } from "../src/site/buzz-invite.js";

export function receiveInvite(raw:string, sellerKey:Uint8Array, seen:Set<string>, now:number) {
  if (raw.length>16384 || !Number.isSafeInteger(now)) return null;
  try {
    const event=JSON.parse(raw);
    const recipient=getPublicKey(sellerKey);
    const addressed=(tags:unknown)=>JSON.stringify(tags)===JSON.stringify([["p",recipient]]);
    if (event.kind!==1059 || !addressed(event.tags) || !verifyEvent(event)) return null;
    const rumor=unwrapEvent(event,sellerKey);
    if (rumor.kind!==14 || !addressed(rumor.tags) || !Number.isSafeInteger(rumor.created_at)
        || rumor.created_at>now+30 || rumor.id!==getEventHash(rumor) || seen.has(rumor.id)) return null;
    const request=JSON.parse(rumor.content);
    if (request.type!=="maxplayer.buzz.invite.v1" || request.seller!==recipient || typeof request.link!=="string"
        || request.expires!==rumor.created_at+900 || request.expires<=now) return null;
    const slug=community(request.link);
    if (!slug) return null;
    seen.add(rumor.id);
    return {link:request.link as string,community:slug,expires:request.expires as number};
  } catch { return null; }
}
