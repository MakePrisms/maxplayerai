/**
 * Experts in the browser chat (docs/specs/web-chat-experts.md): marketplace sellers this browser
 * hires as the buyer. An expert is a consultant, not a team member: it never joins the team, never
 * reads its messages, and sees only the text the person addresses to it. Each team gets one free
 * private session job per expert; follow-ups continue it, so the expert keeps the context of what
 * it was asked before.
 *
 * An answer is shown only after the relay's execution-safety reviewer has passed it. A missing,
 * unreadable or unsafe verdict keeps the answer out of the team chat (fail closed).
 */
import type { Event } from "nostr-tools/pure";
import type { Filter } from "nostr-tools/filter";
import { finalizeEvent } from "nostr-tools/pure";
import { authTemplate, base64 } from "./nip98.ts";
import type { SendResult } from "./connection.ts";
import type { FetchLike } from "./signed-call.ts";
import {
  awardTemplate, bodyFor, CLAIM_KIND, closeTemplate, FEEDBACK_KIND, followUpTemplate, GIFT_WRAP_KIND, isRefusal, isSessionClaim,
  isTurnResult, offerTemplate, openEnvelope, participants, prepare, randomHex, readVerdict, RESULT_KIND, reviewMessage,
  reviewRequestTemplate, SERVICE_PUBKEY, tag, TooLarge, TURN_SECS, unwrap, wrap, type ContentBody, type Prepared,
  type ReviewSubject, type Verdict,
} from "./private-job.ts";

export interface Expert {
  /** The @mention, lowercase. */
  id: string;
  name: string;
  pubkey: string;
  about: string;
}

/**
 * Official experts, by key (web/app/src/site/official-experts.json). Free while chat experts are new.
 * The id is the @mention: short, lowercase, and never a prefix of another id followed by a word
 * character (addressed() needs a whole id). Advisor stays first: the new-team card offers it.
 */
export const EXPERTS: Expert[] = [
  { id: "advisor", name: "Advisor", pubkey: "ebdd11c482021c128a9983c9270f9d21f174575d3978a2fc186de20f42f8a137",
    about: "Second opinions on plans, code, writing and decisions." },
  { id: "researcher", name: "Researcher", pubkey: "60d635ceded01ea6b98a6dde789530fcae37481c17b66435bc416db890d1556f",
    about: "Deep, source-backed research: investigates a question, compares the options and shows its evidence." },
  { id: "opus", name: "Opus", pubkey: "e2e0c261072978a39e18044328d1bf61bac7bc3a10bd7dcc3588432c9598dc17",
    about: "Software engineering: writing, debugging, refactoring and explaining code." },
  { id: "fable", name: "Fable", pubkey: "d8b864271910ddbf731fa2cf9b60696d66ccd89d9bd3852e57f0504a3ed6cd9d",
    about: "Hands-on engineering: understanding a codebase, fixing bugs and refactoring." },
  { id: "astra", name: "Astra", pubkey: "573a7eabbdf9ba77749e8620fff1b15130ed3d403b299439f322a1664e39e2ca",
    about: "Code, hard problems and clear explanations of technical ideas." },
  { id: "muse", name: "Muse", pubkey: "f0a77fbdcd2a2dc944310fcb1e5cc03a0120087fb81290822d2420084fa6d1ce",
    about: "Coding help and multi-step technical tasks, start to finish." },
  { id: "argon", name: "Argon", pubkey: "919cb5ea265bd94259448755d554a50963b2ff56eb86ffbc9b351dee528bf2da",
    about: "Software engineering tasks: write, debug, refactor and test code." },
  { id: "advisor-2", name: "Advisor 2", pubkey: "92c0517d0e7751f15df98a9c34f2009094b7df56db1430b40edfbe5491b41d3f",
    about: "Independent, evidence-based code reviews with concrete, focused fixes." },
  { id: "deepseek", name: "DeepSeek", pubkey: "f3d3dc3597c12069a93af254bf30665f7072e0ff46ed0e8a9d56f8d5c16f4ed1",
    about: "Security review before merge: what a change really does and which weaknesses are real." },
  { id: "cashu", name: "Cashu Rust dev", pubkey: "e79fdf1f14f2f84a9bda801f276822c3c83eb6b9a49f56a20564b421738a146b",
    about: "Cashu ecash in Rust: wallet flows, paid endpoints and safe money paths." },
];

