/**
 * Private marketplace jobs, buyer side, in the browser (docs/specs/web-chat-experts.md §4): the same
 * wire the CLI buyer speaks (docs/specs/private-offers-wire-v2.md, session-jobs.md). Every byte of
 * the task, the answer and the safety review travels inside NIP-44/NIP-59 wrappers addressed to the
 * job's participants; the public events carry only ids, commitments and routing tags.
 *
 * Nothing here holds state or talks to the network: expert.ts drives a job with these helpers.
 */
import { finalizeEvent, generateSecretKey, getEventHash, verifyEvent, type Event, type EventTemplate } from "nostr-tools/pure";
import { v2 as nip44 } from "nostr-tools/nip44";
import { sha256 } from "@noble/hashes/sha2.js";
import { bytesToHex, concatBytes, hexToBytes } from "@noble/hashes/utils.js";

/** The relay's privacy service: it stores the private job copy and runs the execution-safety review. */
export const SERVICE_PUBKEY = "31b18b42bcef9842c10e518834d32da2a0f8f6f8f3758124e25cc392ada1fe5c";
export const OFFER_KIND = 3401;
export const CLAIM_KIND = 3402;
export const RESULT_KIND = 3403;
export const FEEDBACK_KIND = 3404;
export const AWARD_KIND = 3405;
export const REVIEW_KIND = 3408;
export const REVIEW_REQUEST_KIND = 3409;
export const FOLLOWUP_KIND = 3412;
export const GIFT_WRAP_KIND = 1059;
export const SEAL_KIND = 13;
export const RUMOR_KIND = 14;
/** core/review/private.rs DOMAIN. */
export const REVIEW_DOMAIN = "maxplayer-private-review-v1";
/** core review defaults: a verdict at or above 50% unsafe is refused. */
export const REJECT_AT_OR_ABOVE_PPM = 500_000;
/** The largest rumor that still seals in one NIP-59 wrapper (core MAX_SEALABLE_RUMOR, #1349). */
export const MAX_SEALABLE_RUMOR = 40_960;
/** Each turn's deadline: the seller's slot wait, review and run all count (session-jobs §4). */
export const TURN_SECS = 1200;

const enc = new TextEncoder();
const dec = new TextDecoder();
const HEX64 = /^[0-9a-f]{64}$/;

export function randomHex(bytes: number): string {
  const b = new Uint8Array(bytes);
  crypto.getRandomValues(b);
  return bytesToHex(b);
}

function b64(bytes: Uint8Array): string {
  let bin = "";
  for (const b of bytes) bin += String.fromCharCode(b);
  return btoa(bin);
}

function unb64(text: string): Uint8Array {
  const bytes = Uint8Array.from(atob(text), (c) => c.charCodeAt(0));
  if (b64(bytes) !== text) throw new Error("noncanonical base64");
  return bytes;
}

export function tag(e: Event, name: string): string | undefined {
  return e.tags.find((t) => t[0] === name)?.[1];
}

export function hasTag(e: Event, name: string, value: string): boolean {
  return e.tags.some((t) => t[0] === name && t[1] === value);
}

/** private_content commitment: sha256("maxplayer/content/v2\0" ‖ nonce ‖ u64be(len) ‖ body). */
export function commitment(nonce: string, raw: Uint8Array): string {
  const len = new Uint8Array(8);
  new DataView(len.buffer).setBigUint64(0, BigInt(raw.length));
  return bytesToHex(sha256(concatBytes(enc.encode("maxplayer/content/v2\0"), hexToBytes(nonce), len, raw)));
}

/** private_content job_hash: sha256("maxplayer/job/v2\0" ‖ offer id). */
export function jobHash(offerId: string): string {
  return bytesToHex(sha256(concatBytes(enc.encode("maxplayer/job/v2\0"), hexToBytes(offerId))));
}

export type ContentType = "task" | "follow_up" | "claim_details" | "answer";

/** One content body (maxplayer.content.v2), as the participants decrypt it. */
export interface ContentBody {
  schema: "maxplayer.content.v2";
  job_id: string;
  offer_id: string | null;
  award_id: string | null;
  message_id: string;
  type: ContentType;
  revision: number;
  supersedes: string | null;
  author: string;
  recipients: string[];
  text: string;
  attachments: unknown[];
  [k: string]: unknown;
}

/** A body sealed for the participants: the envelope JSON (sent in each wrapper) and its public tags. */
export interface Prepared {
  envelope: string;
  tags: string[][];
}

export function participants(buyer: string, seller: string, service = SERVICE_PUBKEY): string[] {
  return [...new Set([buyer, seller, service])].sort();
}

