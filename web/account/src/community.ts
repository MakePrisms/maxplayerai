import type { Event } from "nostr-tools/pure";
import { HEARTBEAT_KIND } from "./expert.ts";

// The marketplace's LIVE_WITHIN_SECONDS (web/app/src/market/participants.ts).
export const LIVE_SECONDS = 750;
export const SELLER = "maxplayer-seller";

/** Only the latest signed announcement for each seller counts, including a change to paid. */
export class Community {
  private latest = new Map<string, { at: number; id: string; free: boolean }>();

  update(event: Event, now: number): void {
    const { kind, pubkey, created_at: at, id, tags } = event;
    if (kind !== HEARTBEAT_KIND || !Number.isSafeInteger(at) || at > now + 60 || at < now - LIVE_SECONDS) return;
    if (tags.find(t => t[0] === "d")?.[1] !== SELLER) return;
    const prev = this.latest.get(pubkey);
    if (prev && (prev.at > at || (prev.at === at && prev.id <= id))) return;
    // Never infer free from a zero rate alone, or accept ambiguous terms.
    const exact = (key: string, value: string) => {
      const rows = tags.filter(t => t[0] === key);
      return rows.length === 1 && rows[0]!.length === 2 && rows[0]![1] === value;
    };
    const free = exact("rate", "0") && exact("takes_payment", "none")
      && exact("accepting", "y") && exact("admits_targeted", "open");
    this.latest.set(pubkey, { at, id, free });
  }

  available(key: string, now: number): boolean {
    const beat = this.latest.get(key);
    return !!beat?.free && beat.at >= now - LIVE_SECONDS;
  }

  nextExpiry(now: number): number | null {
    let next: number | null = null;
    for (const beat of this.latest.values()) {
      const expiry = beat.at + LIVE_SECONDS + 1;
      if (beat.free && expiry > now && (next === null || expiry < next)) next = expiry;
    }
    return next;
  }

  keys(now: number): string[] {
    for (const [key, beat] of this.latest) if (beat.at < now - LIVE_SECONDS) this.latest.delete(key);
    return [...this.latest.keys()].filter(key => this.available(key, now)).sort();
  }
}