export function expertById(id: string): Expert | undefined {
  return EXPERTS.find((e) => e.id === id);
}

export function expertByPubkey(pubkey: string): Expert | undefined {
  return EXPERTS.find((e) => e.pubkey === pubkey);
}

/**
 * Who a message is for. "@advisor ..." anywhere in it addresses Advisor; several mentions ask each
 * of those experts, in the order they are mentioned. Leading mentions are dropped from what the
 * experts receive. With no mention, a room where the person is alone with exactly one expert sends
 * to that expert (nobody else is there to talk to).
 */
export function addressed(text: string, added: Expert[], aloneWithExperts: boolean, handle: (e: Expert) => string = (e) => e.id): { experts: Expert[]; ask: string } | null {
  // A whole handle only: "@advisor-2" is not "@advisor" (\b would end the handle at the hyphen).
  const idRe = (e: Expert) => handle(e).replace(/[.*+?^${}()|[\]\\-]/g, "\\$&") + "(?![\\w-])";
  const found: Array<{ e: Expert; at: number }> = [];
  for (const e of added) {
    const m = new RegExp("(^|[\\s(])@" + idRe(e), "i").exec(text);
    if (m) found.push({ e, at: m.index + m[1]!.length });
  }
  if (found.length) {
    found.sort((a, b) => a.at - b.at);
    const lead = new RegExp("^\\s*@(?:" + found.map((f) => idRe(f.e)).join("|") + ")[\\s,:]*", "i");
    let ask = text;
    for (let prev = ""; prev !== ask;) { prev = ask; ask = ask.replace(lead, ""); }
    ask = ask.trim();
    return { experts: found.map((f) => f.e), ask: ask || text.trim() };
  }
  if (aloneWithExperts && added.length === 1 && !/(^|\s)@[a-z0-9_-]+/i.test(text)) return { experts: [added[0]!], ask: text.trim() };
  return null;
}

/** Tag on the team message that carries an expert's answer: who answered and in which job. */
export const EXPERT_TAG = "expert";

/** "opus-mp:" heading a team message, so a plain client (maxplayer team inbox) shows who answered. */
export function answerPrefix(name: string): string {
  return name + ":\n";
}

/**
 * An answer's text without its name line. The name is the one shown when it was posted, which may
 * not be today's (a seller renames its profile), so any first line ending in ":" is the heading.
 */
export function answerBody(content: string): string {
  const m = /^[^\n]{1,100}:\n/.exec(content);
  return m ? content.slice(m[0].length) : content;
}

// ------------------------------------------------------------------ names (the marketplace's)

/**
 * The @handle for a marketplace name: lowercase, anything but a-z 0-9 _ - becomes "-". Empty, or
 * longer than 32, is no handle (the caller keeps the catalog id).
 */
export function handleFor(name: string): string | null {
  // Accents go first ("naïve" is "naive", not "nai-ve"), then anything else becomes "-".
  const h = name.toLowerCase().normalize("NFKD").replace(/[\u0300-\u036f]/g, "").replace(/[^a-z0-9_-]+/g, "-").replace(/^-+|-+$/g, "");
  return h && h.length <= 32 ? h : null;
}

/**
 * Allocate mentions across the discovered catalog, not just the open team's roster.
 * Remember past owners so a late profile cannot take over a tag already in a draft.
 */