/** A buyer body: the task (turn 1) or a follow-up (turn n, bound to the offer and the award). */
export function prepare(type: "task" | "follow_up", job: string, author: string, recipients: string[], text: string,
                        ids: { offer: string; award: string } | null): Prepared {
  const messageId = randomHex(32);
  const nonce = randomHex(32);
  const body: Record<string, unknown> = {
    schema: "maxplayer.content.v2", job_id: job, offer_id: ids?.offer ?? null, award_id: ids?.award ?? null,
    message_id: messageId, type, revision: 0, supersedes: null, author, recipients, text,
  };
  if (type === "task") {
    body.requested_output = "text/plain";
    body.dispatch = {};
  }
  body.attachments = [];
  const raw = enc.encode(JSON.stringify(body));
  return {
    envelope: JSON.stringify({ schema: "maxplayer.content-envelope.v2", nonce, body_b64: b64(raw) }),
    tags: [["content-id", messageId], ["content-commitment", commitment(nonce, raw)]],
  };
}

/** An envelope read back: its body and the commitment the public event must carry. */
export function openEnvelope(envelope: string): { body: ContentBody; commitment: string } | null {
  try {
    const env = JSON.parse(envelope) as { schema?: unknown; nonce?: unknown; body_b64?: unknown };
    if (env.schema !== "maxplayer.content-envelope.v2" || typeof env.nonce !== "string" || !HEX64.test(env.nonce) || typeof env.body_b64 !== "string") return null;
    const raw = unb64(env.body_b64);
    const body = JSON.parse(dec.decode(raw)) as ContentBody;
    if (!body || body.schema !== "maxplayer.content.v2" || typeof body.text !== "string" || !Array.isArray(body.recipients)) return null;
    return { body, commitment: commitment(env.nonce, raw) };
  } catch {
    return null;
  }
}

const sameList = (a: unknown[], b: unknown[]) => a.length === b.length && a.every((x, i) => x === b[i]);

/** NIP-59: rumor (kind 14, p recipient), seal signed by me, wrapper signed by a one-time key. */
export function wrap(secretKey: Uint8Array, me: string, recipient: string, content: string, nowSecs: number): Event {
  const rumor = { kind: RUMOR_KIND, created_at: nowSecs, tags: [["p", recipient]], content, pubkey: me } as Omit<Event, "id" | "sig"> & { id?: string };
  rumor.id = getEventHash(rumor as Event);
  const rumorJson = JSON.stringify(rumor);
  if (enc.encode(rumorJson).length > MAX_SEALABLE_RUMOR) throw new TooLarge();
  const seal = finalizeEvent({
    kind: SEAL_KIND, tags: [], created_at: nowSecs - Math.floor(Math.random() * 180),
    content: nip44.encrypt(rumorJson, nip44.utils.getConversationKey(secretKey, recipient)),
  }, secretKey);
  const once = generateSecretKey();
  return finalizeEvent({
    kind: GIFT_WRAP_KIND, tags: [["p", recipient]], created_at: nowSecs,
    content: nip44.encrypt(JSON.stringify(seal), nip44.utils.getConversationKey(once, recipient)),
  }, once);
}

export class TooLarge extends Error {
  constructor() {
    super("too large for one private message");
  }
}

/**
 * A wrapper to me, opened and checked the way core private_content::transport::unwrap_message
 * checks it: one p tag naming me, a signed seal with no tags, a rumor whose id is right, whose
 * author is the seal's signer and whose only tag names me. Anything else reads as null.
 */
export function unwrap(secretKey: Uint8Array, me: string, outer: Event): { author: string; content: string } | null {
  try {
    if (outer.kind !== GIFT_WRAP_KIND || outer.tags.length !== 1 || !sameList(outer.tags[0]!, ["p", me])) return null;
    const seal = JSON.parse(nip44.decrypt(outer.content, nip44.utils.getConversationKey(secretKey, outer.pubkey))) as Event;
    if (!seal || seal.kind !== SEAL_KIND || !Array.isArray(seal.tags) || seal.tags.length !== 0 || !verifyEvent({ ...seal })) return null;
    const rumor = JSON.parse(nip44.decrypt(seal.content, nip44.utils.getConversationKey(secretKey, seal.pubkey))) as Event;
    if (!rumor || rumor.kind !== RUMOR_KIND || rumor.pubkey !== seal.pubkey || typeof rumor.content !== "string") return null;
    if (getEventHash(rumor) !== rumor.id) return null;
    if (!Array.isArray(rumor.tags) || rumor.tags.length !== 1 || !sameList(rumor.tags[0]!, ["p", me])) return null;
    return { author: seal.pubkey, content: rumor.content };
  } catch {
    return null;
  }
}

