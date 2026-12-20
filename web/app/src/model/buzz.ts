import { HEARTBEAT } from "./kinds.js";
import { verifyEvent, type Event } from "nostr-tools/pure";
import type { RawEvent } from "./events.js";

// Only the current addressable seat can opt in. Never search backwards for
// a positive claim: a newer beat without this tag withdraws the listing.
export function acceptsBuzz(events: readonly RawEvent[], seller: string, now: number): boolean {
  let latest: RawEvent | undefined;
  for (const e of events) {
    if (e.kind !== HEARTBEAT || e.pubkey !== seller || !Number.isSafeInteger(e.created_at)
      || !Array.isArray(e.tags) || e.tags.find(t => t?.[0] === "d")?.[1] !== "maxplayer-seller") continue;
    if (typeof e.id !== "string" || !/^[a-f0-9]{64}$/.test(e.id)) return false;
    if (!latest || e.created_at > latest.created_at
        || (e.created_at === latest.created_at && e.id < latest.id)) latest = e;
  }
  if (!latest || latest.created_at < now - 750 || latest.created_at > now + 30) return false;
  try {
    const beat = latest;
    const one = (name: string, value: string) => {
      const tags = beat.tags!.filter(t => t[0] === name);
      return tags.length === 1 && tags[0]!.length === 2 && tags[0]![1] === value;
    };
    // Reconstruct the signed fields: no inherited or cached verified flag.
    const { id, kind, pubkey, created_at, tags, content, sig } = beat;
    return one("d","maxplayer-seller") && one("v","1") && one("t","maxplayer")
      && one("accepting","y") && one("buzz","invite-v1")
      && verifyEvent({ id, kind, pubkey, created_at, tags, content, sig } as Event);
  } catch { return false; }
}
