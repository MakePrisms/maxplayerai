/**
 * Fakes for the account page's tests: a signup service that checks NIP-98 the way the real one does
 * (crates/maxplayer-registration/src/nip98.rs), a relay that refuses non-members at sign-in, and an
 * Env on a happy-dom window. Nothing here touches the network.
 */
import { Window } from "happy-dom";
import { IDBFactory } from "fake-indexeddb";
import { verifyEvent, type Event } from "nostr-tools/pure";
import { sha256 } from "@noble/hashes/sha2.js";
import { bytesToHex } from "@noble/hashes/utils.js";
import type { Env } from "../src/app.ts";
import type { ChatEnv } from "../src/chat.ts";
import type { SocketLike } from "../src/relay.ts";
import type { RelayMember } from "../src/api.ts";
import type { MediaEnv, XhrLike } from "../src/media.ts";

export const REG = "https://relay.maxplayer.ai";
export const RELAY = "wss://relay.maxplayer.ai";
export const VERSIONS = "https://www.maxplayer.ai/legal/versions.json";
export const RELAY_SELF = "c".repeat(64);
export const CHANNEL = "0b5a1c2e-3f4d-4a5b-8c6d-7e8f9a0b1c2d";
export const TOKEN = "AbC-dEf_0123456789abcdefghijklmnopqrstuvwxy";

export interface Call { path: string; method: string; body: any; pubkey: string; href: string }

export class FakeService {
  linked = new Map<string, { label: string; email: string; member: RelayMember }>();
  pendingCode = new Map<string, { code: string; label: string; email: string }>();
  calls: Call[] = [];
  /** What /account/status reports after a confirm, in order, then the last one repeats. */
  memberAfterConfirm: RelayMember[] = ["pending", "added"];
  joinError: { status: number; error: string; message: string } | null = null;
  relaySelf = RELAY_SELF;
  /** Requests to a held path wait until its release() is called. */
  private holds = new Map<string, Promise<void>>();
  hold(path: string): () => void {
    let release!: () => void;
    this.holds.set(path, new Promise<void>((r) => (release = r)));
    return () => {
      this.holds.delete(path);
      release();
    };
  }
  constructor(readonly relay: FakeRelay, private readonly href: () => string) {}

  private verify(header: string | null, url: string, method: string, body: Uint8Array | null): string {
    if (!header?.startsWith("Nostr ")) throw [401, "missing_auth"];
    const ev = JSON.parse(new TextDecoder().decode(Uint8Array.from(atob(header.slice(6)), (c) => c.charCodeAt(0)))) as Event;
    if (ev.kind !== 27235 || !verifyEvent({ ...ev })) throw [401, "bad_signature"];
    const tag = (k: string) => ev.tags.filter((t) => t[0] === k);
    if (tag("u").length !== 1 || tag("u")[0]![1] !== url) throw [401, "url_mismatch"];
    if (tag("method")[0]?.[1] !== method) throw [401, "method_mismatch"];
    if (body && body.length) {
      if (tag("payload")[0]?.[1] !== bytesToHex(sha256(body))) throw [401, "payload_mismatch"];
    }
    if (tag("nonce").length !== 1) throw [401, "nonce"];
    return ev.pubkey;
  }