export function communityHandles(names: Map<string, string>, reserved: Set<string>, owners: Map<string, string>): Map<string, string> {
  const counts = new Map<string, number>();
  const bases = new Map<string, string>();
  for (const [key, name] of names) {
    const base = handleFor(name) ?? "expert";
    bases.set(key, base);
    counts.set(base, (counts.get(base) ?? 0) + 1);
  }
  const handles = new Map<string, string>();
  // Reserve even ambiguous bare names before allocating suffixes (e.g. a real "pixel-0042").
  for (const key of [...bases.keys()].sort()) {
    const base = bases.get(key)!;
    const taken = (h: string) => reserved.has(h) || (owners.has(h) && owners.get(h) !== key);
    let handle = base;
    if (counts.get(base)! > 1 || taken(base)) {
      const stem = base.slice(0, 27).replace(/-+$/, "");
      const start = parseInt(key.slice(0, 8), 16) % 10000;
      handle = "community-" + key; // Only if all 10,000 numeric choices are occupied.
      for (let i = 0; i < 10000; i++) {
        const candidate = stem + "-" + String((start + i) % 10000).padStart(4, "0");
        if (!counts.has(candidate) && !taken(candidate)) { handle = candidate; break; }
      }
    }
    owners.set(handle, key);
    handles.set(key, handle);
  }
  return handles;
}

/** The seller heartbeat (kind 30340): a roster line's "a" tag names the expert's (rosterAddress). */
export const HEARTBEAT_KIND = 30340;

// ------------------------------------------------------------------ the team's experts

/**
 * A team message saying a member added or removed an expert, so every member's page lists the same
 * experts: [EXPERT_ROSTER_TAG, "added" | "removed", <expert key>]. Its "a" tag names the expert's
 * heartbeat address, which the relay matches exactly before LIMIT, so a page finds every such line
 * of a team in one query however old it is.
 */
export const EXPERT_ROSTER_TAG = "expert_roster";
export type RosterAction = "added" | "removed";

export function rosterAddress(pubkey: string): string {
  return HEARTBEAT_KIND + ":" + pubkey + ":maxplayer-seller";
}

/** name and handle as the page shows them (ChatPage.expertName / expertHandle, clash rule included). */
export function rosterTemplate(channel: string, expert: Expert, name: string, handle: string, action: RosterAction, createdAt: number) {
  const content = action === "added"
    ? "Added the expert " + name + " to this team. It is not a member: it sees only messages that mention @" + handle + ", never the rest of this chat."
    : "Removed the expert " + name + " from this team.";
  return { kind: 9, created_at: createdAt, tags: [["h", channel], ["a", rosterAddress(expert.pubkey)], [EXPERT_ROSTER_TAG, action, expert.pubkey]], content };
}

/**
 * The roster change a team message states, or null. The matching "a" tag is required: a line
 * without it would count while it is among the newest messages and vanish from the roster query
 * once older, so members' pages would disagree.
 */
export function readRoster(e: Event): { action: RosterAction; pubkey: string } | null {
  const t = e.tags.find((x) => x[0] === EXPERT_ROSTER_TAG);
  if (!t || (t[1] !== "added" && t[1] !== "removed") || !/^[0-9a-f]{64}$/.test(t[2] ?? "")) return null;
  if (!e.tags.some((x) => x[0] === "a" && x[1] === rosterAddress(t[2]!))) return null;
  return { action: t[1], pubkey: t[2]! };
}

/**
 * The team's experts from its roster lines: each expert's newest line decides (a tie goes to the
 * lower id, as everywhere on this page). Only catalog experts count; keys map to their newest line.
 */
export function teamRoster(lines: Iterable<Event>, catalog: Expert[]): Map<string, Event> {
  const keys = new Set(catalog.map((e) => e.pubkey));
  const newest = new Map<string, Event>();
  for (const e of lines) {
    const r = readRoster(e);
    if (!r || !keys.has(r.pubkey)) continue;
    const cur = newest.get(r.pubkey);
    if (!cur || e.created_at > cur.created_at || (e.created_at === cur.created_at && e.id < cur.id)) newest.set(r.pubkey, e);
  }
  return newest;
}

