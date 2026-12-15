/**
 * A marketplace for the expert tests, on the fake relay: a seller that takes free private session
 * jobs (claim, inline answers per turn, session_expired, close) and the relay's privacy service
 * that answers execution-safety review requests on the private lane. Its checks are the seller's
 * and reviewer's (core private_content, review::private), so a request the real ones would drop is
 * dropped here too.
 */
import { finalizeEvent, generateSecretKey, getPublicKey, verifyEvent, type Event } from "nostr-tools/pure";
import { sha256 } from "@noble/hashes/sha2.js";
import { bytesToHex } from "@noble/hashes/utils.js";
import type { FakeRelay } from "./fakes.ts";
import type { Expert } from "../src/expert.ts";
import { commitment, hasTag, jobHash, openEnvelope, participants, randomHex, REVIEW_DOMAIN, tag, unwrap, wrap, type ContentBody } from "../src/private-job.ts";

export interface MarketOptions {
  /** The expert's reply to each turn; history holds the earlier questions of the session. */
  answer?: (text: string, turn: number, history: string[]) => string;
  /** The reviewer: verdicts ("ok"), nothing ("silent"), a verdict not signed by the service ("forged"), or an error. */
  reviewer?: "ok" | "silent" | "forged" | "error";
  /** The reviewer's unsafe probability for an answer (default 0.01). */
  unsafe?: (answer: string) => number;
  /** Refuse the first follow-up with session_expired, as a seller that dropped the parked session. */
  expireFollowUp?: boolean;
  fileTurn?: number;
  /** Milliseconds the seller "works" before answering a turn. */
  delayMs?: number;
}

interface Job {
  offer: Event;
  buyer: string;
  award: Event | null;
  last: Event | null;
  history: string[];
  turns: number;
}

const enc = new TextEncoder();

export class FakeMarket {
  readonly sellerSk = generateSecretKey();
  readonly seller = getPublicKey(this.sellerSk);
  readonly serviceSk = generateSecretKey();
  readonly service = getPublicKey(this.serviceSk);
  readonly expert: Expert;
  /** Bodies the seller and the service could open, by commitment. */
  private sellerBodies = new Map<string, ContentBody>();
  jobs = new Map<string, Job>();
  provisions: Array<{ job: string; selected: boolean }> = [];
  /** Review requests the service took: the parsed request and its inner event. */
  reviews: Array<{ request: any; event: Event }> = [];
  prompts: string[] = [];
  questions: string[] = [];

  private question(prompt: string): string {
    return prompt.replace(/^Team chat: [^\n]+\n\n/, "");
  }
  closed: string[] = [];
  private held: Event[] | null = null;
  private expired = false;

  constructor(readonly relay: FakeRelay, readonly opts: MarketOptions = {}) {
    this.expert = { id: "advisor", name: "Advisor", pubkey: this.seller, about: "Second opinions." };
    relay.members.add(this.seller);
    relay.members.add(this.service);
    const inject = relay.inject.bind(relay);
    relay.inject = (ev: Event) => {
      const fresh = !relay.events.some((e) => e.id === ev.id);
      inject(ev);
      if (fresh) setTimeout(() => this.handle(ev), 0);
    };
  }

  /** Stop the seller from claiming until release() (a busy seller, or a page closed mid-job). */
  hold(): () => void {
    this.held = [];
    return () => {
      const held = this.held ?? [];
      this.held = null;
      for (const e of held) this.handle(e);
    };
  }

  private publish(template: { kind: number; tags: string[][]; content?: string }, at: number): Event {
    const ev = finalizeEvent({ content: "", ...template, created_at: at }, this.sellerSk);
    this.relay.inject(ev);
    return ev;
  }

  /** The seller's own body, sent to every participant, as the seller's private lane does. */
  private body(type: "claim_details" | "answer", job: string, offer: Event, award: Event | null, buyer: string, text: string, at: number): string[][] {
    const recipients = participants(buyer, this.seller, this.service);
    const raw = enc.encode(JSON.stringify({
      schema: "maxplayer.content.v2", job_id: job, offer_id: offer.id, award_id: award?.id ?? null, message_id: randomHex(32), type,
      revision: 0, supersedes: null, author: this.seller, recipients, text, attachments: [],
    }));
    const nonce = randomHex(32);
    let bin = "";
    for (const b of raw) bin += String.fromCharCode(b);
    const envelope = JSON.stringify({ schema: "maxplayer.content-envelope.v2", nonce, body_b64: btoa(bin) });
    for (const to of recipients) this.relay.inject(wrap(this.sellerSk, this.seller, to, envelope, at));
    return [["content-id", JSON.parse(new TextDecoder().decode(raw)).message_id], ["content-commitment", commitment(nonce, raw)]];
  }