  fetch = async (input: string, init: RequestInit): Promise<Response> => {
    if (input === VERSIONS) return json(200, { current: { terms: "20261123", privacy: "20261123" }, terms: ["20261123"], privacy: ["20261123"] });
    if (input === "https://relay.maxplayer.ai" && (init.headers as Record<string, string>)?.accept === "application/nostr+json") return json(200, { name: "test", self: this.relaySelf });
    if (input === "/account/team/invite" && init.mode === "same-origin" && init.redirect === "error" && init.credentials === "omit") {
      input = REG + input;
    } else if (input.endsWith("/account/team/invite")) throw new Error("invite must use the site rewrite");
    if (!input.startsWith(REG + "/account/")) throw new Error("unexpected fetch " + input);
    const path = input.slice(REG.length);
    await this.holds.get(path);
    const method = init.method ?? "GET";
    const bytes = init.body ? (init.body as Uint8Array) : null;
    let pk: string;
    try {
      pk = this.verify((init.headers as Record<string, string>).authorization ?? null, input, method, bytes);
    } catch (e) {
      const [status, code] = e as [number, string];
      return json(status, { error: code, message: "NIP-98 authorization failed" });
    }
    const body = bytes ? JSON.parse(new TextDecoder().decode(bytes)) : null;
    this.calls.push({ path, method, body, pubkey: pk, href: this.href() });
    const reg = this.linked.get(pk);
    switch (path) {
      case "/account/status": {
        if (!reg) return json(200, { registered: false });
        if (reg.member !== "added" && this.memberAfterConfirm.length > 1) reg.member = this.memberAfterConfirm.shift()!;
        else if (reg.member !== "added") reg.member = this.memberAfterConfirm[0]!;
        if (reg.member === "added") this.relay.members.add(pk);
        return json(200, { registered: true, label: reg.label, email: reg.email, relay_member: reg.member });
      }
      case "/account/link/request":
        if (body.terms_version !== "20261123") return json(400, { error: "unknown_terms_version", message: "unknown terms version" });
        this.pendingCode.set(pk, { code: "482913", label: body.label, email: body.email });
        return json(200, { status: "code_sent", expires_in_secs: 900, max_attempts: 5 });
      case "/account/link/confirm": {
        const p = this.pendingCode.get(pk);
        if (!p) return json(400, { error: "no_pending_code", message: "no code was requested for this key" });
        if (body.code !== p.code) return json(400, { error: "wrong_code", message: "that code is not right", attempts_left: 4 });
        this.linked.set(pk, { label: p.label, email: p.email, member: "pending" });
        return json(200, { status: "linked", label: p.label, relay_member: "pending", first_link: true });
      }
      case "/account/team/invite":
        return json(200, {channel: body.channel, link: "https://www.maxplayer.ai/join/" + TOKEN, expires_at: "2026-12-12T00:00:00Z"});
      case "/account/team/join":
        if (!reg) return json(403, { error: "not_registered", message: "link this key to an email first" });
        if (this.joinError) return json(this.joinError.status, this.joinError);
        if (body.token !== TOKEN) return json(404, { error: "invalid_invite", message: "this invite link is not valid" });
        return json(200, { status: "joined", channel: CHANNEL });
    }
    return json(404, { error: "not_found", message: "no such route" });
  };
}

function json(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
}

/** A relay with NIP-42 sign-in that refuses non-members, and a tiny event store. */
export class FakeRelay {
  members = new Set<string>();
  events: Event[] = [];
  sockets: FakeSocket[] = [];
  published: Event[] = [];
  /** A relay that ignores the authors filter: the page must still check who signed. */
  ignoreAuthors = false;
  /** Answer OK false with this reason for a matching event (a limit, a refused post). */
  refuse: ((ev: Event) => string | null) | null = null;
  /** Store events but send no OK (a lost answer); they stay stored. */
  silent = false;
  /** Every EVENT the page sent, duplicates included. */
  received: Event[] = [];
  reqs: Array<{ id: string; filters: Array<Record<string, any>> }> = [];
  /** Store an event and send it to every open subscription it matches, as the relay does. */
  inject(ev: Event): void {
    if (this.events.some((e) => e.id === ev.id)) return;
    this.events.push(ev);
    for (const s of this.sockets) s.live(ev);
  }
  /** Drop every connection, as a relay restart or a network change does. */
  dropAll(): void {
    for (const s of this.sockets) s.drop();
  }
  open(): FakeSocket[] {
    return this.sockets.filter((s) => s.readyState === 1);
  }
  factory = (url: string): SocketLike => {
    const s = new FakeSocket(this, url);
    this.sockets.push(s);
    return s;
  };
}