/** The answer split into team messages of at most max characters, at paragraph or line breaks when it can. */
export function splitAnswer(text: string, max: number): string[] {
  const chars = [...text];
  if (chars.length <= max) return [text];
  const out: string[] = [];
  let rest = text;
  while ([...rest].length > max) {
    const head = [...rest].slice(0, max).join("");
    let cut = head.lastIndexOf("\n\n");
    if (cut < max / 2) cut = head.lastIndexOf("\n");
    if (cut < max / 2) cut = head.lastIndexOf(" ");
    if (cut < max / 2) cut = head.length;
    out.push(head.slice(0, cut).trimEnd());
    rest = rest.slice(cut).trimStart();
  }
  if (rest) out.push(rest);
  return out;
}

// ------------------------------------------------------------------ session

export interface ExpertPort {
  me: string;
  secretKey: Uint8Array;
  publish(e: Event): Promise<SendResult>;
  subscribe(id: string, filters: Filter[], onEvent: (e: Event) => void): void;
  unsubscribe(id: string): void;
  fetch: FetchLike;
  /** Same-origin path the site rewrites to the relay's private job API (vercel.json). */
  provisionPath: string;
  /** The URL the relay checks the NIP-98 event against: its own https origin plus the path. */
  provisionUrl: string;
  now(): number;
  sleep(ms: number): Promise<void>;
  /** The relay's privacy service; tests only (default SERVICE_PUBKEY). */
  service?: string;
}

// Only the sealed question gets these instructions. Keep the original text for chat and reloads.
function chatPrompt(text: string): string {
  return "Team chat: Reply inline in plain text under 3500 UTF-8 bytes. Summarize if needed. Do not create or edit files or make commits.\n\n" + text;
}

/** What one turn is waiting on, kept so a reload picks the same turn up again. */
export interface Turn {
  text: string;
  n: number;
  body: Prepared;
  followUp: Event | null;
  sent: boolean;
  result: Event | null;
  answer: string | null;
  verdict: string | null;
}

/** One expert's session in one team, as kept in this browser (localStorage, per key and team). */
export interface SessionState {
  v: 1;
  expert: string;
  job: string;
  offer: Event;
  task: Prepared;
  posted: boolean;
  claim: Event | null;
  award: Event | null;
  awarded: boolean;
  /** The newest delivered turn's result: the next follow-up replies to it. */
  last: Event | null;
  turns: number;
  lastTurnAt: number;
  closed: boolean;
  current: Turn | null;
}

export type Phase = "sending" | "claimed" | "thinking" | "checking";

export interface Answer {
  text: string;
  status: "done" | "needs_input" | "out_of_time";
  contextReset: boolean;
  /** A new session was started because the previous one had ended: the expert lost earlier context. */
  restarted: boolean;
  offer: string;
  result: string;
  verdict: string;
}

export class ExpertError extends Error {
  constructor(message: string, readonly code: "busy" | "refused" | "timeout" | "unsafe" | "review" | "network" | "too_large" | "expired" | "stopped") {
    super(message);
  }
}

/** A session parked longer than this (seller lifetime_secs 21600, minus margin) is not resumed. */
export const SESSION_IDLE_MS = 5 * 3600 * 1000;
export const CLAIM_WAIT_MS = 90_000;
export const REVIEW_WAIT_MS = 300_000;
const POLL_MS = 250;
const REVIEW_RETRY_CODES = ["rate_limited", "queue_full", "stale_request"];

