/**
 * The team rules of the chat page (spec §5.2), the same as maxplayer-team's: which teams the key is
 * in, their names, member lists and members' names, and which messages are shown. Pure functions
 * over signed events; testdata/web-rules/team.json and text.json pin them to the CLI
 * (crates/maxplayer-team/tests/web_rules.rs).
 */
import { verifyEvent, type Event } from "nostr-tools/pure";
import { normalizeLabel, normalizeTeamName } from "./label.ts";

/** The service-wide team invite key (maxplayer-team INVITE_PUBKEY). It only adds members; its messages are never shown. */
export const INVITE_PUBKEY = "632471e931d6d82aa4c0db89f7d97817ff020fe46d48cd30c93495b5d67b870c";

export const MESSAGE_KIND = 9;
export const CHANNEL_METADATA_KIND = 39000;
export const MEMBER_LIST_KIND = 39002;
export const MEMBER_ADDED_NOTICE_KIND = 44100;
export const MEMBER_REMOVED_NOTICE_KIND = 44101;
/** Add, remove, the creator's own create and a member's own leave (team/lib.rs MEMBER_EVENT_KINDS). */
export const MEMBER_EVENT_KINDS = [9000, 9001, 9007, 9022];
/** A team message is 1–8000 characters (validate_text). */
export const MAX_TEXT_CHARS = 8000;
const PROFILE_MAX_BYTES = 64 * 1024;

/** 1–8000 characters, counted as Rust counts them (Unicode scalar values, not UTF-16 units). */
export function validText(text: string): boolean {
  const n = [...text].length;
  return n >= 1 && n <= MAX_TEXT_CHARS;
}

export function tagValue(e: Event, name: string): string | undefined {
  return e.tags.find((t) => t[0] === name)?.[1];
}

/** True when a replaces b as the newer version of a replaceable event: later created_at, and on a tie the lower id (NIP-01). */
export function newer(a: Event, b: Event): boolean {
  return a.created_at > b.created_at || (a.created_at === b.created_at && a.id < b.id);
}

function newestOf(events: Event[]): Event | undefined {
  let best: Event | undefined;
  for (const e of events) if (!best || newer(e, best)) best = e;
  return best;
}

const verified = new WeakMap<Event, boolean>();
function checks(e: Event): boolean {
  let ok = verified.get(e);
  if (ok === undefined) {
    try {
      ok = verifyEvent({ ...e });
    } catch {
      // A malformed event (tags not an array, bad hex) throws instead of reading false.
      ok = false;
    }
    verified.set(e, ok);
  }
  return ok;
}

/** The newest event of kind for d=channel signed by the relay key, signature checked here. */
function relayAddressable(events: Event[], kind: number, relay: string, channel: string): Event | undefined {
  return newestOf(events.filter((e) => e.kind === kind && e.pubkey === relay && tagValue(e, "d") === channel && checks(e)));
}

/**
 * Each key's name from its newest kind 0: name, else display_name, only when it passes the account
 * label rule. A newest profile with no usable name clears an older one (profile_names).
 */
export function profileNames(events: Event[]): Map<string, string> {
  const newest = new Map<string, Event>();
  for (const e of events) {
    if (e.kind !== 0) continue;
    const cur = newest.get(e.pubkey);
    if (!cur || newer(e, cur)) newest.set(e.pubkey, e);
  }
  const out = new Map<string, string>();
  for (const [key, e] of newest) {
    // Rust measures the content in UTF-8 bytes.
    if (new TextEncoder().encode(e.content).length > PROFILE_MAX_BYTES) continue;
    let v: unknown;
    try {
      v = JSON.parse(e.content);
    } catch {
      continue;
    }
    if (!v || typeof v !== "object") continue;
    for (const f of ["name", "display_name"]) {
      const raw = (v as Record<string, unknown>)[f];
      const name = typeof raw === "string" ? normalizeLabel(raw) : null;
      if (name) {
        out.set(key, name);
        break;
      }
    }
  }
  return out;
}

/**
 * A team's own name from the relay's newest 39000: undefined when there is none, null when its name
 * fails the label rule (team_name).
 */
export function teamName(events: Event[], relay: string, channel: string): string | null | undefined {
  const meta = relayAddressable(events, CHANNEL_METADATA_KIND, relay, channel);
  if (!meta) return undefined;
  const name = tagValue(meta, "name");
  return name === undefined ? null : normalizeTeamName(name);
}

function plainRole(role: string): boolean {
  return role.length > 0 && role.length <= 16 && /^[a-z_]+$/.test(role);
}

