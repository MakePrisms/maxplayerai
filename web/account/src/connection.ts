/**
 * The chat page's relay connection (spec §5.1): one WebSocket, NIP-42 sign-in as soon as the relay
 * asks, live subscriptions, and reconnects with backoff (1 s → 30 s). After a reconnect it signs in
 * again and re-subscribes each live subscription from the newest created_at it has seen minus 900 s
 * (maxplayer team's catch-up rule), so nothing sent while it was away is missed; the caller
 * de-duplicates by event id.
 *
 * Sends (spec §5.3): an event stays pending until the relay answers OK. With no answer (a timeout or
 * a dropped connection) the same signed event is sent again after reconnecting, which can never post
 * twice: the relay stores it once and answers "duplicate:".
 */
import { makeAuthEvent } from "nostr-tools/nip42";
import { verifyEvent, type Event } from "nostr-tools/pure";
import type { Filter } from "nostr-tools/filter";
import { NOT_MEMBER, type SocketFactory, type SocketLike } from "./relay.ts";
import type { Signer } from "./signer.ts";

/** maxplayer-team CLOCK_SKEW: how far back a catch-up starts before the newest event seen. */
export const CATCH_UP_SECS = 900;
export const BACKOFF_MIN_MS = 1000;
export const BACKOFF_MAX_MS = 30_000;
/** A sign-in or an OK not answered in this long counts as a dead connection. */
export const ANSWER_TIMEOUT_MS = 10_000;

export type ConnState = "connecting" | "online" | "offline" | "not-member" | "stopped";

export interface Timers {
  setTimeout(f: () => void, ms: number): unknown;
  clearTimeout(t: unknown): void;
}

export interface ConnectionEvents {
  state(s: ConnState, why?: string): void;
}

/** verifyEvent throws on a malformed object (tags not an array, bad hex); untrusted input only reads false. */
export function verifies(ev: unknown): ev is Event {
  if (!ev || typeof ev !== "object") return false;
  try {
    return verifyEvent({ ...(ev as Event) });
  } catch {
    return false;
  }
}

export function nextBackoff(prev: number): number {
  return prev <= 0 ? BACKOFF_MIN_MS : Math.min(prev * 2, BACKOFF_MAX_MS);
}

/**
 * The filters a live subscription is re-sent with after a reconnect: from the newest created_at
 * seen minus 900 s, without the history limit (everything since then is wanted). Nothing seen yet:
 * the original filters.
 */
export function catchUpFilters(filters: Filter[], newestSeen: number | null): Filter[] {
  if (newestSeen === null) return filters;
  const since = Math.max(0, newestSeen - CATCH_UP_SECS);
  return filters.map((f) => {
    const { limit: _limit, until: _until, ...rest } = f;
    return { ...rest, since: Math.max(since, f.since ?? 0) };
  });
}

interface LiveSub {
  filters: Filter[];
  onEvent: (e: Event) => void;
  onEose?: () => void;
  newest: number | null;
  /**
   * When the caller subscribed (Unix seconds): once stored history has arrived (EOSE), catch-up
   * starts no earlier than this minus 900 s, even when nothing was seen. Without it an empty room
   * would re-ask with its original limit and could miss part of a burst sent while offline.
   */
  floor: number | null;
  serial: string | null;
  /** Backoff for re-sending this one subscription after the relay ended it (CLOSED). */
  retryDelay: number;
  retryTimer: unknown;
}

interface Query {
  filters: Filter[];
  events: Event[];
  resolve: (events: Event[], complete: boolean) => void;
  serial: string | null;
}

export type SendResult = { ok: true; duplicate: boolean } | { ok: false; reason: string };

interface Pending {
  event: Event;
  resolve: (r: SendResult) => void;
  timer: unknown;
}

export class Connection {
  private ws: SocketLike | null = null;
  private authed = false;
  private backoff = 0;
  private retryTimer: unknown = null;
  private authTimer: unknown = null;
  private stopped = false;
  private serial = 0;
  private live = new Map<string, LiveSub>();
  private queries = new Set<Query>();
  private pending = new Map<string, Pending>();
  private bySerial = new Map<string, { live?: string; query?: Query }>();
  state: ConnState = "connecting";

  constructor(
    readonly url: string,
    private readonly signer: Signer,
    private readonly socket: SocketFactory,
    private readonly timers: Timers,
    private readonly events: ConnectionEvents,
  ) {}

  start(): void {
    this.stopped = false;
    this.open();
  }

  stop(): void {
    this.stopped = true;
    this.setState("stopped");
    this.timers.clearTimeout(this.retryTimer);
    this.drop();
    for (const q of this.queries) q.resolve(q.events, false);
    this.queries.clear();
    for (const p of this.pending.values()) {
      this.timers.clearTimeout(p.timer);
      p.resolve({ ok: false, reason: "The page stopped." });
    }
    this.pending.clear();
  }