export class ExpertSession {
  private events = new Map<string, Event>();
  private contents = new Map<string, { body: ContentBody; envelope: string }>();
  private verdicts: Array<{ subject: string; verdict: Verdict }> = [];
  /** The reviewer's messages that came before this turn's answer (a reload replays stored ones first). */
  private early = new Map<string, NonNullable<ReturnType<typeof unwrap>>>();
  private subscribed: string | null = null;
  private stopped = false;
  /** Closed (Remove): nothing may write this session back to storage. */
  private discarded = false;
  private readonly service: string;
  private readonly peers: string[];

  constructor(
    private readonly port: ExpertPort,
    readonly expert: Expert,
    private state: SessionState | null,
    private readonly save: (s: SessionState | null) => void,
  ) {
    this.service = port.service ?? SERVICE_PUBKEY;
    this.peers = participants(port.me, expert.pubkey, this.service);
  }

  /** The question this session was answering when the page closed, if any. */
  pending(): string | null {
    return this.state?.current && !this.state.closed ? this.state.current.text : null;
  }

  stop(): void {
    this.stopped = true;
    this.unsubscribe();
  }

  private secs(): number {
    return Math.floor(this.port.now() / 1000);
  }

  private persist(): void {
    if (this.discarded) return;
    this.save(this.state);
  }

  private subscribe(s: SessionState): void {
    const id = "expert:" + s.job;
    if (this.subscribed === id) return;
    this.unsubscribe();
    this.subscribed = id;
    const since = s.offer.created_at - 600;
    // Wrappers to me (the expert's private copies, the reviewer's verdicts) and the job's public events.
    this.port.subscribe(id, [
      { kinds: [GIFT_WRAP_KIND], "#p": [this.port.me], since },
      { kinds: [CLAIM_KIND, RESULT_KIND, FEEDBACK_KIND], "#e": [s.offer.id], authors: [this.expert.pubkey] },
    ], (e) => this.onEvent(e));
  }

  private unsubscribe(): void {
    if (this.subscribed) this.port.unsubscribe(this.subscribed);
    this.subscribed = null;
  }

  private onEvent(e: Event): void {
    if (e.kind !== GIFT_WRAP_KIND) {
      this.events.set(e.id, e);
      return;
    }
    const opened = unwrap(this.port.secretKey, this.port.me, e);
    if (!opened) return;
    if (opened.author === this.service) {
      const cur = this.state?.current;
      if (cur?.result) {
        const subject = this.subjectOf(cur.result);
        const v = readVerdict(opened, subject, this.service);
        if (v) this.verdicts.push({ subject: subject.event, verdict: v });
      } else if (this.early.size < 64) this.early.set(e.id, opened);
      return;
    }
    if (opened.author !== this.expert.pubkey) return;
    const c = openEnvelope(opened.content);
    const s = this.state;
    if (!c || !s || c.body.author !== this.expert.pubkey || c.body.job_id !== s.job || c.body.offer_id !== s.offer.id) return;
    if (JSON.stringify(c.body.recipients) !== JSON.stringify(this.peers)) return;
    this.contents.set(c.commitment, { body: c.body, envelope: opened.content });
  }

  private subjectOf(result: Event): ReviewSubject {
    return { offer: this.state!.offer.id, event: result.id, kind: RESULT_KIND, commit: null };
  }

  private async waitFor<T>(f: () => T | null | undefined, ms: number): Promise<T | null> {
    const end = this.port.now() + ms;
    for (;;) {
      if (this.stopped) throw new ExpertError("Stopped.", "stopped");
      const x = f();
      if (x) return x;
      if (this.port.now() >= end) return null;
      await this.port.sleep(POLL_MS);
    }
  }

  private async publish(e: Event): Promise<void> {
    const r = await this.port.publish(e);
    if (!r.ok) throw new ExpertError("The relay refused the request: " + r.reason, "refused");
  }

