/**
 * A short relay session for the account page: sign in (NIP-42), read a few events, publish one.
 * The relay refuses a key that is not a member at sign-in ("restricted: not a relay member",
 * relay/handlers/auth.rs), which is how signup knows the link has reached the relay (spec §4
 * step 4). The chat page (2b) keeps a long-lived connection with reconnects; this one is opened
 * for a task and closed after it.
 */
import { makeAuthEvent } from "nostr-tools/nip42";
import { verifyEvent, type Event, type EventTemplate } from "nostr-tools/pure";
import type { Filter } from "nostr-tools/filter";
import type { Signer } from "./signer.ts";
import type { FetchLike } from "./api.ts";

export interface SocketLike {
  readyState: number;
  send(data: string): void;
  close(): void;
  onopen: ((ev: unknown) => void) | null;
  onmessage: ((ev: { data: unknown }) => void) | null;
  onclose: ((ev: unknown) => void) | null;
  onerror: ((ev: unknown) => void) | null;
}
export type SocketFactory = (url: string) => SocketLike;

export const NOT_MEMBER = "restricted: not a relay member";
const OPEN = 1;

export type SignIn = { ok: true; session: RelaySession } | { ok: false; reason: string; notMember: boolean };

/** Sign in within `timeoutMs` (the relay itself allows 5 s after its challenge). */
export async function signIn(url: string, signer: Signer, socket: SocketFactory = defaultSocket, timeoutMs = 8000): Promise<SignIn> {
  let ws: SocketLike;
  try {
    ws = socket(url);
  } catch (e) {
    return { ok: false, reason: `Could not connect to the relay (${String(e)}).`, notMember: false };
  }
  const session = new RelaySession(ws, url);
  try {
    const challenge = await session.waitChallenge(timeoutMs);
    const auth = await signer.sign(makeAuthEvent(url, challenge));
    const [ok, reason] = await session.sendAndWaitOk("AUTH", auth, timeoutMs);
    if (!ok) {
      session.close();
      return { ok: false, reason: reason || "The relay refused the sign-in.", notMember: reason.startsWith(NOT_MEMBER) };
    }
    return { ok: true, session };
  } catch (e) {
    session.close();
    return { ok: false, reason: e instanceof Error ? e.message : String(e), notMember: false };
  }
}

function defaultSocket(url: string): SocketLike {
  return new WebSocket(url) as unknown as SocketLike;
}

type Waiter = { resolve: (v: [boolean, string]) => void; timer: ReturnType<typeof setTimeout> };

export class RelaySession {
  private challenge: string | null = null;
  private challengeWaiters: Array<(c: string) => void> = [];
  private okWaiters = new Map<string, Waiter>();
  private subs = new Map<string, { events: Event[]; done: (events: Event[]) => void; timer: ReturnType<typeof setTimeout> }>();
  private closed = false;
  private closeWaiters: Array<(why: string) => void> = [];
  private serial = 0;

  constructor(private readonly ws: SocketLike, readonly url: string) {
    ws.onmessage = (ev) => this.onMessage(ev.data);
    ws.onclose = () => this.onClosed("The relay closed the connection.");
    ws.onerror = () => this.onClosed("Could not connect to the relay.");
  }

  private onClosed(why: string): void {
    if (this.closed) return;
    this.closed = true;
    for (const w of this.okWaiters.values()) {
      clearTimeout(w.timer);
      w.resolve([false, why]);
    }
    this.okWaiters.clear();
    for (const s of this.subs.values()) {
      clearTimeout(s.timer);
      s.done(s.events);
    }
    this.subs.clear();
    for (const w of this.closeWaiters) w(why);
    this.closeWaiters = [];
  }

  private onMessage(data: unknown): void {
    let msg: unknown;
    try {
      msg = JSON.parse(String(data));
    } catch {
      return;
    }
    if (!Array.isArray(msg)) return;
    const [type] = msg;
    if (type === "AUTH" && typeof msg[1] === "string") {
      this.challenge = msg[1];
      const ws = this.challengeWaiters;
      this.challengeWaiters = [];
      for (const w of ws) w(msg[1]);
    } else if (type === "OK" && typeof msg[1] === "string") {
      const w = this.okWaiters.get(msg[1]);
      if (w) {
        clearTimeout(w.timer);
        this.okWaiters.delete(msg[1]);
        w.resolve([msg[2] === true, typeof msg[3] === "string" ? msg[3] : ""]);
      }
    } else if (type === "EVENT" && typeof msg[1] === "string") {
      const s = this.subs.get(msg[1]);
      const ev = msg[2] as Event;
      if (s && ev && typeof ev === "object" && checks(ev)) s.events.push(ev);
    } else if ((type === "EOSE" || type === "CLOSED") && typeof msg[1] === "string") {
      const s = this.subs.get(msg[1]);
      if (s) {
        clearTimeout(s.timer);
        this.subs.delete(msg[1]);
        if (type === "EOSE") this.rawSend(["CLOSE", msg[1]]);
        s.done(s.events);
      }
    }
  }