  private setState(s: ConnState, why?: string): void {
    this.state = s;
    this.events.state(s, why);
  }

  private open(): void {
    if (this.stopped) return;
    this.setState("connecting");
    let ws: SocketLike;
    try {
      ws = this.socket(this.url);
    } catch (e) {
      return this.lost("Could not connect to the relay (" + String(e) + ").");
    }
    this.ws = ws;
    this.authed = false;
    ws.onmessage = (ev) => {
      if (this.ws === ws) this.onMessage(ev.data);
    };
    ws.onclose = () => {
      if (this.ws === ws) this.lost("The relay closed the connection.");
    };
    ws.onerror = () => {
      if (this.ws === ws) this.lost("Could not connect to the relay.");
    };
    // The relay asks at once; one that never does is treated as down.
    this.authTimer = this.timers.setTimeout(() => {
      if (this.ws === ws && !this.authed) this.lost("The relay did not ask this page to sign in.");
    }, ANSWER_TIMEOUT_MS);
  }

  /** Forget the socket without reacting to its close. */
  private drop(): void {
    const ws = this.ws;
    this.ws = null;
    this.authed = false;
    this.timers.clearTimeout(this.authTimer);
    for (const s of this.live.values()) {
      // A CLOSED retry belongs to the old socket: the next sign-in asks every subscription again.
      this.timers.clearTimeout(s.retryTimer);
      s.retryTimer = null;
      s.serial = null;
    }
    for (const q of this.queries) q.serial = null;
    this.bySerial.clear();
    for (const p of this.pending.values()) this.timers.clearTimeout(p.timer);
    if (ws) {
      ws.onmessage = ws.onclose = ws.onerror = null;
      try {
        ws.close();
      } catch {
        /* already closed */
      }
    }
  }

  private lost(why: string): void {
    this.drop();
    if (this.stopped || this.state === "not-member") return;
    this.setState("offline", why);
    this.backoff = nextBackoff(this.backoff);
    this.timers.clearTimeout(this.retryTimer);
    this.retryTimer = this.timers.setTimeout(() => this.open(), this.backoff);
  }

  private raw(msg: unknown[]): void {
    if (!this.ws) return;
    try {
      this.ws.send(JSON.stringify(msg));
    } catch {
      /* onclose follows */
    }
  }

  private async answerAuth(challenge: string): Promise<void> {
    const ws = this.ws;
    let auth: Event;
    try {
      auth = await this.signer.sign(makeAuthEvent(this.url, challenge));
    } catch (e) {
      // A locked extension: retried with backoff (lost() also does nothing once stopped).
      if (this.ws === ws) this.lost(e instanceof Error ? e.message : String(e));
      return;
    }
    if (this.ws !== ws) return;
    this.authId = auth.id;
    this.raw(["AUTH", auth]);
  }
  private authId: string | null = null;