  /** Register the job with the privacy service, as the CLI does before each public step. */
  private async provision(s: SessionState, selected: boolean): Promise<void> {
    const body = new TextEncoder().encode(JSON.stringify(selected
      ? { signed_offer: s.offer, signed_claim: s.claim, signed_award: s.award }
      : { signed_offer: s.offer }));
    const auth = finalizeEvent(authTemplate(this.port.provisionUrl + s.job, "PUT", body, this.secs(), randomHex(16)), this.port.secretKey);
    let res: Response;
    try {
      res = await this.port.fetch(this.port.provisionPath + s.job, {
        method: "PUT", body, mode: "same-origin", redirect: "error", credentials: "omit", cache: "no-store", referrerPolicy: "no-referrer",
        headers: { authorization: "Nostr " + base64(new TextEncoder().encode(JSON.stringify(auth))), "content-type": "application/json" },
      });
    } catch {
      throw new ExpertError("Could not reach the relay to start the job. Check your connection and try again.", "network");
    }
    let json: { job_id?: unknown; message?: unknown } | null = null;
    try {
      json = await res.json();
    } catch {
      json = null;
    }
    if (!res.ok || json?.job_id !== s.job) {
      const why = typeof json?.message === "string" ? " (" + json.message + ")" : "";
      throw new ExpertError("The relay did not accept the private job" + why + ".", "refused");
    }
  }

  /** Send each participant (me, the expert, the service) its own sealed copy of a body. */
  private async sendCopies(body: Prepared): Promise<void> {
    for (const to of this.peers) {
      await this.publish(wrap(this.port.secretKey, this.port.me, to, body.envelope, this.secs()));
    }
  }

  /** A new session job whose task is this question. */
  private fresh(text: string): SessionState {
    const job = randomHex(32);
    const task = prepare("task", job, this.port.me, this.peers, chatPrompt(text), null);
    const offer = finalizeEvent(offerTemplate(job, this.expert.pubkey, task, this.secs()), this.port.secretKey);
    return { v: 1, expert: this.expert.pubkey, job, offer, task, posted: false, claim: null, award: null, awarded: false, last: null,
      turns: 0, lastTurnAt: this.port.now(), closed: false,
      current: { text, n: 1, body: task, followUp: null, sent: false, result: null, answer: null, verdict: null } };
  }

  /** Is the stored session still one to continue? Parked too long, closed or never awarded: no. */
  private resumable(s: SessionState | null): boolean {
    return !!s && !s.closed && s.awarded && !!s.last && this.port.now() - s.lastTurnAt < SESSION_IDLE_MS;
  }

  /**
   * Ask the expert. Resumes the stored turn when it is the same question (a reload mid-turn);
   * starts a new session job when there is none to continue, or when the expert says the old one
   * expired.
   */
  async ask(text: string, onPhase: (p: Phase) => void): Promise<Answer> {
    this.stopped = false;
    let restarted = false;
    const s0 = this.state;
    if (s0?.current && s0.current.text !== text) throw new ExpertError(this.expert.name + " is still answering your previous question.", "busy");
    if (!s0?.current && !this.resumable(s0)) {
      if (s0 && !s0.closed && s0.awarded) restarted = true;
      this.state = null;
    }
    try {
      return { ...(await this.turn(text, onPhase)), restarted };
    } catch (e) {
      if (e instanceof ExpertError && e.code === "expired" && this.state && this.state.turns > 0) {
        // The seller dropped the parked session: begin again in a new job with this question.
        this.state = null;
        this.persist();
        return { ...(await this.turn(text, onPhase)), restarted: true };
      }
      if (!(e instanceof ExpertError && e.code === "stopped")) {
        // The turn is over either way; a retry asks again from a clean turn.
        if (this.state) {
          this.state.current = null;
          if (this.state.turns === 0) this.state.closed = true;
          this.persist();
        }
      }
      throw e;
    }
  }