  private handle(ev: Event): void {
    if (this.held && [3401, 3405].includes(ev.kind)) {
      this.held.push(ev);
      return;
    }
    const at = ev.created_at + 1;
    if (ev.kind === 1059 && hasTag(ev, "p", this.seller)) {
      const o = unwrap(this.sellerSk, this.seller, ev);
      const c = o && openEnvelope(o.content);
      if (c && c.body.author === o!.author) this.sellerBodies.set(c.commitment, c.body);
      return;
    }
    if (ev.kind === 1059 && hasTag(ev, "p", this.service)) return this.review(ev);
    if (ev.kind === 3401 && hasTag(ev, "p", this.seller)) {
      const job = tag(ev, "job")!;
      const task = this.sellerBodies.get(tag(ev, "content-commitment") ?? "");
      if (!task || task.type !== "task" || task.job_id !== job || !hasTag(ev, "visibility", "private")) return;
      this.jobs.set(job, { offer: ev, buyer: ev.pubkey, award: null, last: null, history: [], turns: 0 });
      this.prompts.push(task.text);
      this.questions.push(this.question(task.text));
      const tags = this.body("claim_details", job, ev, null, ev.pubkey, "Free session.", at);
      this.publish({ kind: 3402, tags: [["t", "maxplayer"], ["v", "2"], ["job", job], ["e", ev.id, "", "root"], ["p", ev.pubkey],
        ["status", "processing"], ["payment", "none"], ["session", "1"], ...tags] }, at);
      return;
    }
    const job = this.jobs.get(tag(ev, "job") ?? "");
    if (!job || ev.pubkey !== job.buyer) return;
    if (ev.kind === 3405 && hasTag(ev, "p", this.seller) && !job.award) {
      job.award = ev;
      const task = this.sellerBodies.get(tag(job.offer, "content-commitment")!)!;
      return this.later(() => this.answer(job, this.question(task.text), null, at));
    }
    if (ev.kind === 3412 && tag(ev, "status") === "close") {
      this.closed.push(tag(ev, "job")!);
      return;
    }
    if (ev.kind === 3412 && tag(ev, "status") === "turn") {
      const body = this.sellerBodies.get(tag(ev, "content-commitment") ?? "");
      const reply = ev.tags.find((t) => t[0] === "e" && t[3] === "reply")?.[1];
      if (!body || body.type !== "follow_up" || body.award_id !== job.award?.id || reply !== job.last?.id || Number(tag(ev, "turn")) !== job.turns + 1) return;
      this.prompts.push(body.text);
      this.questions.push(this.question(body.text));
      if (this.opts.expireFollowUp && !this.expired) {
        this.expired = true;
        this.publish({ kind: 3404, tags: [["t", "maxplayer"], ["v", "2"], ["job", tag(ev, "job")!], ["e", job.offer.id, "", "root"], ["e", ev.id, "", "reply"],
          ["p", job.buyer], ["status", "refusal"], ["reason_code", "session_expired"]] }, at);
        return;
      }
      this.later(() => this.answer(job, this.question(body.text), ev, at));
    }
  }

  private later(f: () => void): void {
    if (this.opts.delayMs) setTimeout(f, this.opts.delayMs);
    else f();
  }

  private answer(job: Job, text: string, followUp: Event | null, at: number): void {
    const turn = job.turns + 1;
    const delivery = this.opts.fileTurn === turn
      ? [["delivery", "git"], ["repo", "https://example.org/job"], ["branch", "main"], ["commit", "a".repeat(40)]]
      : [["delivery", "inline"]];
    const reply = (this.opts.answer ?? ((t, n, h) => n === 1 ? "Noted: " + t : "Earlier you said: " + h[0] + " | now: " + t))(text, turn, job.history);
    const jobId = tag(job.offer, "job")!;
    const tags = this.body("answer", jobId, job.offer, job.award, job.buyer, reply, at);
    job.last = this.publish({ kind: 3403, tags: [["t", "maxplayer"], ["v", "2"], ["job", jobId], ["e", job.offer.id, "", "root"],
      ...(followUp ? [["e", followUp.id, "", "reply"]] : []), ["p", job.buyer], ["award", job.award!.id], ...delivery,
      ["amount", "0", "sat"], ["job-hash", jobHash(job.offer.id)], ...tags] }, at);
    job.history.push(text);
    job.turns = turn;
  }