  private onAuthed(): void {
    this.authed = true;
    this.timers.clearTimeout(this.authTimer);
    this.backoff = 0;
    this.setState("online");
    for (const [id, s] of this.live) this.sendLive(id, s, true);
    for (const q of this.queries) if (q.serial === null) this.sendQuery(q);
    // Same signed events, unchanged ids: the relay stores each once.
    for (const p of this.pending.values()) this.sendPending(p);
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
      void this.answerAuth(msg[1]);
    } else if (type === "OK" && typeof msg[1] === "string") {
      const ok = msg[2] === true;
      const reason = typeof msg[3] === "string" ? msg[3] : "";
      if (msg[1] === this.authId) {
        this.authId = null;
        if (ok) return this.onAuthed();
        if (reason.startsWith(NOT_MEMBER)) {
          this.drop();
          this.setState("not-member", reason);
          return;
        }
        return this.lost(reason || "The relay refused the sign-in.");
      }
      const p = this.pending.get(msg[1]);
      if (!p) return;
      this.timers.clearTimeout(p.timer);
      this.pending.delete(msg[1]);
      // "duplicate:" means it was already stored (relay/handlers/ingest.rs).
      if (ok) p.resolve({ ok: true, duplicate: reason.startsWith("duplicate:") });
      else p.resolve({ ok: false, reason: reason || "The relay refused the message." });
    } else if (type === "EVENT" && typeof msg[1] === "string") {
      const target = this.bySerial.get(msg[1]);
      const ev = msg[2] as Event;
      if (!target || !verifies(ev)) return;
      if (target.query) target.query.events.push(ev);
      if (target.live) {
        const s = this.live.get(target.live);
        if (!s) return;
        if (typeof ev.created_at === "number" && (s.newest === null || ev.created_at > s.newest)) s.newest = ev.created_at;
        s.onEvent(ev);
      }
    } else if ((type === "EOSE" || type === "CLOSED") && typeof msg[1] === "string") {
      const target = this.bySerial.get(msg[1]);
      if (!target) return;
      if (target.query) {
        this.bySerial.delete(msg[1]);
        this.queries.delete(target.query);
        if (type === "EOSE") this.raw(["CLOSE", msg[1]]);
        target.query.resolve(target.query.events, type === "EOSE");
      } else if (target.live) {
        const s = this.live.get(target.live);
        if (type === "CLOSED") {
          this.bySerial.delete(msg[1]);
          if (!s) return;
          s.serial = null;
          const reason = typeof msg[2] === "string" ? msg[2] : "";
          // Not signed in any more (a relay restart): start over on a fresh connection.
          if (reason.startsWith("auth-required")) return this.lost("The relay asked this page to sign in again.");
          // Anything else (a read error, a limit) ends only this subscription: ask again on its own
          // backoff, without dropping the others or looping the connection.
          const id = target.live;
          s.retryDelay = nextBackoff(s.retryDelay);
          this.timers.clearTimeout(s.retryTimer);
          s.retryTimer = this.timers.setTimeout(() => {
            if (this.live.get(id) === s && s.serial === null) this.sendLive(id, s, true);
          }, s.retryDelay);
          return;
        }
        if (s) {
          s.retryDelay = 0;
          if (s.floor !== null && (s.newest === null || s.newest < s.floor)) s.newest = s.floor;
        }
        s?.onEose?.();
      }
    }
  }

  private sendLive(id: string, s: LiveSub, catchUp: boolean): void {
    if (!this.authed) return;
    if (s.serial) {
      this.raw(["CLOSE", s.serial]);
      this.bySerial.delete(s.serial);
    }
    s.serial = "l" + ++this.serial;
    this.bySerial.set(s.serial, { live: id });
    this.raw(["REQ", s.serial, ...(catchUp ? catchUpFilters(s.filters, s.newest) : s.filters)]);
  }

  private sendQuery(q: Query): void {
    // Asked again after a reconnect: start from nothing, not on top of a half-read answer.
    q.events = [];
    q.serial = "q" + ++this.serial;
    this.bySerial.set(q.serial, { query: q });
    this.raw(["REQ", q.serial, ...q.filters]);
  }

  private sendPending(p: Pending): void {
    this.timers.clearTimeout(p.timer);
    this.raw(["EVENT", p.event]);
    // No answer: the connection is treated as dead; the event goes again after the reconnect.
    p.timer = this.timers.setTimeout(() => {
      if (this.pending.has(p.event.id)) this.lost("The relay did not answer in time.");
    }, ANSWER_TIMEOUT_MS);
  }

  /** A live subscription under a name of the caller's; subscribing again under the same name replaces it. */
  subscribe(id: string, filters: Filter[], onEvent: (e: Event) => void, onEose?: () => void, floor: number | null = null): void {
    this.unsubscribe(id);
    const s: LiveSub = { filters, onEvent, onEose, newest: null, floor, serial: null, retryDelay: 0, retryTimer: null };
    this.live.set(id, s);
    this.sendLive(id, s, false);
  }

  unsubscribe(id: string): void {
    const s = this.live.get(id);
    if (!s) return;
    this.live.delete(id);
    this.timers.clearTimeout(s.retryTimer);
    if (s.serial) {
      this.bySerial.delete(s.serial);
      this.raw(["CLOSE", s.serial]);
    }
  }

  /** Stored events until EOSE. Waits for a connection; a dropped one asks again after the reconnect. */
  query(filters: Filter[], incomplete?: () => void): Promise<Event[]> {
    if (this.stopped) { incomplete?.(); return Promise.resolve([]); }
    return new Promise((resolve) => {
      const q: Query = { filters, events: [], resolve: (events, complete) => { if (!complete) incomplete?.(); resolve(events); }, serial: null };
      this.queries.add(q);
      if (this.authed) this.sendQuery(q);
    });
  }

  /** Resolves only with the relay's answer; until then the event is re-sent on every reconnect. */
  publish(event: Event): Promise<SendResult> {
    if (this.stopped) return Promise.resolve({ ok: false, reason: "The page stopped." });
    const prior = this.pending.get(event.id);
    if (prior) return new Promise((resolve) => {
      const was = prior.resolve;
      prior.resolve = (r) => {
        was(r);
        resolve(r);
      };
    });
    return new Promise((resolve) => {
      const p: Pending = { event, resolve, timer: null };
      this.pending.set(event.id, p);
      if (this.authed) this.sendPending(p);
    });
  }

  /** Reconnect now (a person pressed Retry, or the page came back online). */
  retryNow(): void {
    if (this.stopped || this.state === "online" || this.state === "not-member") return;
    this.timers.clearTimeout(this.retryTimer);
    this.drop();
    this.open();
  }
}