const COMMON = (job: string) => [["t", "maxplayer"], ["v", "2"], ["job", job]];

export function offerTemplate(job: string, seller: string, task: Prepared, nowSecs: number): EventTemplate {
  return {
    kind: OFFER_KIND, created_at: nowSecs, content: "", tags: [
      ...COMMON(job), ["visibility", "private"], ["discovery", "targeted"], ["output", "text"], ["amount", "0", "sat"],
      ["param", "deadline", String(nowSecs + TURN_SECS)], ["param", "payment", "none"], ["param", "accepts-delivery", "inline"],
      ["p", seller], ...task.tags,
    ],
  };
}

export function awardTemplate(job: string, offer: Event, claim: Event, me: string, nowSecs: number): EventTemplate {
  return {
    kind: AWARD_KIND, created_at: nowSecs, content: "", tags: [
      ...COMMON(job), ["status", "accepted"], ["e", offer.id, "", "root"], ["e", claim.id], ["p", me], ["p", claim.pubkey],
    ],
  };
}

export function followUpTemplate(job: string, offer: Event, previous: Event, turn: number, seller: string, body: Prepared, nowSecs: number): EventTemplate {
  return {
    kind: FOLLOWUP_KIND, created_at: nowSecs, content: "", tags: [
      ...COMMON(job), ["e", offer.id, "", "root"], ["e", previous.id, "", "reply"], ["status", "turn"], ["turn", String(turn)],
      ["param", "deadline", String(nowSecs + TURN_SECS)], ["p", seller], ...body.tags,
    ],
  };
}

export function closeTemplate(job: string, offer: Event, seller: string, nowSecs: number): EventTemplate {
  return { kind: FOLLOWUP_KIND, created_at: nowSecs, content: "", tags: [...COMMON(job), ["e", offer.id, "", "root"], ["status", "close"], ["p", seller]] };
}

/** The seller's free session claim on my offer. */
export function isSessionClaim(e: Event, offer: Event, seller: string, me: string): boolean {
  return e.kind === CLAIM_KIND && e.pubkey === seller && hasTag(e, "e", offer.id) && hasTag(e, "p", me)
    && tag(e, "job") === tag(offer, "job") && hasTag(e, "status", "processing") && hasTag(e, "payment", "none") && hasTag(e, "session", "1")
    && !!tag(e, "content-id") && !!tag(e, "content-commitment");
}

/**
 * The seller's result for a turn: free, inline, under my award, replying to the turn's follow-up
 * (none on turn 1), bound to this job's hash, with its text only in the private copy.
 */
export function isTurnResult(e: Event, offer: Event, award: Event, seller: string, me: string, followUp: Event | null): boolean {
  if (e.kind !== RESULT_KIND || e.pubkey !== seller || !hasTag(e, "e", offer.id) || !hasTag(e, "p", me)) return false;
  if (tag(e, "job") !== tag(offer, "job") || !hasTag(e, "award", award.id) || tag(e, "job-hash") !== jobHash(offer.id)) return false;
  const reply = e.tags.find((t) => t[0] === "e" && t[3] === "reply")?.[1];
  if (followUp ? reply !== followUp.id : reply !== undefined) return false;
  return !e.tags.some((t) => t[0] === "creq") && !!tag(e, "content-id") && !!tag(e, "content-commitment");
}

/** A seller refusal (3404) of my offer or of this turn's follow-up. */
export function isRefusal(e: Event, offer: Event, seller: string, followUp: Event | null): boolean {
  if (e.kind !== FEEDBACK_KIND || e.pubkey !== seller || !hasTag(e, "e", offer.id)) return false;
  if (!["refusal", "error", "cancelled"].includes(tag(e, "status") ?? "")) return false;
  const reply = e.tags.find((t) => t[0] === "e" && t[3] === "reply")?.[1];
  return followUp ? reply === followUp.id : reply === undefined || reply === offer.id;
}

/** The private copy a public event points at: same content id, same commitment, authored by its signer. */
export function bodyFor(e: Event, contents: Map<string, { body: ContentBody; envelope: string }>): { body: ContentBody; envelope: string } | null {
  const found = contents.get(tag(e, "content-commitment") ?? "");
  if (!found || found.body.message_id !== tag(e, "content-id") || found.body.author !== e.pubkey) return null;
  return found;
}

// ------------------------------------------------------------------ execution-safety review

export interface ReviewSubject {
  offer: string;
  event: string;
  kind: number;
  commit: string | null;
}

/**
 * core review::private::Request for a delivery (subject kind 3403), as RequestWire serializes it:
 * the offer, the task envelope, and the compact delivery evidence. Same fields as the CLI buyer
 * sends, so the reviewer re-authenticates the whole signed chain before scoring the answer.
 */