export class FakeSocket implements SocketLike {
  readyState = 0;
  onopen: ((ev: unknown) => void) | null = null;
  onmessage: ((ev: { data: unknown }) => void) | null = null;
  onclose: ((ev: unknown) => void) | null = null;
  onerror: ((ev: unknown) => void) | null = null;
  authed: string | null = null;
  challenge = "ch-" + Math.random().toString(36).slice(2);
  subs = new Map<string, Array<Record<string, any>>>();
  constructor(private readonly relay: FakeRelay, readonly url: string) {
    setTimeout(() => {
      this.readyState = 1;
      this.onopen?.({});
      this.emit(["AUTH", this.challenge]);
    }, 0);
  }
  private emit(msg: unknown[]): void {
    setTimeout(() => this.onmessage?.({ data: JSON.stringify(msg) }), 0);
  }
  send(data: string): void {
    const msg = JSON.parse(data) as unknown[];
    if (msg[0] === "AUTH") {
      const ev = msg[1] as Event;
      const tag = (k: string) => ev.tags.find((t) => t[0] === k)?.[1];
      if (ev.kind !== 22242 || !verifyEvent({ ...ev }) || tag("challenge") !== this.challenge || tag("relay") !== this.url) return this.emit(["OK", ev.id, false, "auth-required: bad auth event"]);
      if (!this.relay.members.has(ev.pubkey)) return this.emit(["OK", ev.id, false, "restricted: not a relay member"]);
      this.authed = ev.pubkey;
      return this.emit(["OK", ev.id, true, ""]);
    }
    if (msg[0] === "EVENT") {
      const ev = msg[1] as Event;
      if (this.readyState !== 1) return;
      this.relay.received.push(ev);
      if (!this.authed) return this.emit(["OK", ev.id, false, "auth-required: sign in first"]);
      if (!verifyEvent({ ...ev })) return this.emit(["OK", ev.id, false, "invalid: bad signature"]);
      if (this.relay.events.some((e) => e.id === ev.id)) return this.emit(["OK", ev.id, true, "duplicate: already have this event"]);
      const why = this.relay.refuse?.(ev);
      if (why) return this.emit(["OK", ev.id, false, why]);
      this.relay.published.push(ev);
      this.relay.inject(ev);
      if (this.relay.silent) return;
      return this.emit(["OK", ev.id, true, ""]);
    }
    if (msg[0] === "CLOSE") {
      this.subs.delete(msg[1] as string);
      return;
    }
    if (msg[0] === "REQ") {
      const [, id, ...filters] = msg as [string, string, ...Array<Record<string, any>>];
      this.relay.reqs.push({ id, filters });
      if (!this.authed) return this.emit(["CLOSED", id, "auth-required: sign in first"]);
      const seen = new Set<string>();
      for (const f of filters) {
        const g = this.relay.ignoreAuthors ? { ...f, authors: undefined } : f;
        let hits = this.relay.events.filter((ev) => matches(g, ev)).sort((a, b) => b.created_at - a.created_at || (a.id < b.id ? -1 : 1));
        if (typeof f.limit === "number") hits = hits.slice(0, f.limit);
        for (const ev of hits) {
          if (seen.has(ev.id)) continue;
          seen.add(ev.id);
          this.emit(["EVENT", id, ev]);
        }
      }
      this.emit(["EOSE", id]);
      this.subs.set(id, filters);
    }
  }
  /** Send any raw relay message (a malformed EVENT, a CLOSED) to the page. */
  raw(msg: unknown[]): void {
    this.emit(msg);
  }
  /** End the open subscriptions matching pred with CLOSED, as the relay does on a read error. */
  closeSubs(pred: (filters: Array<Record<string, any>>) => boolean, reason: string): string[] {
    const ids = [...this.subs].filter(([, f]) => pred(f)).map(([id]) => id);
    for (const id of ids) {
      this.subs.delete(id);
      this.emit(["CLOSED", id, reason]);
    }
    return ids;
  }
  /** A new stored event, sent to this socket's open subscriptions. */
  live(ev: Event): void {
    if (this.readyState !== 1 || !this.authed) return;
    for (const [id, filters] of this.subs) {
      if (filters.some((f) => matches({ ...f, limit: undefined, until: undefined }, ev))) this.emit(["EVENT", id, ev]);
    }
  }
  drop(): void {
    if (this.readyState === 3) return;
    this.readyState = 3;
    this.subs.clear();
    setTimeout(() => this.onclose?.({}), 0);
  }
  close(): void {
    this.readyState = 3;
    this.subs.clear();
  }
}