/** The team's newest relay-signed 39000 (its name and its attachment setting), signature checked. */
export function teamMetadata(events: Event[], relay: string, channel: string): Event | undefined {
  return relayAddressable(events, CHANNEL_METADATA_KIND, relay, channel);
}

/** The relay's newest 39002 for the channel: [pubkey, role] in its order, one row per key (member_list). */
export function memberList(events: Event[], relay: string, channel: string): Array<[string, string]> | undefined {
  const list = relayAddressable(events, MEMBER_LIST_KIND, relay, channel);
  if (!list) return undefined;
  const seen = new Set<string>();
  const out: Array<[string, string]> = [];
  for (const t of list.tags) {
    const key = t[1];
    if (t[0] !== "p" || typeof key !== "string" || !/^[0-9a-f]{64}$/.test(key) || seen.has(key)) continue;
    seen.add(key);
    const role = t[3];
    out.push([key, typeof role === "string" && plainRole(role) ? role : "member"]);
  }
  return out;
}

/** Channels whose newest relay-signed membership notice naming me is a removal (removed_channels). */
export function removedChannels(events: Event[], relay: string, me: string): Set<string> {
  const newest = new Map<string, [number, boolean]>();
  for (const e of events) {
    let removed: boolean;
    if (e.kind === MEMBER_REMOVED_NOTICE_KIND) removed = true;
    else if (e.kind === MEMBER_ADDED_NOTICE_KIND) removed = false;
    else continue;
    if (e.pubkey !== relay || !e.tags.some((t) => t[0] === "p" && t[1] === me)) continue;
    const channel = tagValue(e, "h");
    if (channel === undefined) continue;
    const cur = newest.get(channel);
    if (!cur || e.created_at > cur[0] || (e.created_at === cur[0] && !removed)) newest.set(channel, [e.created_at, removed]);
  }
  return new Set([...newest].filter(([, [, removed]]) => removed).map(([c]) => c));
}

/** Channels the membership events name as possibly mine: 9000/9001 naming me, my own 9007/9022. */
export function candidateChannels(events: Event[], me: string): Set<string> {
  const out = new Set<string>();
  for (const e of events) {
    const namesMe = e.tags.some((t) => t[0] === "p" && t[1] === me);
    const candidate = e.kind === 9000 || e.kind === 9001 ? namesMe : e.kind === 9007 || e.kind === 9022 ? e.pubkey === me : false;
    const h = tagValue(e, "h");
    if (candidate && h !== undefined) out.add(h);
  }
  return out;
}

export interface TeamEntry {
  channel: string;
  /** The team's own name, or null when it has none that passes the label rule. */
  name: string | null;
  members: Array<[string, string]>;
}

/**
 * The teams the key is in (spec §5.2): a candidate is listed only when the relay's newest 39000 is
 * a private channel and its newest 39002 lists me. Sorted by channel.
 */
export function teamList(events: Event[], relay: string, me: string): TeamEntry[] {
  const out: TeamEntry[] = [];
  for (const channel of [...candidateChannels(events, me)].sort()) {
    const meta = relayAddressable(events, CHANNEL_METADATA_KIND, relay, channel);
    if (!meta || !meta.tags.some((t) => t.length === 1 && t[0] === "private")) continue;
    const members = memberList(events, relay, channel);
    if (!members?.some(([pk]) => pk === me)) continue;
    out.push({ channel, name: teamName(events, relay, channel) ?? null, members });
  }
  return out;
}

/**
 * A message shown in a team: kind 9 whose h tag names the team, not from the invite key. The
 * signature was checked when it arrived (relay.ts).
 */
export function isTeamMessage(e: Event, channel: string, inviteKey: string = INVITE_PUBKEY): boolean {
  return e.kind === MESSAGE_KIND && e.tags.some((t) => t[0] === "h" && t[1] === channel) && e.pubkey !== inviteKey && e.pubkey !== INVITE_PUBKEY;
}

/**
 * The kind 9 `maxplayer team send` makes: exactly one h tag and the text, then one `imeta` per
 * attached file (docs/specs/web-chat-attachments.md §4.3 step 6).
 */
export function messageTemplate(channel: string, text: string, createdAt: number, imeta: string[][] = []) {
  return { kind: MESSAGE_KIND, created_at: createdAt, tags: [["h", channel], ...imeta], content: text };
}

/** Leave: a 9001 on myself, as Buzz and `team leave` send it. */
export function leaveTemplate(channel: string, me: string, createdAt: number) {
  return { kind: 9001, created_at: createdAt, tags: [["h", channel], ["p", me]], content: "" };
}