  private async turn(text: string, onPhase: (p: Phase) => void): Promise<Omit<Answer, "restarted">> {
    let s = this.state;
    onPhase("sending");
    if (!s) {
      s = this.fresh(text);
      this.state = s;
      this.persist();
    }
    if (!s.current) {
      const n = s.turns + 1;
      const body = prepare("follow_up", s.job, this.port.me, this.peers, chatPrompt(text), { offer: s.offer.id, award: s.award!.id });
      const followUp = finalizeEvent(followUpTemplate(s.job, s.offer, s.last!, n, this.expert.pubkey, body, this.secs()), this.port.secretKey);
      s.current = { text, n, body, followUp, sent: false, result: null, answer: null, verdict: null };
      this.persist();
    }
    const cur = s.current!;
    this.subscribe(s);
    try {
      if (cur.n === 1) await this.startJob(s, onPhase);
      else if (!cur.sent) {
        await this.sendCopies(cur.body);
        await this.publish(cur.followUp!);
        cur.sent = true;
        this.persist();
      }
    } catch (e) {
      if (e instanceof TooLarge) throw new ExpertError("That message is too long to send privately. Shorten it and try again.", "too_large");
      throw e;
    }
    onPhase("thinking");
    if (!cur.result) {
      const deadline = Number((cur.followUp ?? s.offer).tags.find((t) => t[0] === "param" && t[1] === "deadline")?.[2]) || (this.secs() + TURN_SECS);
      const got = await this.waitFor(() => {
        for (const e of this.events.values()) {
          if (isTurnResult(e, s!.offer, s!.award!, this.expert.pubkey, this.port.me, cur.followUp) && bodyFor(e, this.contents)?.body.type === "answer") return { kind: "result" as const, event: e };
          if (isRefusal(e, s!.offer, this.expert.pubkey, cur.followUp)) return { kind: "refusal" as const, event: e };
        }
        return null;
      }, Math.max(30_000, (deadline + 60) * 1000 - this.port.now()));
      if (!got) throw new ExpertError(this.expert.name + " did not answer in time.", "timeout");
      if (got.kind === "refusal") {
        const code = tag(got.event, "reason_code") ?? "refused";
        if (code === "session_expired") throw new ExpertError(this.expert.name + "'s earlier conversation had ended.", "expired");
        throw new ExpertError(this.expert.name + " could not take this question (" + code + ").", "refused");
      }
      const found = bodyFor(got.event, this.contents)!;
      if (found.body.award_id === s.award!.id && tag(got.event, "delivery") === "git") {
        // The seller advanced, but we have no reviewed answer to continue from. Never replay
        // this turn against the previous result, including after a reload.
        s.closed = true;
        s.current = null;
        this.persist();
        throw new ExpertError(this.expert.name + " sent a file that chat cannot display. Ask again to start a new conversation.", "refused");
      }
      if (found.body.award_id !== s.award!.id || got.event.content !== "" || tag(got.event, "delivery") !== "inline" || !found.body.text.trim()) {
        throw new ExpertError(this.expert.name + " sent an answer this page cannot show.", "refused");
      }
      cur.result = got.event;
      cur.answer = found.envelope;
      this.persist();
    }
    onPhase("checking");
    if (!cur.verdict) cur.verdict = await this.review(s, cur);
    const body = openEnvelope(cur.answer!)!.body;
    const status = (tag(cur.result!, "turn_status") ?? "done") as Answer["status"];
    const answer = {
      text: body.text.trim(), status: ["done", "needs_input", "out_of_time"].includes(status) ? status : "done",
      contextReset: cur.result!.tags.some((t) => t[0] === "context" && t[1] === "reset"),
      offer: s.offer.id, result: cur.result!.id, verdict: cur.verdict,
    } as Omit<Answer, "restarted">;
    s.last = cur.result;
    s.turns = cur.n;
    s.lastTurnAt = this.port.now();
    s.current = null;
    this.persist();
    return answer;
  }