function matches(f: Record<string, any>, ev: Event): boolean {
  if (f.kinds && !f.kinds.includes(ev.kind)) return false;
  if (f.authors && !f.authors.includes(ev.pubkey)) return false;
  if (typeof f.since === "number" && ev.created_at < f.since) return false;
  if (typeof f.until === "number" && ev.created_at > f.until) return false;
  for (const [k, v] of Object.entries(f)) {
    if (k.startsWith("#")) {
      const vals = ev.tags.filter((t) => t[0] === k.slice(1)).map((t) => t[1]);
      if (!(v as string[]).some((x) => vals.includes(x))) return false;
    }
  }
  return true;
}

export interface Harness {
  window: Window;
  env: Env;
  relay: FakeRelay;
  service: FakeService;
  downloads: Array<{ name: string; text: string }>;
  copied: string[];
  credentials: Array<{ id: string; password: string }>;
  confirmAnswer: { value: boolean };
  navigated: string[];
  idb: IDBFactory;
  root: HTMLElement;
  text(): string;
  q<T extends Element = HTMLElement>(sel: string): T;
  qa(sel: string): Element[];
  blossom: FakeBlossom;
  media: FakeMedia;
  /** Every URL the chat page fetched. */
  fetched: string[];
  button(text: string): HTMLButtonElement;
  until(cond: () => boolean, what: string, ms?: number): Promise<void>;
  screen(): string;
}

export function harness(opts: { url?: string; idb?: IDBFactory; nostr?: () => any; session?: Storage } = {}): Harness {
  const window = new Window({ url: opts.url ?? "https://account.maxplayer.ai/" });
  const doc = window.document as unknown as Document;
  doc.body.innerHTML = '<main id="app"></main>';
  const root = doc.getElementById("app")!;
  const relay = new FakeRelay();
  const service = new FakeService(relay, () => window.location.href);
  const downloads: Array<{ name: string; text: string }> = [];
  const copied: string[] = [];
  const credentials: Array<{ id: string; password: string }> = [];
  const confirmAnswer = { value: true };
  const navigated: string[] = [];
  let clock = 1_796_900_000_000;
  const idb = opts.idb ?? new IDBFactory();
  const env: Env = {
    doc,
    root,
    location: window.location as unknown as Location,
    history: window.history as unknown as History,
    session: opts.session ?? (window.sessionStorage as unknown as Storage),
    local: window.localStorage as unknown as Storage,
    idb,
    fetch: service.fetch,
    socket: relay.factory,
    nostr: opts.nostr ?? (() => undefined),
    copy: async (t) => {
      copied.push(t);
      return true;
    },
    download: (name, text) => downloads.push({ name, text }),
    storeCredential: async (id, password) => {
      credentials.push({ id, password });
    },
    sleep: async (ms) => {
      clock += ms;
      await new Promise((r) => setTimeout(r, 0));
    },
    now: () => clock,
    confirm: () => confirmAnswer.value,
    navigate: (path) => {
      navigated.push(path);
    },
    relayUrl: RELAY,
    registrationUrl: REG,
    versionsUrl: VERSIONS,
  };
  const blossom = new FakeBlossom();
  const h: Harness = {
    window, env, relay, service, downloads, copied, credentials, confirmAnswer, navigated, idb, root, blossom, media: new FakeMedia(blossom), fetched: [],
    text: () => root.textContent ?? "",
    q: <T extends Element = HTMLElement>(sel: string) => {
      const el = root.querySelector(sel);
      if (!el) throw new Error(`no ${sel} on screen "${h.screen()}": ${h.text().slice(0, 300)}`);
      return el as unknown as T;
    },
    qa: (sel) => [...root.querySelectorAll(sel)] as unknown as Element[],
    button: (text) => {
      const b = [...root.querySelectorAll("button, a.btn")].find((x) => x.textContent?.trim() === text || x.getAttribute("aria-label") === text);
      if (!b) throw new Error(`no button "${text}" on screen "${h.screen()}"`);
      return b as unknown as HTMLButtonElement;
    },
    until: async (cond, what, ms = 3000) => {
      const end = Date.now() + ms;
      while (!cond()) {
        if (Date.now() > end) throw new Error(`timed out waiting for ${what}; screen "${h.screen()}": ${h.text().slice(0, 400)}`);
        await new Promise((r) => setTimeout(r, 2));
      }
    },
    screen: () => root.querySelector("h1")?.textContent ?? "",
  };
  return h;
}