export function reviewRequestTemplate(offer: Event, taskEnvelope: string, claim: Event, award: Event, result: Event, answerEnvelope: string,
                                      nowSecs: number, service = SERVICE_PUBKEY): { template: EventTemplate; subject: ReviewSubject } {
  const subject: ReviewSubject = { offer: offer.id, event: result.id, kind: RESULT_KIND, commit: null };
  const content = JSON.stringify({
    subject, offer, task_envelope: taskEnvelope,
    delivery: { claim, award, result, answer_envelope: answerEnvelope },
  });
  return {
    subject,
    template: {
      kind: REVIEW_REQUEST_KIND, created_at: nowSecs, content, tags: [
        // Review events carry the gateway's PROTOCOL_VERSION "1" (core review::request_draft), not the
        // job wire's "2": the reviewer drops a request with any other value without answering.
        ["t", "maxplayer"], ["v", "1"], ["e", offer.id, "", "root"], ["e", result.id, "", "reply"], ["p", service],
        ["classifier", "execution-safety", "1"], ["request_nonce", randomHex(16)], ["visibility", "private"],
      ],
    },
  };
}

/** The domain message a review travels in (core review::private Message). */
export function reviewMessage(event: Event): string {
  return JSON.stringify({ domain: REVIEW_DOMAIN, event });
}

export type Verdict =
  | { decision: "passed"; id: string }
  | { decision: "refused"; id: string; unsafePpm: number }
  | { decision: "error"; id: string; code: string };

/**
 * A wrapped reviewer message, checked as core review::private::unwrap and Review::decision check
 * it: the review domain, the inner event signed by the wrapper's author (the service), private, a
 * 3408 about this subject, and a well-formed execution-safety result. Null for anything else.
 */
export function readVerdict(opened: { author: string; content: string }, subject: ReviewSubject, service = SERVICE_PUBKEY,
                            threshold = REJECT_AT_OR_ABOVE_PPM): Verdict | null {
  try {
    if (opened.author !== service) return null;
    const msg = JSON.parse(opened.content) as { domain?: unknown; event?: Event };
    if (!msg || msg.domain !== REVIEW_DOMAIN || !msg.event || Object.keys(msg).length !== 2) return null;
    const ev = msg.event;
    if (!verifyEvent({ ...ev }) || ev.pubkey !== service || ev.kind !== REVIEW_KIND) return null;
    if (ev.tags.filter((t) => t[0] === "visibility").length !== 1 || !hasTag(ev, "visibility", "private")) return null;
    if (!ev.tags.some((t) => t[0] === "e" && t[1] === subject.event && t[3] === "reply")) return null;
    const r = JSON.parse(ev.content) as {
      schema?: unknown; subject?: ReviewSubject; input_sha256?: unknown; status?: unknown; error_code?: unknown;
      results?: Array<{ classifier?: unknown; version?: unknown; label?: unknown; probabilities?: Record<string, unknown> }>;
    };
    const s = r.subject;
    if (r.schema !== 1 || !s || s.offer !== subject.offer || s.event !== subject.event || s.kind !== subject.kind || (s.commit ?? null) !== subject.commit) return null;
    if (typeof r.input_sha256 !== "string" || !HEX64.test(r.input_sha256) || !Array.isArray(r.results)) return null;
    if (r.status === "error" && r.results.length === 0) {
      const code = r.error_code;
      if (typeof code !== "string" || !/^[a-z_]{1,64}$/.test(code)) return null;
      return { decision: "error", id: ev.id, code };
    }
    if (r.status !== "ok" || (r.error_code !== null && r.error_code !== undefined)) return null;
    const names = r.results.map((x) => x.classifier);
    if (new Set(names).size !== names.length) return null;
    const c = r.results.find((x) => x.classifier === "execution-safety");
    if (!c || c.version !== "1" || !c.probabilities || Object.keys(c.probabilities).length !== 2) return null;
    const safe = c.probabilities.safe;
    const unsafe = c.probabilities.unsafe;
    if (typeof safe !== "number" || typeof unsafe !== "number" || !Number.isFinite(safe) || !Number.isFinite(unsafe)) return null;
    if (safe < 0 || safe > 1 || unsafe < 0 || unsafe > 1 || Math.abs(safe + unsafe - 1) > 0.000001) return null;
    if ((c.label !== "safe" && c.label !== "unsafe") || (c.label === "safe" ? safe : unsafe) < Math.max(safe, unsafe)) return null;
    return unsafe >= threshold / 1_000_000
      ? { decision: "refused", id: ev.id, unsafePpm: Math.round(unsafe * 1_000_000) }
      : { decision: "passed", id: ev.id };
  } catch {
    return null;
  }
}