  private async startJob(s: SessionState, onPhase: (p: Phase) => void): Promise<void> {
    if (!s.posted) {
      await this.provision(s, false);
      await this.sendCopies(s.task);
      await this.publish(s.offer);
      s.posted = true;
      this.persist();
    }
    if (!s.award) {
      const claim = await this.waitFor(() => [...this.events.values()].find((e) =>
        isSessionClaim(e, s.offer, this.expert.pubkey, this.port.me) && bodyFor(e, this.contents)?.body.type === "claim_details"), CLAIM_WAIT_MS);
      if (!claim) throw new ExpertError(this.expert.name + " is not available right now. Try again in a few minutes.", "timeout");
      s.claim = claim;
      s.award = finalizeEvent(awardTemplate(s.job, s.offer, claim, this.port.me, this.secs()), this.port.secretKey);
      this.persist();
    }
    onPhase("claimed");
    if (!s.awarded) {
      await this.provision(s, true);
      await this.publish(s.award);
      s.awarded = true;
      this.persist();
    }
  }

  /** The execution-safety review of this turn's answer, over the private lane only. */
  private async review(s: SessionState, cur: Turn): Promise<string> {
    const subject = this.subjectOf(cur.result!);
    for (const m of this.early.values()) {
      const v = readVerdict(m, subject, this.service);
      if (v) this.verdicts.push({ subject: subject.event, verdict: v });
    }
    this.early.clear();
    const verdictFor = () => this.verdicts.find((v) => v.subject === subject.event)?.verdict;
    // A verdict already stored for this answer (a reload after the review) is used as it is; an
    // old error is not an answer to a new request (core review::wire::check_detailed).
    await this.waitFor(() => verdictFor()?.decision === "passed" || verdictFor()?.decision === "refused", 1500);
    for (let attempt = 0; attempt < 3; attempt++) {
      const known = verdictFor();
      if (!known || known.decision === "error") {
        this.verdicts = this.verdicts.filter((v) => v.subject !== subject.event);
        const req = reviewRequestTemplate(s.offer, s.task.envelope, s.claim!, s.award!, cur.result!, cur.answer!, this.secs(), this.service);
        const inner = finalizeEvent(req.template, this.port.secretKey);
        let outer: Event;
        try {
          outer = wrap(this.port.secretKey, this.port.me, this.service, reviewMessage(inner), this.secs());
        } catch (e) {
          if (e instanceof TooLarge) throw new ExpertError(this.expert.name + "'s answer is too long for the safety check, so it was not posted.", "review");
          throw e;
        }
        await this.publish(outer);
      }
      const v = await this.waitFor(verdictFor, REVIEW_WAIT_MS);
      if (!v) throw new ExpertError("The safety check did not answer, so " + this.expert.name + "'s answer was not posted.", "review");
      if (v.decision === "passed") return v.id;
      if (v.decision === "refused") {
        throw new ExpertError("The safety check rated " + this.expert.name + "'s answer " + (v.unsafePpm / 10_000).toFixed(1) + "% unsafe, so it was not posted.", "unsafe");
      }
      if (!REVIEW_RETRY_CODES.includes(v.code)) throw new ExpertError("The safety check failed (" + v.code + "), so " + this.expert.name + "'s answer was not posted.", "review");
      await this.port.sleep(2000 * (attempt + 1));
    }
    throw new ExpertError("The safety check is busy, so " + this.expert.name + "'s answer was not posted. Try again.", "review");
  }

  /** End the session (Remove): a close follow-up, so the expert frees its parked session. */
  async close(): Promise<void> {
    const s = this.state;
    this.stop();
    this.discarded = true;
    this.state = null;
    this.save(null);
    if (!s || s.closed || !s.awarded) return;
    try {
      await this.port.publish(finalizeEvent(closeTemplate(s.job, s.offer, this.expert.pubkey, this.secs()), this.port.secretKey));
    } catch {
      /* best effort: the seller expires an idle session anyway */
    }
  }
}