/** Fill an input the way a person does: set the value and fire input. */
export function type(el: Element, value: string): void {
  (el as HTMLInputElement).value = value;
  el.dispatchEvent(new (el.ownerDocument!.defaultView as any).Event("input", { bubbles: true }));
}

export function submit(form: Element): Event & { defaultPrevented: boolean } {
  const W = form.ownerDocument!.defaultView as any;
  const ev = new W.Event("submit", { bubbles: true, cancelable: true });
  form.dispatchEvent(ev);
  return ev;
}

/** The chat page's Env on the same window, storage and fakes as h. Timers run 50x fast. */
export function chatEnv(h: Harness, opts: { inviteKey?: string } = {}): ChatEnv & { timersFired: number } {
  const env = {
    doc: h.env.doc,
    root: h.root,
    location: h.env.location,
    history: h.env.history,
    session: h.env.session,
    local: h.env.local,
    idb: h.idb,
    // The relay's /media/ goes to the Blossom fake; everything else to the service (which refuses strangers).
    fetch: (u: string, i: RequestInit) => {
      h.fetched.push(u);
      return u.startsWith(REG + "/media/") ? h.blossom.fetch(u, i) : h.service.fetch(u, i);
    },
    socket: h.relay.factory,
    nostr: h.env.nostr,
    media: h.media as MediaEnv,
    timersFired: 0,
    timers: {
      setTimeout: (f: () => void, ms: number) => setTimeout(() => {
        env.timersFired++;
        f();
      }, Math.ceil(ms / 50)),
      clearTimeout: (t: unknown) => clearTimeout(t as ReturnType<typeof setTimeout>),
    },
    sleep: h.env.sleep,
    confirm: h.env.confirm,
    navigate: h.env.navigate,
    now: () => h.env.now(),
    relayUrl: RELAY,
    inviteKey: opts.inviteKey,
  };
  return env;
}
// ---------------------------------------------------------------- media (docs/specs/web-chat-attachments.md)

/** The relay's Blossom endpoints: PUT /upload and GET /media/<x>.<ext>, strict kind 24242 checked as the relay does. */
export class FakeBlossom {
  blobs = new Map<string, { bytes: Uint8Array; type: string }>();
  uploads: Array<{ x: string; type: string; bytes: Uint8Array; contentType: string }> = [];
  gets: string[] = [];
  /** Instead of storing an upload: a refusal, or a network failure. */
  refuseUpload: ((x: string) => { status: number; body: string } | "network" | null) | null = null;
  /** Report half the upload, then wait for release(). */
  holdUploads = false;
  private heldUploads: Array<() => void> = [];
  releaseUploads(): void {
    const held = this.heldUploads;
    this.heldUploads = [];
    for (const r of held) r();
  }
  /** Serve these bytes instead of the stored ones (a hash mismatch). */
  tamper = new Map<string, Uint8Array>();
  /** Change the descriptor the relay answers with. */
  descriptor: ((d: Record<string, unknown>) => Record<string, unknown>) | null = null;
  /** The upload's answer comes from here instead (XHR followed a redirect). */
  redirectUploadTo: string | null = null;
  /** Hold GETs until releaseGets(); counts how many run at once. */
  holdGets = false;
  private heldGets: Array<() => void> = [];
  activeGets = 0;
  maxActiveGets = 0;
  releaseGets(): void {
    const held = this.heldGets;
    this.heldGets = [];
    for (const r of held) r();
  }
  authFailures: string[] = [];

  /** A blob another member uploaded. */
  put(bytes: Uint8Array, type: string): string {
    const x = bytesToHex(sha256(bytes));
    this.blobs.set(x, { bytes, type });
    return x;
  }