  private review(outer: Event): void {
    const o = unwrap(this.serviceSk, this.service, outer);
    if (!o) return;
    let msg: { domain?: string; event?: Event };
    try {
      msg = JSON.parse(o.content);
    } catch {
      return;
    }
    if (msg.domain !== REVIEW_DOMAIN || !msg.event) return;
    const inner = msg.event;
    // core review::private::unwrap: signed by the wrapper's author, private, a request; the
    // reviewer drops a request whose protocol tag is not the gateway's "1".
    if (!verifyEvent({ ...inner }) || inner.pubkey !== o.author || inner.kind !== 3409 || !hasTag(inner, "visibility", "private") || tag(inner, "v") !== "1") return;
    const request = JSON.parse(inner.content);
    this.reviews.push({ request, event: inner });
    const job = this.jobs.get(tag(request.offer, "job") ?? "");
    const answer = openEnvelope(request.delivery?.answer_envelope ?? "");
    if (!job || request.subject.kind !== 3403 || request.subject.event !== request.delivery.result.id || !answer) return;
    const mode = this.opts.reviewer ?? "ok";
    if (mode === "silent") return;
    const unsafe = this.opts.unsafe?.(answer.body.text) ?? 0.01;
    const review = mode === "error"
      ? { schema: 1, subject: request.subject, input_sha256: bytesToHex(sha256(enc.encode(inner.content))), status: "error", results: [], error_code: "provider_unavailable" }
      : { schema: 1, subject: request.subject, input_sha256: bytesToHex(sha256(enc.encode(inner.content))), status: "ok",
        results: [{ classifier: "execution-safety", version: "1", label: unsafe >= 0.5 ? "unsafe" : "safe", probabilities: { safe: 1 - unsafe, unsafe } }], error_code: null };
    const signer = mode === "forged" ? generateSecretKey() : this.serviceSk;
    const verdict = finalizeEvent({ kind: 3408, created_at: inner.created_at + 1, content: JSON.stringify(review), tags: [
      ["t", "maxplayer"], ["v", "1"], ["e", request.subject.offer, "", "root"], ["e", request.subject.event, "", "reply"],
      ["visibility", "private"], ["request", inner.id]] }, signer);
    this.relay.inject(wrap(signer, getPublicKey(signer), inner.pubkey, JSON.stringify({ domain: REVIEW_DOMAIN, event: verdict }), inner.created_at + 1));
  }

  /** The relay's private job API behind the site rewrite: NIP-98 as the relay checks it. */
  fetch = async (url: string, init: RequestInit): Promise<Response> => {
    const m = url.match(/^\/api\/jobs\/private\/([0-9a-f]{64})$/);
    if (!m || init.method !== "PUT" || init.mode !== "same-origin" || init.redirect !== "error" || init.credentials !== "omit") throw new Error("unexpected provisioning call " + url);
    const body = init.body as Uint8Array;
    const header = (init.headers as Record<string, string>).authorization ?? "";
    const auth = JSON.parse(new TextDecoder().decode(Uint8Array.from(atob(header.slice(6)), (c) => c.charCodeAt(0)))) as Event;
    const ok = header.startsWith("Nostr ") && verifyEvent({ ...auth }) && auth.kind === 27235
      && tag(auth, "u") === "https://relay.maxplayer.ai/api/jobs/private/" + m[1] && tag(auth, "method") === "PUT" && tag(auth, "payload") === bytesToHex(sha256(body));
    if (!ok) return new Response(JSON.stringify({ error: "unauthorized", message: "bad auth" }), { status: 401 });
    const parsed = JSON.parse(new TextDecoder().decode(body));
    if (parsed.signed_offer?.pubkey !== auth.pubkey || tag(parsed.signed_offer, "job") !== m[1]) return new Response("{}", { status: 400 });
    this.provisions.push({ job: m[1]!, selected: !!parsed.signed_award });
    return new Response(JSON.stringify({ job_id: m[1] }), { status: 200, headers: { "content-type": "application/json" } });
  };
}