  private rawSend(msg: unknown[]): void {
    if (this.closed) return;
    try {
      this.ws.send(JSON.stringify(msg));
    } catch {
      /* onclose follows */
    }
  }

  waitChallenge(timeoutMs: number): Promise<string> {
    if (this.challenge) return Promise.resolve(this.challenge);
    if (this.closed) return Promise.reject(new Error("The relay connection is closed."));
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("The relay did not ask this page to sign in.")), timeoutMs);
      this.challengeWaiters.push((c) => {
        clearTimeout(timer);
        resolve(c);
      });
      this.closeWaiters.push((why) => {
        clearTimeout(timer);
        reject(new Error(why));
      });
    });
  }

  /** Resolves [ok, reason]. A closed connection or no answer resolves false with the cause. */
  sendAndWaitOk(type: "AUTH" | "EVENT", event: Event, timeoutMs = 8000): Promise<[boolean, string]> {
    if (this.closed) return Promise.resolve([false, "The relay connection is closed."]);
    return new Promise((resolve) => {
      const timer = setTimeout(() => {
        this.okWaiters.delete(event.id);
        resolve([false, "The relay did not answer in time."]);
      }, timeoutMs);
      this.okWaiters.set(event.id, { resolve, timer });
      // Not after a timeout: the caller has already been told it failed.
      const send = () => {
        if (this.okWaiters.has(event.id)) this.rawSend([type, event]);
      };
      if (this.ws.readyState === OPEN) send();
      else {
        const prev = this.ws.onopen;
        this.ws.onopen = (ev) => {
          prev?.(ev);
          send();
        };
      }
    });
  }

  async publish(signer: Signer, template: EventTemplate, timeoutMs = 8000): Promise<[boolean, string]> {
    const ev = await signer.sign(template);
    return this.sendAndWaitOk("EVENT", ev, timeoutMs);
  }

  /** Stored events for `filters` until EOSE (or the timeout). Only events whose signature checks. */
  query(filters: Filter[], timeoutMs = 8000): Promise<Event[]> {
    if (this.closed) return Promise.resolve([]);
    const id = "a" + ++this.serial;
    return new Promise((resolve) => {
      const timer = setTimeout(() => {
        const s = this.subs.get(id);
        this.subs.delete(id);
        this.rawSend(["CLOSE", id]);
        resolve(s?.events ?? []);
      }, timeoutMs);
      this.subs.set(id, { events: [], done: resolve, timer });
      this.rawSend(["REQ", id, ...filters]);
    });
  }

  close(): void {
    try {
      this.ws.close();
    } catch {
      /* already closed */
    }
    this.onClosed("closed");
  }
}

/**
 * The account label becomes the key's kind 0 `name`, as `account link` does: only when the key has
 * no name yet. A profile made in another app keeps every field it has; only `name` is added.
 */
export function profileWithName(existing: Event | null, label: string): EventTemplate | null {
  let content: Record<string, unknown> = {};
  if (existing) {
    try {
      const parsed = JSON.parse(existing.content);
      if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) content = parsed;
    } catch {
      /* unreadable profile: replaced by one with the name */
    }
    if (typeof content.name === "string" && content.name.trim() !== "") return null;
  }
  return {
    kind: 0,
    created_at: Math.max(Math.floor(Date.now() / 1000), (existing?.created_at ?? 0) + 1),
    tags: existing ? existing.tags.map((t) => [...t]) : [],
    content: JSON.stringify({ ...content, name: label }),
  };
}

/** The relay's own key from its NIP-11 document (`self`): the only key whose 39000/39002 count. */
export async function relaySelf(relayUrl: string, fetchImpl: FetchLike): Promise<string | null> {
  const http = relayUrl.replace(/^ws/, "http");
  const res = await fetchImpl(http, { headers: { accept: "application/nostr+json" }, credentials: "omit", referrerPolicy: "no-referrer" });
  if (!res.ok) return null;
  const doc = (await res.json()) as { self?: unknown };
  return typeof doc.self === "string" && /^[0-9a-f]{64}$/.test(doc.self) ? doc.self : null;
}

/** verifyEvent throws on a malformed object; relay input only reads false. */
function checks(ev: Event): boolean {
  try {
    return verifyEvent({ ...ev });
  } catch {
    return false;
  }
}

export function newest(events: Event[]): Event | null {
  let best: Event | null = null;
  for (const e of events) if (!best || e.created_at > best.created_at || (e.created_at === best.created_at && e.id < best.id)) best = e;
  return best;
}