  /** Strict NIP-FI: kind 24242, content "<Verb> <x>", one t, x, server, expiration = created_at + 55, a valid signature. */
  checkAuth(header: string | undefined, verb: "upload" | "get", x: string): boolean {
    try {
      if (!header?.startsWith("Nostr ")) throw new Error("no auth");
      const ev = JSON.parse(new TextDecoder().decode(Uint8Array.from(atob(header.slice(6)), (c) => c.charCodeAt(0)))) as Event;
      const one = (k: string) => {
        const t = ev.tags.filter((t) => t[0] === k);
        if (t.length !== 1) throw new Error("tag " + k);
        return t[0]![1];
      };
      if (ev.kind !== 24242 || !verifyEvent({ ...ev })) throw new Error("bad event");
      if (ev.content !== (verb === "upload" ? "Upload " : "Get ") + x) throw new Error("content");
      if (one("t") !== verb || one("x") !== x || one("server") !== "relay.maxplayer.ai") throw new Error("tags");
      if (Number(one("expiration")) !== ev.created_at + 55) throw new Error("expiration");
      return true;
    } catch (e) {
      this.authFailures.push(String(e));
      return false;
    }
  }

  private mime(bytes: Uint8Array): string {
    const s = new TextDecoder().decode(bytes.subarray(0, 5));
    if (s === "%PDF-") return "application/pdf";
    if (bytes[0] === 0x89 && s.slice(1, 4) === "PNG") return "image/png";
    if (bytes[0] === 0xff && bytes[1] === 0xd8) return "image/jpeg";
    if (s.startsWith("GIF")) return "image/gif";
    if (new TextDecoder().decode(bytes.subarray(8, 12)) === "WEBP") return "image/webp";
    if (new TextDecoder().decode(bytes.subarray(4, 8)) === "ftyp") return "video/mp4";
    return "application/octet-stream";
  }

  fetch = async (url: string, init: RequestInit): Promise<Response> => {
    const m = url.match(/^https:\/\/relay\.maxplayer\.ai\/media\/([0-9a-f]{64})(\.thumb)?\.([a-z0-9]+)$/);
    if (!m) throw new Error("unexpected media fetch " + url);
    this.gets.push(url);
    if (init.redirect !== "error" || init.credentials !== "omit") throw new Error("media fetch must not follow redirects or send cookies");
    if (!this.checkAuth((init.headers as Record<string, string>)?.authorization, "get", m[1]!)) return new Response(JSON.stringify({ error: "auth failed" }), { status: 401 });
    this.activeGets++;
    this.maxActiveGets = Math.max(this.maxActiveGets, this.activeGets);
    try {
      if (this.holdGets) await new Promise<void>((r) => this.heldGets.push(r));
      const blob = this.blobs.get(m[1]! + (m[2] ?? ""));
      if (!blob) return new Response(JSON.stringify({ error: "not found" }), { status: 404 });
      const bytes = (!m[2] && this.tamper.get(m[1]!)) || blob.bytes;
      return new Response(bytes as BodyInit, { status: 200, headers: { "content-type": blob.type } });
    } finally {
      this.activeGets--;
    }
  };

  xhr = (): XhrLike => {
    const self = this;
    const headers: Record<string, string> = {};
    let target = "";
    const x: XhrLike = {
      status: 0, responseText: "", responseURL: "", timeout: 0,
      upload: { onprogress: null }, onload: null, onerror: null, onabort: null, ontimeout: null,
      open(method: string, url: string) {
        if (method !== "PUT" || url !== "https://relay.maxplayer.ai/upload") throw new Error("unexpected upload " + method + " " + url);
        target = url;
      },
      setRequestHeader(k: string, v: string) {
        headers[k.toLowerCase()] = v;
      },
      abort() {
        x.onabort?.();
      },
      send(body: Blob) {
        void (async () => {
          const bytes = new Uint8Array(await body.arrayBuffer());
          const hash = bytesToHex(sha256(bytes));
          (x as { responseURL: string }).responseURL = self.redirectUploadTo ?? target;
          const answer = (status: number, json: unknown) => {
            (x as { status: number }).status = status;
            (x as { responseText: string }).responseText = JSON.stringify(json);
            x.onload?.();
          };
          if (!target) throw new Error("send before open");
          const refusal = self.refuseUpload?.(hash) ?? null;
          if (refusal === "network") return x.onerror?.();
          x.upload.onprogress?.({ loaded: Math.floor(bytes.length / 2), total: bytes.length, lengthComputable: true });
          if (self.holdUploads) await new Promise<void>((r) => self.heldUploads.push(r));
          if (refusal) {
            (x as { status: number }).status = refusal.status;
            (x as { responseText: string }).responseText = refusal.body;
            return x.onload?.();
          }
          if (headers["x-sha-256"] !== hash) return answer(400, { error: "x-sha-256 does not match the body" });
          if (!self.checkAuth(headers.authorization, "upload", hash)) return answer(401, { error: "auth failed" });
          x.upload.onprogress?.({ loaded: bytes.length, total: bytes.length, lengthComputable: true });
          const type = self.mime(bytes);
          self.blobs.set(hash, { bytes, type });
          self.uploads.push({ x: hash, type, bytes, contentType: headers["content-type"] ?? "" });
          const ext = type === "application/pdf" ? "pdf" : type === "image/png" ? "png" : type === "image/jpeg" ? "jpg" : type === "image/webp" ? "webp" : type === "video/mp4" ? "mp4" : "bin";
          let d: Record<string, unknown> = { url: "https://relay.maxplayer.ai/media/" + hash + "." + ext, sha256: hash, size: bytes.length, type, uploaded: 1 };
          if (type.startsWith("image/")) Object.assign(d, { dim: "4x3", blurhash: "LEHV6nWB2yk8pyo0adR*.7kCMdnj" });
          if (self.descriptor) d = self.descriptor(d);
          answer(200, d);
        })();
      },
    };
    return x;
  };
}

/** The browser parts of MediaEnv: blob: URLs recorded with their blobs, rotation recorded, previews visible at once. */
export class FakeMedia implements MediaEnv {
  urls = new Map<string, Blob>();
  revoked: string[] = [];
  saved: Array<{ name: string; blob: Blob }> = [];
  blurs: string[] = [];
  /** maxPixels of every rotate() call. */
  rotated: number[] = [];
  /** rotate() gives nothing (toBlob returned null). */
  cannotRotate = false;
  /** What rotate() returns; the input as it is when unset. */
  rotateTo: Uint8Array | null = null;
  /** Previews wait for show() instead of appearing at once. */
  lazy = false;
  private waiting: Array<() => void> = [];
  private n = 0;
  constructor(private readonly blossom: FakeBlossom) {}
  xhr(): XhrLike {
    return this.blossom.xhr();
  }
  createObjectURL(b: Blob): string {
    const u = "blob:https://account.maxplayer.ai/" + ++this.n;
    this.urls.set(u, b);
    return u;
  }
  revokeObjectURL(u: string): void {
    this.revoked.push(u);
  }
  async rotate(b: Blob, maxPixels: number): Promise<Blob | null> {
    this.rotated.push(maxPixels);
    if (this.cannotRotate) return null;
    return new Blob([this.rotateTo ? (this.rotateTo as BlobPart) : await b.arrayBuffer()], { type: "image/jpeg" });
  }
  /** Visibility watches cancelled before they fired. */
  cancelled = 0;
  whenVisible(_el: Element, cb: () => void): () => void {
    if (!this.lazy) {
      cb();
      return () => undefined;
    }
    this.waiting.push(cb);
    return () => {
      const i = this.waiting.indexOf(cb);
      if (i < 0) return;
      this.waiting.splice(i, 1);
      this.cancelled++;
    };
  }
  /** Watches still waiting to be scrolled into view. */
  get watching(): number {
    return this.waiting.length;
  }
  /** Scroll everything into view. */
  show(): void {
    const w = this.waiting;
    this.waiting = [];
    for (const cb of w) cb();
  }
  blurhash(_c: HTMLCanvasElement, hash: string): boolean {
    this.blurs.push(hash);
    return true;
  }
  save(_doc: Document, blob: Blob, name: string): void {
    this.saved.push({ name, blob });
  }
}
