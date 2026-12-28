/**
 * The chat page, app.maxplayer.ai/chat (spec §5.1–§5.4, PR 2b): the teams this key is in, each
 * team's messages live from the relay, names, send and leave. It shares the account page's key
 * (same origin, same IndexedDB) and uses signed registration calls for first-team setup: without a key, or with a key
 * the relay does not know yet, it sends the person to / and comes back after signup.
 * Everything is injected through ChatEnv so tests can run the real page against fakes.
 */
import type { WindowNostr } from "nostr-tools/nip07";
import type { Event } from "nostr-tools/pure";
import type { Filter } from "nostr-tools/filter";
import { CHAT_PATH, RETURN_KEY, REGISTRATION_URL } from "./config.ts";
import { CATCH_UP_SECS, Connection, type ConnState, type Timers } from "./connection.ts";
import { Community, LIVE_SECONDS, SELLER } from "./community.ts";
import { clear, h, type Child } from "./dom.ts";
import { PENDING_JOIN_KEY, SKIP_STARTER_KEY } from "./invite.ts";
import { ownWebTeam, MARKER, MANUAL, teamTemplate, ConnectCard, starterId, starterTemplate } from "./starter.ts";
import { normalizeTeamName } from "./label.ts";
import { TeamApi } from "./team-api.ts";
import type { FetchLike } from "./signed-call.ts";
import { npubOf } from "./keys.ts";
import { relaySelf, type SocketFactory } from "./relay.ts";
import { ExtensionError, extensionSigner, localSigner, type Signer } from "./signer.ts";
import { accountSkeleton, chatSkeleton, composerSkeleton, EXPERT_OFFER_COPY, starterSkeleton, messagesSkeleton, roomHeadSkeleton, teamRowsSkeleton } from "./skeleton.ts";
import { hintChat } from "./menu.ts";
import type { ChatPush, PushContext } from "./chat-push.ts";
import { KeyStore, pushState } from "./store.ts";
import { allowedTypes, settingTemplate, type Class } from "./attachments.ts";
import { Files, type Picked } from "./chat-files.ts";
import type { MediaEnv } from "./media.ts";
import { browserMedia } from "./media-browser.ts";
import {
  addressed, answerBody, answerPrefix, communityHandles, EXPERT_TAG, EXPERTS, ExpertError, ExpertSession, handleFor, HEARTBEAT_KIND, readRoster, rosterAddress,
  rosterTemplate, splitAnswer, teamRoster, type Answer, type Expert, type ExpertPort, type Phase, type RosterAction, type SessionState,
} from "./expert.ts";
import {
  memberList, CHANNEL_METADATA_KIND, INVITE_PUBKEY, isTeamMessage, leaveTemplate, MAX_TEXT_CHARS, MEMBER_LIST_KIND, MEMBER_EVENT_KINDS,
  MEMBER_ADDED_NOTICE_KIND, MEMBER_REMOVED_NOTICE_KIND, messageTemplate, profileNames, teamList, teamMetadata, validText, candidateChannels, removedChannels,
  type TeamEntry,
} from "./teams.ts";

const DISCONNECTED = "Disconnected. Reconnecting…";

export interface ChatEnv {
  standalone?: boolean;
  push?: (ctx: PushContext) => Pick<ChatPush, "button" | "show" | "stop" | "opened" | "teamsDiscovered" | "updateFocus">;
  install?: HTMLButtonElement;
  doc: Document;
  root: HTMLElement;
  location: { hash: string; pathname: string; search: string };
  history: { replaceState(data: unknown, unused: string, url?: string | null): void };
  session: Storage;
  local: Storage;
  idb: IDBFactory;
  /** Relay information and signed onboarding requests. */
  fetch: FetchLike;
  socket: SocketFactory;
  nostr(): WindowNostr | undefined;
  timers: Timers;
  sleep(ms: number): Promise<void>;
  confirm(question: string): boolean;
  navigate(path: string): void;
  now(): number;
  relayUrl: string;
  registrationUrl?: string;
  /** maxplayer-team INVITE_PUBKEY, or a test deployment's own invite key. */
  inviteKey?: string;
  /** Tests only: the expert catalog (default EXPERTS) and the privacy service key. */
  experts?: Expert[];
  serviceKey?: string;
  /** Uploads, previews and downloads (media.ts); the browser's by default. */
  media?: MediaEnv;
  /** The preview cache's budget in bytes (tests make it small to see eviction). */
  previewBytes?: number;
  /** Downloads over this many bytes run one at a time (tests make it small). */
  largeDownloadBytes?: number;
}

/** Teams opened in this browser; a listed team not in here is a pending invite (spec §5.2). */
export const OPENED_KEY = "maxplayer-chat.opened";
/** Per team, the created_at of the newest message the person has seen here. */
export const READ_KEY = "maxplayer-chat.read";
export const PAGE_SIZE = 50;
/**
 * localStorage, per key: the experts added to each team here ({channel: [expert id]}). The team's
 * roster lines decide (expert.ts teamRoster); this list only stands in for an expert that has none.
 */
export const EXPERTS_KEY = "maxplayer-chat.experts";
/** localStorage prefix of each (key, team, expert) session job (expert.ts SessionState). */
export const EXPERT_SESSION_KEY = "maxplayer-expert";
/** Same-origin path vercel.json rewrites to the relay's private job API (fixed destination). */
export const PRIVATE_JOBS_PATH = "/api/jobs/private/";
/** Filters per REQ when asking for every team's newest message; relays cap a REQ's filter count. */
const FILTERS_PER_REQ = 10;
/** Channels named per live subscription; the relay refuses a REQ naming more than 2048. */
export const CHANNELS_PER_SUB = 500;
const AUTHORS_PER_REQ = 500;

type Outgoing = { event: Event; state: "pending" } | { event: Event; state: "failed"; reason: string };

/** A question on its way to an expert, shown under the messages until its answer is posted. */
interface Ask { expert: Expert; text: string; phase: Phase | "waiting" | "error"; error?: string }

const ASK_LABEL: Record<Phase | "waiting", string> = {
  waiting: "Waiting for your earlier question…",
  sending: "Sending your question privately…",
  claimed: "Picked up your question…",
  thinking: "Thinking…",
  checking: "Running the safety check…",
};

interface Room {
  channel: string;
  messages: Map<string, Event>;
  outgoing: Map<string, Outgoing>;
  oldest: number | null;
  loadedHistory: boolean;
  noOlder: boolean;
  loadingOlder: boolean;
  /** The newest message row on screen, for appending a live one without a rebuild. */
  lastShown: Event | null;
}

/** "npub1" and the next 8 characters: enough to tell keys apart, short enough for a name column. */
export function shortNpub(pubkey: string): string {
  return npubOf(pubkey).slice(0, 13) + "…";
}

/**
 * Invisible format characters (bidi controls, zero-width, soft hyphen, BOM): the CLI's
 * display_text escapes them (maxplayer-team visual_format), so a right-to-left override cannot
 * make "moc.elpmaxe" read as a different domain or reorder a message. Shown here as \u{202e}.
 */
const FORMAT = /[\u00ad\u061c\u180e\u200b-\u200f\u202a-\u202e\u2060-\u2064\u2066-\u206f\ufeff\ufff9-\ufffb]/gu;
export function visibleText(text: string): string {
  return text.replace(FORMAT, (c) => "\\u{" + c.codePointAt(0)!.toString(16) + "}");
}
// A link ends at whitespace, quotes, angle brackets, controls and any invisible format character.
const URL_RE = /https:\/\/[^\s<>"'\u0000-\u001f\u007f\u00ad\u061c\u180e\u200b-\u200f\u202a-\u202e\u2060-\u2064\u2066-\u206f\ufeff\ufff9-\ufffb]+/gu;
const TRAILING = /[.,;:!?)\]}'"]+$/;

type HandleRoles = ReadonlyMap<string, "member" | "expert">;

/** Style known handles in plain text only. Never parse HTML or change link targets. */
export function renderText(doc: Document, text: string, roles?: HandleRoles): Node[] {
  const out: Node[] = [];
  const plain = (part: string) => {
    let pos = 0;
    if (roles?.size && part.includes("@")) {
      for (const m of part.matchAll(/(?:^|[\s(])@([\w-]+)/g)) {
        const role = roles.get(m[1]!.toLowerCase());
        if (!role) continue;
        const end = m.index! + m[0].length;
        const start = end - m[1]!.length - 1;
        if (start > pos) out.push(doc.createTextNode(visibleText(part.slice(pos, start))));
        const span = doc.createElement("span");
        span.className = "inline-" + role;
        span.textContent = part.slice(start, end);
        out.push(span);
        pos = end;
      }
    }
    if (pos < part.length) out.push(doc.createTextNode(visibleText(part.slice(pos))));
  };
  let last = 0;
  for (const m of text.matchAll(URL_RE)) {
    let url = m[0];
    const trail = url.match(TRAILING)?.[0] ?? "";
    url = url.slice(0, url.length - trail.length);
    const start = m.index!;
    let ok = false;
    try {
      ok = url.length > "https://".length && new URL(url).protocol === "https:";
    } catch {
      ok = false;
    }
    if (!ok) continue;
    if (start > last) plain(text.slice(last, start));
    const a = doc.createElement("a");
    a.href = url;
    a.rel = "noopener noreferrer nofollow";
    a.target = "_blank";
    // Left to right and isolated from the text around it (account.css), whatever that text is.
    a.dir = "ltr";
    a.textContent = url;
    out.push(a);
    last = start + url.length;
  }
  if (last < text.length) plain(text.slice(last));
  return out;
}

function byTime(a: Event, b: Event): number {
  return a.created_at - b.created_at || (a.id < b.id ? -1 : a.id > b.id ? 1 : 0);
}

function chunks<T>(xs: T[], n: number): T[][] {
  const out: T[][] = [];
  for (let i = 0; i < xs.length; i += n) out.push(xs.slice(i, i + n));
  return out;
}

type Mention = { name: string; handle: string; pubkey: string; member: boolean };

type Panel = "teams" | "members" | "experts" | "more" | "files";

export class ChatPage {
  private signer: Signer | null = null;
  /** A key held by this page: experts need it to open their private answers (an extension's cannot). */
  private secretKey: Uint8Array | null = null;
  private me = "";
  private relayKey = "";
  private conn: Connection | null = null;
  private readonly store: KeyStore;
  private push?: ReturnType<NonNullable<ChatEnv["push"]>>;
  private pendingPush?: { team: string; generation: string };
  private pushPreview?: { event: string; scrolled: boolean };
  private readonly inviteKey: string;
  /** Membership (9000/9001/9007/9022), team metadata (39000/39002) and notices, by id. */
  private memberEvents = new Map<string, Event>();
  private profiles = new Map<string, Event>();
  private profileAsked = new Set<string>();
  private names = new Map<string, string>();
  private teams: TeamEntry[] = [];
  private discovered = false;
  private newestMsg = new Map<string, number>();
  private room: Room | null = null;
  private stateLine: HTMLElement | null = null;
  private connState: ConnState = "connecting";
  private disconnectTimer: unknown = null;
  private recomputeTimer: unknown = null;
  private profileTimer: unknown = null;
  private leaving = false;
  /** Teams left here, and when: hidden until the relay's list catches up, or a later add. */
  private left = new Map<string, number>();

  /** Attachments: the composer's files, the files under messages, the team setting (chat-files.ts). */
  private readonly files: Files;

  constructor(private readonly env: ChatEnv) {
    this.store = new KeyStore(env.idb);
    this.inviteKey = env.inviteKey ?? INVITE_PUBKEY;
    this.files = new Files({
      doc: env.doc,
      root: env.root,
      relayUrl: env.relayUrl,
      fetch: env.fetch,
      media: env.media ?? browserMedia(globalThis as unknown as Window & typeof globalThis),
      signer: () => this.signer!,
      now: () => Math.floor(this.env.now() / 1000),
      allowed: (channel) => this.allowed(channel),
      privileged: (channel) => this.privileged(channel),
      turnOn: (channel, types) => this.openSetting(channel, types),
      changed: (channel) => this.refreshSend(channel),
      visible: visibleText,
      previewBytes: env.previewBytes,
      largeDownloadBytes: env.largeDownloadBytes,
    });
  }

  /** Per team, the types its newest relay-signed 39000 allows; the default when it has no attachments tag. */
  private allowedCache = new Map<string, Set<Class>>();
  allowed(channel: string): Set<Class> {
    if (!this.allowedCache.has(channel)) this.allowedCache.set(channel, allowedTypes(teamMetadata([...this.memberEvents.values()], this.relayKey, channel)));
    return this.allowedCache.get(channel)!;
  }

  /** An owner or admin of the team, by the relay's 39002 (setting spec §2.2). */
  privileged(channel: string): boolean {
    const role = this.teams.find((t) => t.channel === channel)?.members.find(([pk]) => pk === this.me)?.[1];
    return role === "owner" || role === "admin";
  }

  private el = <K extends keyof HTMLElementTagNameMap>(tag: K, attrs: Parameters<typeof h>[2] = {}, ...c: Child[]) => h(this.env.doc, tag, attrs, ...c);

  private card(title: string, ...body: Child[]): void {
    clear(this.env.root);
    this.env.root.className = "";
    this.env.root.appendChild(this.el("section", { class: "card" }, this.el("h1", { id: "screen-title" }, title), ...body));
    this.env.doc.title = title + " · Maxplayer chat";
  }

  // ---------------------------------------------------------------- start

  /** The chat page's skeleton, the same as chat.html's first paint (no loading text). */
  private skeleton(): void {
    clear(this.env.root);
    this.env.root.className = "chat-root";
    this.env.root.appendChild(chatSkeleton(this.env.doc));
    this.env.doc.title = "Chat · Maxplayer";
  }

  private resumeStart = (): void => { if (!this.stopped) void this.start(); };

  async start(force = false): Promise<void> {
    const win = this.env.doc.defaultView;
    win?.removeEventListener("online", this.resumeStart);
    if (!force && win?.navigator.onLine === false) {
      win.addEventListener("online", this.resumeStart, { once: true });
      return this.card("You’re offline",
        this.el("p", {}, "Chat will reconnect automatically. Messages need a connection and are not stored in the offline app."),
        this.el("button", { type: "button", class: "btn", onclick: () => void this.start(true) }, "Try again"));
    }
    this.skeleton();
    let key;
    try {
      const epoch = this.env.push ? await pushState(this.env.idb, state => state.epoch) : 0;
      key = await this.store.load();
      this.pushEpoch = epoch;
    } catch (e) {
      return this.card("This browser cannot store a key", this.el("p", {}, "The chat page uses the key kept in this browser's site storage, and the browser refused it (" + String(e) + "). Try a normal window."));
    }
    // No key: the account page makes or signs in to one (spec §2). A key without a backup is fine
    // here; the account page asks for one with a banner that can be dismissed.
    if (!key) hintChat(this.env.doc, false);
    if (!key && this.env.standalone) {
      return this.card("Sign in to Maxplayer Chat",
        this.el("p", {}, "This app has no key yet. On iPhone and iPad, Safari and the installed app can have separate storage."),
        this.el("p", {}, "Choose Sign in on the next screen and use your backup file or secret key. Creating a new account will not restore your teams."),
        this.el("button", { type: "button", class: "btn primary", onclick: () => this.toAccount() }, "Continue to account"));
    }
    if (!key) return this.toAccount();
    if (key.type === "local") {
      this.signer = localSigner(key.secretKey);
      this.secretKey = key.secretKey;
    } else {
      const nostr = await this.waitForExtension();
      if (!nostr) return this.toAccount();
      this.signer = extensionSigner(nostr, key.pubkey);
    }
    this.me = this.signer.pubkey;
    // Same account-scoped prefix as the roster, so sign-out clears the pins too.
    try {
      const saved = JSON.parse(this.env.local.getItem(this.expertsKey() + ":handles") ?? "{}");
      for (const [tag, key] of Object.entries(saved)) {
        if (handleFor(tag) === tag && typeof key === "string" && /^[a-f0-9]{64}$/.test(key)) this.handleOwners.set(tag, key);
      }
    } catch { /* Unavailable storage: keep page-local pins. */ }
    let self: string | null = null;
    try {
      self = await relaySelf(this.env.relayUrl, this.env.fetch);
    } catch {
      self = null;
    }
    if (!self) {
      win?.addEventListener("online", this.resumeStart, { once: true });
      return this.card("Could not reach the relay", this.el("p", {}, "The relay's information page did not answer, so this page cannot tell which team lists to trust. Check your connection and try again."),
        this.el("button", { type: "button", class: "btn", onclick: () => void this.start() }, "Try again"));
    }
    this.relayKey = self;
    this.push = this.env.push?.({
      // Closed first, or a click or Escape in the dialog would close it and lose the focus.
      opening: () => { if (this.panel === "more") this.togglePanel("more"); },
      closed: () => this.header?.querySelector<HTMLElement>("#more-toggle")?.focus(),
      signer: this.signer, relay: this.env.relayUrl.replace(/^ws/, "http").replace(/\/$/, ""),
      epoch: this.pushEpoch, standalone: !!this.env.standalone,
      current: () => this.room?.channel,
      teams: () => {
        const opened = this.opened();
        return this.teams.map(t => t.channel).filter(c => opened.has(c));
      },
      atLatest: () => this.connState === "online" && !!this.room?.loadedHistory && this.pinned,
      navigate: (team, generation) => { void this.openPush(team, generation).catch(() => {}); },
      signedOut: () => { this.stop(); this.card("Account changed", this.el("a", { href: CHAT_PATH }, "Reopen chat")); },
    });
    this.layout();
    this.conn = new Connection(this.env.relayUrl, this.signer, this.env.socket, this.env.timers, { state: (s) => this.onState(s) });
    this.conn.start();
    await this.discover();
    if (!this.stopped) this.addTeam.disabled = false;
    if (!this.stopped) this.loadExperts();
  }

  private async waitForExtension(ms = 1500): Promise<WindowNostr | undefined> {
    for (let waited = 0; ; waited += 100) {
      const n = this.env.nostr();
      if (n || waited >= ms) return n;
      await this.env.sleep(100);
    }
  }

  /** To the account page, which comes back here once the key is saved and linked (§2). */
  private toAccount(): void {
    this.conn?.stop();
    this.env.session.setItem(RETURN_KEY, CHAT_PATH);
    // The account page's skeleton, as index.html starts with: one placeholder across the switch.
    clear(this.env.root);
    this.env.root.className = "";
    this.env.root.appendChild(accountSkeleton(this.env.doc));
    this.env.doc.title = "Maxplayer account";
    this.env.navigate("/");
  }

  private pushEpoch = 0;
  private wasOnline = false;

  private onState(s: ConnState): void {
    // Back online after a gap: roster lines older than the room's catch-up window would be missed.
    const back = s === "online" && this.wasOnline && this.connState !== "online";
    this.connState = s;
    if (s === "online" && this.discovered && this.pendingPush) {
      const { team, generation } = this.pendingPush;
      void this.openPush(team, generation).catch(() => {});
    }
    this.push?.updateFocus();
    if (this.env.standalone && this.room) this.refreshSend(this.room.channel);
    if (s === "online" && !this.wasOnline) {
      this.wasOnline = true;
      hintChat(this.env.doc, true);
    }
    if (s === "not-member") hintChat(this.env.doc, false);
    if (back && this.room) void this.loadRoster(this.room.channel);
    // One grace period per outage, including the initial connection. Retries don't restart it.
    if (s === "connecting" || s === "offline") {
      return this.startDisconnectGrace();
    }
    this.cancelDisconnectGrace();
    if (this.stateLine) {
      this.stateLine.hidden = true;
      this.stateLine.textContent = "";
    }
    if (s === "not-member") return this.toAccount();
  }

  // ---------------------------------------------------------------- teams (§5.2)

  /** The membership events naming this key (§5.2), and the relay's notices about it. */
  private mineFilters(): Filter[] {
    return [
      { kinds: [9000, 9001], "#p": [this.me] },
      { kinds: [9007, 9022], authors: [this.me] },
      { kinds: [MEMBER_ADDED_NOTICE_KIND, MEMBER_REMOVED_NOTICE_KIND], "#p": [this.me], authors: [this.relayKey] },
    ];
  }

  private async readMembership(all: boolean): Promise<boolean> {
    let complete = true;
    const incomplete = () => { complete = false; };
    const conn = this.conn!;
    for (const e of await conn.query(this.mineFilters(), incomplete)) this.memberEvents.set(e.id, e);
    const have = new Set([...this.memberEvents.values()].filter((e) => e.kind === CHANNEL_METADATA_KIND || e.kind === MEMBER_LIST_KIND).map((e) => e.tags.find((t) => t[0] === "d")?.[1]));
    const candidates = [...candidateChannels([...this.memberEvents.values()], this.me)].filter((c) => all || !have.has(c));
    for (const part of chunks(candidates, 100)) {
      for (const e of await conn.query([{ kinds: [CHANNEL_METADATA_KIND, MEMBER_LIST_KIND], "#d": part, authors: [this.relayKey] }], incomplete)) this.memberEvents.set(e.id, e);
    }
    return complete;
  }

  private membershipSince = 0;
  private membershipNamed: string | null = null;
  private requery = false;

  /**
   * Live from discovery on: adds, removals, the relay's notices (44100/44101, how Buzz learns of a
   * new team), and the 39000/39002 of every candidate, which the relay routes live by #d.
   */
  private subscribeMembership(): void {
    const candidates = [...candidateChannels([...this.memberEvents.values()], this.me)].sort();
    const named = candidates.join();
    if (named === this.membershipNamed) return;
    this.membershipNamed = named;
    const since = this.membershipSince;
    const onEvent = (e: Event) => {
      if (![...MEMBER_EVENT_KINDS, CHANNEL_METADATA_KIND, MEMBER_LIST_KIND, MEMBER_ADDED_NOTICE_KIND, MEMBER_REMOVED_NOTICE_KIND].includes(e.kind)) return;
      this.memberEvents.set(e.id, e);
      // A notice says something changed without the whole story: read membership again.
      if (e.kind === MEMBER_ADDED_NOTICE_KIND || e.kind === MEMBER_REMOVED_NOTICE_KIND) this.requery = true;
      this.scheduleRecompute();
    };
    this.conn!.subscribe("membership", this.mineFilters().map((f) => ({ ...f, since })), onEvent);
    // The relay caps the channels one REQ names (MAX_EXPLICIT_CHANNEL_VALUES): one subscription per chunk.
    const parts = chunks(candidates, CHANNELS_PER_SUB);
    parts.forEach((part, i) => this.conn!.subscribe("membership:" + i, [{ kinds: [CHANNEL_METADATA_KIND, MEMBER_LIST_KIND], "#d": part, authors: [this.relayKey], since }], onEvent));
    for (let i = parts.length; i < this.membershipParts; i++) this.conn!.unsubscribe("membership:" + i);
    this.membershipParts = parts.length;
  }
  private membershipParts = 0;
  private inboxParts = 0;

  /**
   * "Since now" for a live subscription, stepped back 900 s like every catch-up: a message signed
   * by a clock a little behind ours, stored after we subscribed, still arrives (ids de-duplicate).
   */
  private liveSince(): number {
    return Math.max(0, Math.floor(this.env.now() / 1000) - CATCH_UP_SECS);
  }

  private async discover(): Promise<void> {
    this.membershipSince = this.liveSince();
    const complete = await this.readMembership(true);
    this.recompute();
    this.subscribeMembership();
    await this.loadNewest();
    this.subscribeInbox();
    const wanted = this.hashTeam();
    // Empty membership is provisional until setup finishes. Live membership updates
    // can redraw the sidebar during creation, so keep the loading flag until then.
    if (!wanted && complete && !this.stopped) await this.onboard(null);
    if (this.stopped) return;
    this.discovered = true;
    this.push?.teamsDiscovered(complete);
    this.renderSidebar();
    if (this.pendingPush && await this.openPush(this.pendingPush.team, this.pendingPush.generation)) return;
    const target = this.hashTeam();
    if (target && await this.openPush(target)) return;
    if (this.stopped) return;
    if (target && target !== this.room?.channel) {
      this.open(target);
      if (complete) await this.onboard(target);
    } else if (!this.room && !this.roomWhy) {
      // Only choose on entry: the most recently active opened team. Invites require an explicit open.
      const opened = this.sidebarOrder().filter(row => !row.pending).sort((a, b) => b.newest - a.newest);
      const last = this.lastTeam();
      const recent = opened.find(row => row.team.channel === last) ?? opened[0];
      if (recent) this.open(recent.team.channel);
      else this.renderRoom();
    }
  }

  private connect: ConnectCard | null = null;
  private stopped = false;

  private starterRoom(): TeamEntry | undefined {
    return ownWebTeam([...this.memberEvents.values()], this.teams, this.me, [MARKER]);
  }

  /** A pending add without readable metadata is not proof of an empty account. */
  private canStart(): boolean {
    if (this.stopped || this.teams.length || this.env.session.getItem(PENDING_JOIN_KEY)) return false;
    const events = [...this.memberEvents.values()];
    if (this.env.session.getItem(SKIP_STARTER_KEY) === this.me) return false;
    // Do not recreate a starter the user previously left, even after a previous visit.
    if (events.some(e => e.kind === 9007 && e.pubkey === this.me &&
      e.tags.some(([k, v]) => k === "client" && v === MARKER))) return false;
    const removed = removedChannels(events, this.relayKey, this.me);
    return !events.some(e => (e.kind === 9000 || (e.kind === MEMBER_ADDED_NOTICE_KIND && e.pubkey === this.relayKey))
      && e.tags.some(([k, v]) => k === "p" && v === this.me)
      && e.tags.some(([k, v]) => k === "h" && v && !removed.has(v)));
  }

  private async onboard(wanted: string | null): Promise<void> {
    let team = this.starterRoom();
    if (!team) {
      if (wanted || !this.canStart()) return;
      // Only now do we know this is first-team setup, not a returning conversation.
      this.list.append(...starterSkeleton(this.env.doc));
      try {
        const channel = starterId(this.me);
        const label = this.env.session.getItem("maxplayer-label:" + this.me) ??
          profileNames(await this.conn!.query([{kinds: [0], authors: [this.me], limit: 1}])).get(this.me) ?? null;
        // A pending invite may have arrived while reading the profile. Do not create on
        // an incomplete read or over an existing membership. Reuse the key-specific UUID on retry.
        if (!await this.readMembership(true)) return;
        this.recompute();
        if (!this.canStart()) return;
        const create = await this.signer!.sign(starterTemplate(channel, this.me, label, Math.floor(this.env.now()/1000)));
        if (!this.canStart()) return;
        const result = await this.conn!.publish(create);
        if (this.stopped) return;
        if (result.ok) this.memberEvents.set(create.id, create);
        this.requery = true;
        await this.afterMembershipChange();
        team = this.starterRoom();
        if (team?.channel !== channel) throw new Error("Team not visible yet");
      } catch {
        if (!this.room && !this.stopped && !this.teams.length) {
          this.renderRoom("Could not finish setting up your team.");
          this.list.append(this.el("button", {class:"btn", type:"button", onclick: () => this.env.navigate(CHAT_PATH)}, "Try again"));
        }
        return;
      }
    }
    if (this.stopped || (wanted && wanted !== team.channel)) return;
    const channel = team.channel;
    const alone = !team.members.some(([pk]) => pk !== this.me && pk !== this.inviteKey);
    if (!alone) return;
    if (!this.room && this.teams.length === 1) this.open(channel);
  }

  private stopCard(): void {
    this.joinedStarter = null;
    this.env.timers.clearTimeout(this.starterTimer);
    this.conn?.unsubscribe("starter-add");
    this.connect?.stop();
    this.connect = null;
  }

  private cardTeam(): TeamEntry | undefined {
    const team = this.teams.find(t => t.channel === this.room?.channel);
    return team && ownWebTeam([...this.memberEvents.values()], [team], this.me);
  }

  private startCard(): void {
    this.stopCard();
    const team = this.cardTeam();
    if (!team || this.stopped || team.members.some(([pk]) => pk !== this.me && pk !== this.inviteKey)) return;
    const channel = team.channel;
    const api = new TeamApi(this.env.registrationUrl ?? REGISTRATION_URL, this.signer!, this.env.fetch);
    this.connect = new ConnectCard(channel, this.signer!, this.inviteKey, api, this.conn!, this.env.session,
      this.env.timers, () => this.env.now(), () => { if (this.room?.channel === channel) this.renderMessages(); });
    // The invite key may have been added just before switching away, before
    // our cached roster caught up. Read it before deciding a saved link expired.
    void this.readStarter(channel);
    // A join names the new key, not the owner. Some relays do not push replacement
    // 39002s to an already-open subscription. A 9000 is a hint, never proof of a join.
    this.conn!.subscribe("starter-add", [{kinds: [9000], "#h": [channel], since: this.membershipSince}],
      () => this.scheduleStarterRead(channel, 300));
  }

  private starterTimer: unknown = null;

  private scheduleStarterRead(channel: string, delay: number): void {
    this.env.timers.clearTimeout(this.starterTimer);
    if (!this.connect?.active() || this.connect.channel !== channel || this.stopped) return;
    this.starterTimer = this.env.timers.setTimeout(() => void this.readStarter(channel), delay);
  }

  private async readStarter(channel: string): Promise<void> {
    if (this.stopped || !this.connect?.active() || this.connect.channel !== channel) return;
    const events = await this.conn!.query([{ kinds: [MEMBER_LIST_KIND], "#d": [channel], authors: [this.relayKey] }]);
    if (this.stopped || !this.connect?.active() || this.connect.channel !== channel) return;
    // Rebuild the header only when the poll brought a new roster event: an unchanged rebuild
    // would close an open member list every 15 s.
    const known = this.memberEvents.size;
    for (const e of events) this.memberEvents.set(e.id, e);
    this.recompute();
    this.updateStarter();
    if (this.memberEvents.size !== known) this.renderHeaderQuietly();
    this.scheduleStarterRead(channel, 15000);
  }

  private joinedStarter: string | null = null;
  private updateStarter(): void {
    if (!this.connect?.active()) return;
    const team = this.cardTeam();
    this.connect.update(team);
    if (!this.connect.active()) {
      this.env.timers.clearTimeout(this.starterTimer);
      this.conn!.unsubscribe("starter-add");
      if (team) {
        this.joinedStarter = team.channel;
        if (this.room?.channel === team.channel) this.renderMessages();
      }
    }
  }

  private scheduleRecompute(): void {
    this.env.timers.clearTimeout(this.recomputeTimer);
    this.recomputeTimer = this.env.timers.setTimeout(() => void this.afterMembershipChange(), 300);
  }

  /** A new candidate's 39000/39002 may not be here yet: ask for them, then list again. */
  private async afterMembershipChange(): Promise<void> {
    const all = this.requery;
    this.requery = false;
    await this.readMembership(all);
    this.subscribeMembership();
    const before = this.teams.map((t) => t.channel).join();
    const setting = this.room ? this.settingKey(this.room.channel) : "";
    this.recompute();
    this.updateStarter();
    // The team's attachment setting or my role changed: rows "turned off in this team" and red chips follow.
    if (this.room && this.settingKey(this.room.channel) !== setting) {
      // Previews of a type just turned off are revoked before their rows are drawn again.
      this.files.settingChanged(this.room.channel);
      this.renderMessages();
      this.files.refresh(this.room.channel);
    }
    if (this.teams.map((t) => t.channel).join() !== before) {
      await this.loadNewest();
      this.subscribeInbox();
    }
    this.renderSidebar();
    if (this.room && !this.teams.some((t) => t.channel === this.room!.channel)) this.closeRoom("You are no longer in this team.");
    // A roster change mid-use (the invite key added) must not take the focus out of the header.
    else this.renderHeaderQuietly();
  }

  private recompute(): void {
    this.allowedCache.clear();
    const events = [...this.memberEvents.values()];
    const readded = (channel: string, at: number) =>
      events.some((e) => e.kind === 9000 && e.created_at > at && e.tags.some((t) => t[0] === "h" && t[1] === channel) && e.tags.some((t) => t[0] === "p" && t[1] === this.me));
    const listed = teamList(events, this.relayKey, this.me);
    // The relay's list no longer has me: the local hiding has done its job.
    for (const channel of [...this.left.keys()]) if (!listed.some((t) => t.channel === channel)) this.left.delete(channel);
    this.teams = listed.filter((t) => {
      const at = this.left.get(t.channel);
      return at === undefined || readded(t.channel, at);
    });
    const members = new Set(this.teams.flatMap((t) => t.members.map(([pk]) => pk)));
    this.askProfiles([...members]);
  }

  /** Each team's newest message, for the order and the unread dot. */
  private async loadNewest(): Promise<void> {
    const filters = this.teams.filter((t) => !this.newestMsg.has(t.channel)).map((t): Filter => ({ kinds: [9], "#h": [t.channel], limit: 1 }));
    for (const part of chunks(filters, FILTERS_PER_REQ)) {
      for (const e of await this.conn!.query(part)) this.noteMessage(e);
    }
  }

  private subscribeInbox(): void {
    const parts = chunks(this.teams.map((t) => t.channel), CHANNELS_PER_SUB);
    const since = this.liveSince();
    parts.forEach((part, i) => this.conn!.subscribe("inbox:" + i, [{ kinds: [9], "#h": part, since }], (e) => {
      const ch = e.tags.find((t) => t[0] === "h")?.[1];
      if (!ch || !isTeamMessage(e, ch, this.inviteKey)) return;
      this.noteMessage(e);
      if (this.room?.channel === ch) this.addMessages([e]);
      this.renderSidebar();
    }));
    for (let i = parts.length; i < this.inboxParts; i++) this.conn!.unsubscribe("inbox:" + i);
    this.inboxParts = parts.length;
  }

  private noteMessage(e: Event): void {
    const ch = e.tags.find((t) => t[0] === "h")?.[1];
    if (!ch || !isTeamMessage(e, ch, this.inviteKey)) return;
    if ((this.newestMsg.get(ch) ?? -1) < e.created_at) this.newestMsg.set(ch, e.created_at);
    if (e.pubkey === this.me) this.markRead(ch, e.created_at);
  }

  private opened(): Set<string> {
    try {
      const v = JSON.parse(this.env.local.getItem(OPENED_KEY) ?? "[]");
      return new Set(Array.isArray(v) ? v.filter((x) => typeof x === "string") : []);
    } catch {
      return new Set();
    }
  }

  private reads(): Record<string, number> {
    try {
      const v = JSON.parse(this.env.local.getItem(READ_KEY) ?? "{}");
      return v && typeof v === "object" && !Array.isArray(v) ? v : {};
    } catch {
      return {};
    }
  }

  private markRead(channel: string, at: number): void {
    if (this.pushPreview && this.room?.channel === channel) return;
    const r = this.reads();
    if ((r[channel] ?? -1) >= at) return;
    r[channel] = at;
    this.env.local.setItem(READ_KEY, JSON.stringify(r));
  }

  /** Per team, when I was last added to it or created it: the activity of a team with no messages yet. */
  private joinedAt(): Map<string, number> {
    const out = new Map<string, number>();
    for (const e of this.memberEvents.values()) {
      const mine = e.kind === 9000 ? e.tags.some((t) => t[0] === "p" && t[1] === this.me) : e.kind === 9007 && e.pubkey === this.me;
      const ch = mine ? e.tags.find((t) => t[0] === "h")?.[1] : undefined;
      if (ch && (out.get(ch) ?? -1) < e.created_at) out.set(ch, e.created_at);
    }
    return out;
  }

  /** Most recent activity first (spec §5.2), pending invites included: opening a team never moves a row. */
  sidebarOrder(): Array<{ team: TeamEntry; pending: boolean; unread: boolean; newest: number }> {
    const opened = this.opened();
    const reads = this.reads();
    const rows = this.teams.map((team) => {
      const newest = this.newestMsg.get(team.channel) ?? -1;
      return { team, pending: !opened.has(team.channel), unread: newest > (reads[team.channel] ?? -1) && opened.has(team.channel), newest };
    });
    const joined = this.joinedAt();
    const active = (r: { team: TeamEntry; newest: number }) => Math.max(r.newest, joined.get(r.team.channel) ?? -1);
    rows.sort((a, b) => active(b) - active(a) || a.team.channel.localeCompare(b.team.channel));
    return rows;
  }

  private teamLabel(t: TeamEntry | undefined, channel: string): string {
    return t?.name ?? "Team " + channel.slice(0, 8);
  }

  // ---------------------------------------------------------------- names

  private askProfiles(keys: string[]): void {
    const fresh = keys.filter((k) => !this.profileAsked.has(k));
    if (!fresh.length) return;
    for (const k of fresh) this.profileAsked.add(k);
    this.env.timers.clearTimeout(this.profileTimer);
    this.profileTimer = this.env.timers.setTimeout(() => void this.loadProfiles(), 50);
  }

  private async loadProfiles(): Promise<void> {
    const want = [...this.profileAsked].filter((k) => !this.profiles.has(k));
    for (const part of chunks(want, AUTHORS_PER_REQ)) {
      for (const e of await this.conn!.query([{ kinds: [0], authors: part }])) {
        if (e.kind !== 0 || !part.includes(e.pubkey)) continue;
        const cur = this.profiles.get(e.pubkey);
        if (!cur || e.created_at > cur.created_at || (e.created_at === cur.created_at && e.id < cur.id)) this.profiles.set(e.pubkey, e);
      }
    }
    this.names = profileNames([...this.profiles.values()]);
    this.updateHandles();
    this.renderMessages();
    // Experts' names (and so their handles) come from their profiles too.
    this.renderHeaderQuietly();
    this.refreshComposer();
  }

  /** "You", the member's label-rule name, else a short npub (spec §5.2). */
  displayName(pubkey: string): string {
    if (pubkey === this.me) return "You";
    return this.names.get(pubkey) ?? shortNpub(pubkey);
  }

  // ---------------------------------------------------------------- layout

  private feedResize?: ResizeObserver;
  // Use one scroll state for following new messages and showing outgoing times.
  private get pinned(): boolean { return !this.list.classList.contains("reading-history"); }
  private set pinned(value: boolean) { this.list.classList.toggle("reading-history", !value); }

  // Safari's keyboard can shrink only the visual viewport. Release the override
  // during pinch zoom so a keyboard-sized height cannot outlive the keyboard.
  private fitViewport = (): void => {
    const viewport = this.env.doc.defaultView?.visualViewport;
    const style = this.env.root.style;
    if (!viewport || viewport.scale !== 1 || this.stopped) {
      style.removeProperty("--chat-height");
      style.removeProperty("--chat-offset");
      return;
    }
    style.setProperty("--chat-height", viewport.height + "px");
    style.setProperty("--chat-offset", viewport.offsetTop + "px");
  };

  private sidebar!: HTMLElement;
  private roomEl!: HTMLElement;
  private header!: HTMLElement;
  private list!: HTMLElement;
  private composer!: HTMLElement;

  private addTeam!: HTMLButtonElement;

  private teamHeading(): HTMLElement {
    const button = this.addTeam = this.el("button", {
      class: "team-plus", type: "button", title: "Create team", "aria-label": "Create team",
      "aria-haspopup": "dialog", disabled: true,
    }, "+");
    button.onclick = () => {
      if (this.panel === "teams") this.togglePanel("teams");
      const input = this.el("input", { type: "text", id: "team-name", maxlength: 64, autocomplete: "off", autofocus: true });
      const error = this.el("p", { class: "error", role: "alert", hidden: true });
      const cancel = this.el("button", { type: "button", class: "btn sm" }, "Cancel");
      const create = this.el("button", { type: "submit", class: "btn sm primary" }, "Create team");
      const form = this.el("form", {}, this.el("h2", { id: "create-title" }, "Create a private team"),
        this.el("label", { for: "team-name" }, "Team name"), input, error,
        this.el("div", { class: "row" }, cancel, create));
      const dialog = this.el("dialog", { class: "create-team", "aria-labelledby": "create-title" }, form);
      this.env.root.append(dialog);
      dialog.onclose = () => dialog.remove();
      cancel.onclick = () => dialog.close();

      let attempt: { name: string; channel: string } | undefined;
      form.onsubmit = async ev => {
        ev.preventDefault();
        if (create.disabled) return;
        const name = normalizeTeamName(input.value);
        if (!name) {
          error.textContent = "Use 1–64 letters (A–Z), numbers, spaces, periods, apostrophes, underscores or hyphens.";
          error.hidden = false;
          input.focus();
          return;
        }
        error.hidden = true;
        input.disabled = button.disabled = create.disabled = true;
        cancel.textContent = "Dismiss";
        create.textContent = "Creating…";
        try {
          if (attempt?.name !== name) attempt = { name, channel: crypto.randomUUID() };
          await this.createTeam(attempt.channel, name);
          if (dialog.open && !this.stopped) {
            dialog.close();
            this.open(attempt.channel);
          }
        } catch {
          error.textContent = "Could not confirm the team. Check your connection and try again.";
          error.hidden = false;
          if (!dialog.open) return;
          cancel.textContent = "Cancel";
          input.disabled = create.disabled = false;
          create.textContent = "Try again";
          input.focus();
        } finally {
          if (!this.stopped) button.disabled = false;
        }
      };
      dialog.showModal();
      input.focus();
    };
    return this.el("div", { class: "team-heading" }, this.el("h1", { class: "side-title" }, "Teams"), button);
  }

  private async createTeam(channel: string, name: string): Promise<void> {
    const event = await this.signer!.sign(teamTemplate(channel, this.me, name, Math.floor(this.env.now() / 1000)));
    if (this.stopped) return;
    const result = await this.conn!.publish(event);
    if (this.stopped) return;
    // Even a rejected retry can mean the first publish succeeded but its reply was lost.
    if (result.ok) this.memberEvents.set(event.id, event);
    else {
      // Broad membership history can be truncated. Look up this exact channel
      // before querying its roster. Never count the rejected event itself.
      const stored = await this.conn!.query([{ kinds: [9007], authors: [this.me], "#h": [channel] }]);
      if (this.stopped) return;
      for (const e of stored) {
        if (e.kind === 9007 && e.pubkey === this.me && e.tags.some(([k,v]) => k === "h" && v === channel)) {
          this.memberEvents.set(e.id, e);
        }
      }
    }
    this.requery = true;
    await this.afterMembershipChange();
    if (this.stopped) return;
    const candidates = this.teams.filter(t => t.channel === channel);
    if (!ownWebTeam([...this.memberEvents.values()], candidates, this.me, [MANUAL])) throw new Error("Team not confirmed");
  }

  private layout(): void {
    clear(this.env.root);
    this.env.root.className = "chat-root";
    const bar = this.stateLine = this.el("p", { class: "conn", role: "status", hidden: true });
    this.sidebar = this.el("nav", { class: "teams", "aria-label": "Teams" });
    this.header = this.el("header", { class: "room-head" });
    this.env.doc.addEventListener("click", this.dismissOutside, true);
    this.env.doc.addEventListener("keydown", this.escapePanel);
    if (this.env.standalone) this.env.doc.addEventListener("visibilitychange", this.onVisibility);
    this.list = this.el("div", { class: "messages", role: "log", "aria-live": "polite", tabindex: "0" });
    // Keep the latest message in view when the keyboard or composer resizes the
    // feed, but never pull someone reading older history back to the bottom.
    const viewport = this.env.doc.defaultView?.visualViewport;
    viewport?.addEventListener("resize", this.fitViewport);
    viewport?.addEventListener("scroll", this.fitViewport);
    this.fitViewport();
    this.feedResize?.disconnect();
    let width = this.list.clientWidth, height = this.list.clientHeight, banner = 0;
    if (typeof ResizeObserver !== "undefined") {
      this.feedResize = new ResizeObserver(() => {
        // The composer and the disconnected banner float over the feed: its padding follows their heights (account.css).
        this.roomEl.style.setProperty("--composer-h", this.composer.offsetHeight + "px");
        const grown = bar.offsetHeight - banner;
        banner += grown;
        this.roomEl.style.setProperty("--conn-h", banner + "px");
        width = this.list.clientWidth;
        height = this.list.clientHeight;
        if (this.pinned && this.list.querySelector(".msg")) this.list.scrollTop = this.list.scrollHeight;
        // The padding above the messages changed: keep what is being read where it was.
        // At the very top nothing is above it, so the padding moves it clear of the banner.
        else if (grown && this.list.scrollTop > 0) this.list.scrollTop += grown;
      });
      // Border box: the padding set above must not notify again.
      this.feedResize.observe(this.list, { box: "border-box" });
    }
    this.list.addEventListener("scroll", () => {
      // Scroll anchoring can fire before the resize observer.
      if (!this.feedResize || (width === this.list.clientWidth && height === this.list.clientHeight)) {
        this.pinned = this.list.scrollHeight - this.list.scrollTop - this.list.clientHeight < 40;
      }
      this.push?.updateFocus();
      if (this.list.scrollTop <= 0) void this.loadOlder();
    });
    this.composer = this.el("div", { class: "composer" });
    this.roomEl = this.el("section", { class: "room" }, this.header, this.stateLine, this.list, this.composer);
    this.feedResize?.observe(this.composer, { box: "border-box" });
    this.feedResize?.observe(bar, { box: "border-box" });
    // Files dropped anywhere on the open team wait as chips above the box (§3.1).
    const hasFiles = (ev: globalThis.Event) => [...((ev as DragEvent).dataTransfer?.types ?? [])].includes("Files");
    this.roomEl.addEventListener("dragover", (ev) => {
      if (!this.room || !hasFiles(ev)) return;
      ev.preventDefault();
      this.roomEl.classList.add("dropping");
    });
    this.roomEl.addEventListener("dragleave", () => this.roomEl.classList.remove("dropping"));
    this.roomEl.addEventListener("drop", (ev) => {
      this.roomEl.classList.remove("dropping");
      const files = [...((ev as DragEvent).dataTransfer?.files ?? [])];
      if (!this.room || !files.length) return;
      ev.preventDefault();
      this.files.add(this.room.channel, files as Picked[]);
    });
    const acknowledge = () => {
      if (!this.pushPreview || !this.room?.loadedHistory) return;
      this.pushPreview = undefined;
      if (this.room.lastShown) this.markRead(this.room.channel, this.room.lastShown.created_at);
    };
    this.roomEl.addEventListener("pointerdown", acknowledge);
    this.roomEl.addEventListener("keydown", acknowledge);
    this.env.root.appendChild(this.el("div", { class: "chat" },
      this.el("aside", { class: "side", id: "team-panel" }, this.teamHeading(), this.sidebar, this.env.install,
        this.el("a", { class: "picker-account btn sm", href: "/account" }, "My account")),
      this.roomEl));
    this.env.doc.title = "Chat · Maxplayer";
    this.renderSidebar();
    this.renderRoom();
  }

  private cancelDisconnectGrace(): void {
    this.env.timers.clearTimeout(this.disconnectTimer);
    this.disconnectTimer = null;
  }

  private startDisconnectGrace(): void {
    if (this.env.standalone && this.env.doc.visibilityState === "hidden") return;
    if (this.disconnectTimer === null) {
      this.disconnectTimer = this.env.timers.setTimeout(() => this.warnIfDisconnected(), 5000);
    }
  }

  // A suspended PWA can wake with an expired timer and a long socket retry delay.
  private onVisibility = (): void => {
    if (this.stopped || (this.connState !== "connecting" && this.connState !== "offline")) return;
    if (this.env.doc.visibilityState === "hidden") {
      this.cancelDisconnectGrace();
      if (this.stateLine?.textContent === DISCONNECTED) {
        this.stateLine.hidden = true;
        this.stateLine.textContent = "";
      }
      return;
    }
    this.startDisconnectGrace();
    if (this.connState === "offline") this.conn?.retryNow();
  };

  private warnIfDisconnected(): void {
    const line = this.stateLine;
    if (!line || !line.hidden || (this.connState !== "connecting" && this.connState !== "offline")) return;
    line.textContent = DISCONNECTED;
    line.hidden = false;
  }

  /**
   * A part of the page showing a skeleton: aria-busy while it does, and a line only screen readers
   * read (the grey shapes themselves are aria-hidden). Call right after clear(el).
   */
  private busy(el: HTMLElement, on: boolean, what: string): void {
    if (!on) return el.removeAttribute("aria-busy");
    el.setAttribute("aria-busy", "true");
    el.appendChild(this.el("p", { class: "sr-only" }, what));
  }

  private renderSidebar(): void {
    if (!this.sidebar) return;
    clear(this.sidebar);
    this.busy(this.sidebar, !this.discovered, "Loading your teams");
    if (!this.discovered) {
      this.sidebar.appendChild(teamRowsSkeleton(this.env.doc));
      return;
    }
    const rows = this.sidebarOrder();
    if (!rows.length) {
      this.sidebar.appendChild(this.el("p", { class: "fine" }, "You are not in a team yet. Open a team invite link, or ask a member to run: maxplayer team invite <team> " + npubOf(this.me)));
      return;
    }
    const ul = this.el("ul", { class: "team-list" });
    for (const { team, pending, unread } of rows) {
      const current = this.room?.channel === team.channel;
      ul.appendChild(this.el("li", { class: "team" + (current ? " current" : "") + (pending ? " pending" : "") },
        this.el("a", { href: "#" + team.channel, "data-channel": team.channel, "aria-current": current ? "page" : null, onclick: (ev) => {
          ev.preventDefault();
          const picking = this.panel === "teams";
          this.open(team.channel);
          if (picking) this.header.querySelector<HTMLElement>("#teams-toggle")?.focus();
        } },
          this.el("span", { class: "team-name" }, this.teamLabel(team, team.channel)),
          pending ? this.el("span", { class: "badge" }, "Invite · Open") : null,
          unread && !current ? this.el("span", { class: "dot", title: "New messages", "aria-label": "new messages" }) : null)));
    }
    this.sidebar.appendChild(ul);
  }

  /** The team named in the address (hashchange): only a well-formed channel id is opened. */
  openHash(): void {
    const team = this.hashTeam();
    if (team && this.discovered) this.open(team);
  }

  private hashTeam(): string | null {
    const raw = this.env.location.hash.replace(/^#/, "");
    return /^[0-9a-f-]{8,64}$/i.test(raw) ? raw.toLowerCase() : null;
  }

  // ---------------------------------------------------------------- a team (§5.3)

  /** Consume a click once. Never treat it as an invitation or start onboarding.
   * A warm tab's membership snapshot may be stale after suspension. */
  private async openPush(team: string, generation?: string): Promise<boolean> {
    const { target, active } = await pushState(this.env.idb, state => state);
    if (!target || target.team !== team || (generation && generation !== target.generation)) {
      if (this.pendingPush?.team === team && this.pendingPush.generation === generation) this.pendingPush = undefined;
      return false;
    }
    if (this.stopped) return true;

    // A warm click has no hash. Remember which tab should resume it, but
    // leave the worker's marker intact until we can actually consume it.
    const ready = () => this.discovered && this.connState === "online";
    const joined = () => this.opened().has(team) && this.teams.some(t => t.channel === team);
    const startedReady = ready();
    let allowed = startedReady && joined() && active?.owner === this.me &&
      active.generation === target.generation && target.expires > this.env.now();
    if (generation && allowed) {
      let complete = true;
      const events = await this.conn!.query([{ kinds: [MEMBER_LIST_KIND], "#d": [team], authors: [this.relayKey] }],
        () => { complete = false; }).catch(() => []);
      allowed = complete && !!memberList(events, this.relayKey, team)?.some(([pk]) => pk === this.me);
    }
    const result = await pushState(this.env.idb, state => {
      const click = state.target;
      // A newer click or another tab may have won while membership loaded.
      if (this.stopped || !click || click.team !== team || click.generation !== target.generation ||
          click.event !== target.event || click.expires !== target.expires) return;
      const valid = state.active?.owner === this.me && state.active.generation === click.generation &&
        click.expires > this.env.now();
      if (valid && (!startedReady || !ready())) return "wait";
      delete state.target;
      return valid && allowed && joined() ? "open" : "reject";
    });
    if (!result || this.stopped) return true;
    if (result === "wait") {
      if (ready()) return this.openPush(team, target.generation);
      this.pendingPush = { team, generation: target.generation };
      this.closeRoom("Reconnect to open this message.");
      return true;
    }
    this.pendingPush = undefined;
    if (result === "reject" || !ready()) {
      this.env.history.replaceState(null, "", this.env.location.pathname + this.env.location.search);
      this.closeRoom("Choose a team.");
      return true;
    }
    this.open(team, target.event);
    return true;
  }

  open(channel: string, pushEvent?: string): void {
    this.pushPreview = pushEvent ? { event: pushEvent, scrolled: false } : undefined;
    this.resetPanel();
    const team = this.teams.find((t) => t.channel === channel);
    this.env.history.replaceState(null, "", this.env.location.pathname + this.env.location.search + "#" + channel);
    if (!team) return this.closeRoom(this.discovered ? "You are not in this team, or it no longer exists." : null);
    // Opening a pending invite is local, as in team join: nothing is sent.
    const opened = this.opened();
    if (!opened.has(channel)) {
      opened.add(channel);
      this.env.local.setItem(OPENED_KEY, JSON.stringify([...opened]));
    }
    this.lastTeam(channel);
    if (this.room?.channel !== channel) {
      // Another team's previews are revoked and its queued downloads dropped (§5).
      this.files.switchTeam();
      this.room = { channel, messages: new Map(), outgoing: this.outbox(channel), oldest: null, loadedHistory: false, noOlder: false, loadingOlder: false, lastShown: null };
      this.startCard();
      // Newest 50, then live on the same subscription.
      this.conn!.subscribe("room", [{ kinds: [9], "#h": [channel], limit: PAGE_SIZE }], (e) => {
        if (this.room?.channel !== channel) return;
        this.addMessages([e]);
      }, () => {
        if (this.room?.channel !== channel) return;
        this.room.loadedHistory = true;
        if (this.room.messages.size < PAGE_SIZE) this.room.noOlder = true;
        this.renderMessages(true);
      }, Math.floor(this.env.now() / 1000));
      // Questions this page was waiting on go out again once the team's experts are known: one
      // another member added is only in the roster, and one removed meanwhile must not be asked.
      void this.loadRoster(channel).then(() => {
        if (!this.stopped && this.room?.channel === channel) this.resumeAsks(channel);
      });
    }
    this.renderSidebar();
    this.renderRoom();
    this.push?.opened();
  }

  private closeRoom(why: string | null): void {
    this.files.switchTeam();
    this.stopCard();
    this.resetPanel();
    this.conn?.unsubscribe("room");
    this.room = null;
    this.pushPreview = undefined;
    this.push?.updateFocus();
    this.renderSidebar();
    this.renderRoom(why);
  }

  private addMessages(events: Event[]): void {
    const room = this.room!;
    let added = false;
    // One of my own pending rows is on screen for an event that just arrived (the relay's echo can
    // come before its OK): the list has to be rebuilt to replace it.
    let wasPending = false;
    for (const e of events) {
      if (!isTeamMessage(e, room.channel, this.inviteKey) || room.messages.has(e.id)) continue;
      room.messages.set(e.id, e);
      if (room.outgoing.delete(e.id)) wasPending = true;
      if (room.oldest === null || e.created_at < room.oldest) room.oldest = e.created_at;
      this.noteMessage(e);
      added = true;
    }
    if (!added) return;
    const lines = events.filter((e) => room.messages.get(e.id) === e && readRoster(e));
    if (lines.length) this.noteRoster(room.channel, lines);
    const authors = [...new Set(events.map((e) => e.pubkey))];
    this.askProfiles(authors);
    if (!room.loadedHistory) return;
    // A live message newer than everything shown, with no pending rows below: append one row
    // instead of rebuilding the list.
    const fresh = events.filter((e) => room.messages.get(e.id) === e);
    if (fresh.length === 1 && room.lastShown && byTime(room.lastShown, fresh[0]!) < 0 && room.outgoing.size === 0 && !wasPending && !this.asks.get(room.channel)?.length && !this.list.querySelector(".msg.asking") && this.list.querySelector(".msg")) {
      const atEnd = this.list.scrollHeight - this.list.scrollTop - this.list.clientHeight < 40;
      this.list.appendChild(this.messageRow(fresh[0]!, null, fresh[0]!.content.includes("@") ? this.handleRoles(room.channel) : undefined));
      room.lastShown = fresh[0]!;
      this.markRead(room.channel, fresh[0]!.created_at);
      if (atEnd) this.list.scrollTop = this.list.scrollHeight;
      return;
    }
    this.renderMessages();
  }

  /** Sends survive switching rooms: each team's pending and refused messages live here. */
  private outboxes = new Map<string, Map<string, Outgoing>>();
  private outbox(channel: string): Map<string, Outgoing> {
    let box = this.outboxes.get(channel);
    if (!box) this.outboxes.set(channel, (box = new Map()));
    return box;
  }

  /** Older pages on scroll-up: inclusive until, de-duplicated by id. */
  async loadOlder(): Promise<void> {
    const room = this.room;
    if (!room || !room.loadedHistory || room.noOlder || room.loadingOlder || room.oldest === null) return;
    room.loadingOlder = true;
    this.renderMessages();
    const before = room.messages.size;
    const got = await this.conn!.query([{ kinds: [9], "#h": [room.channel], until: room.oldest, limit: PAGE_SIZE }]);
    if (this.room !== room) return;
    room.loadingOlder = false;
    const keepFrom = this.list.scrollHeight - this.list.scrollTop;
    this.addMessages(got);
    // Fewer than a page back, or nothing new (a second's worth of messages repeated by the
    // inclusive until): the start of the history.
    if (got.length < PAGE_SIZE || room.messages.size === before) room.noOlder = true;
    this.renderMessages();
    this.list.scrollTop = this.list.scrollHeight - keepFrom;
  }

  /** Why the room is empty (an error), or null; while teams load with no reason, the room is a skeleton. */
  private roomWhy: string | null = null;

  private shared?: File[];

  /** A launch does not authorize sending to the last room. Follow team
   * switches until the person explicitly adds the images to a draft. */
  offerShare(files: File[]): void {
    if (this.stopped) return;
    this.shared = files;
    if (this.room) this.renderShare(this.room.channel);
  }

  private renderShare(channel: string): void {
    const files = this.shared;
    if (!files) return;
    const dismiss = () => {
      this.shared = undefined;
      bar.remove();
    };
    const bar = this.el("div", { class: "share-offer", role: "status" },
      files.length ? (files.length === 1 ? "1 shared image" : files.length + " shared images")
        : "Could not open the share. Try again with up to 4 images (50 MB each).",
      files.length ? this.el("button", { class: "btn primary", type: "button", onclick: () => {
        if (this.room?.channel !== channel || this.shared !== files) return;
        dismiss();
        this.files.add(channel, files);
      } }, "Attach here") : null,
      this.el("button", { class: "btn ghost", type: "button", onclick: dismiss }, "Dismiss"));
    this.composer.prepend(bar);
  }

  private renderRoom(why: string | null = null): void {
    if (!this.roomEl) return;
    this.roomWhy = why;
    this.renderRoomHeader();
    this.renderMessages(true);
    clear(this.composer);
    if (!this.room) {
      clear(this.list);
      this.busy(this.list, !why && !this.discovered, "Loading messages");
      if (!why && !this.discovered) {
        // Keep the same neutral frame as chat.html until we know which room to open.
        this.composer.appendChild(composerSkeleton(this.env.doc));
      } else this.list.appendChild(this.el("div", { class: "empty" }, this.el("p", {}, why ?? (this.teams.length ? "Choose a team." : "No teams yet."))));
      return;
    }
    const channel = this.room.channel;
    this.renderShare(channel);
    const box = this.el("textarea", { id: "compose", rows: 1, maxlength: String(MAX_TEXT_CHARS * 2), placeholder: this.composePlaceholder(channel), "aria-label": "Message",
      "aria-autocomplete": "list" }) as HTMLTextAreaElement;
    const err = this.el("p", { class: "error", role: "alert", hidden: true });
    box.value = this.readDraft(channel);
    const mentions = this.mentionPicker(channel, box);
    const send = () => {
      const text = box.value;
      const files = this.files.count(channel);
      if (!text.trim() && !files) return;
      this.warnIfDisconnected();
      if (this.env.standalone && this.connState !== "online") return;
      // Text is optional when a file is attached (§3.1).
      if (text.trim() && !validText(text)) {
        err.textContent = "A message is 1–" + MAX_TEXT_CHARS + " characters.";
        err.hidden = false;
        return;
      }
      const recipients = mentions.recipients();
      if (!this.currentMentions(channel, recipients)) {
        err.textContent = "Team mentions changed. Remove the old @handle and choose again.";
        err.hidden = false;
        return;
      }
      if (files) {
        const why = this.sendingFiles.has(channel) ? null : this.files.blocked(channel);
        if (why) {
          err.textContent = why;
          err.hidden = false;
          return;
        }
        err.hidden = true;
        void this.sendWithFiles(channel, text.trim() ? text : "", box, recipients, mentions.reset);
        return;
      }
      err.hidden = true;
      box.value = "";
      mentions.reset();
      this.saveDraft(channel, "");
      void this.send(channel, text, recipients);
    };
    // A picture on the clipboard joins the files instead of pasting nothing.
    box.addEventListener("paste", (ev) => {
      const files = [...((ev as ClipboardEvent).clipboardData?.files ?? [])];
      if (!files.length) return;
      ev.preventDefault();
      this.files.add(channel, files as Picked[]);
    });
    const input = (id: string, accept?: string) => {
      const picker = this.el("input", { type: "file", multiple: true, hidden: true, id, accept, tabindex: "-1" }) as HTMLInputElement;
      picker.addEventListener("change", () => {
        const files = [...(picker.files ?? [])];
        picker.value = "";
        if (files.length) this.files.add(channel, files);
      });
      return picker;
    };
    const picker = input("attach-input");
    const photos = input("attach-media", "image/*,video/*");
    const choose = () => {
      if (!this.env.doc.defaultView?.matchMedia("(pointer: coarse), (max-width: 700px)").matches) return picker.click();
      const dialog = this.el("dialog", { class: "create-team attach-options", "aria-label": "Attach files" }) as HTMLDialogElement;
      const option = (label: string, target?: HTMLInputElement) => this.el("button", {
        type: "button", class: "btn", onclick: () => { dialog.close(); target?.click(); },
      }, label);
      dialog.append(option("Photos and videos", photos), option("Browse files", picker), option("Cancel"));
      dialog.onclose = () => dialog.remove();
      this.composer.append(dialog);
      dialog.showModal();
    };
    const clip = this.el("button", { type: "button", class: "btn ghost attach", "aria-label": "Attach files", title: "Attach files (images, videos, files)", onclick: choose }, "+");
    box.addEventListener("keydown", (ev) => {
      const k = ev as KeyboardEvent;
      if (mentions.key(k)) return;
      if (k.key === "Enter" && !k.shiftKey && !k.isComposing) {
        ev.preventDefault();
        send();
      }
    });
    this.composer.appendChild(mentions.list);
    this.composer.appendChild(this.files.chips(channel));
    this.composer.appendChild(this.el("form", { class: "send", onsubmit: (ev) => {
      ev.preventDefault();
      send();
    } }, clip, picker, photos, box, this.el("button", { type: "submit", class: "btn primary", id: "send-button" })));
    this.composer.appendChild(err);
    this.refreshSend(channel);
    this.env.doc.title = this.teamLabel(this.teams.find((t) => t.channel === channel), channel) + " · Maxplayer chat";
  }

  // A single disclosure at a time; the team picker reuses the desktop sidebar.
  private panel: Panel | null = null;

  private resetPanel(): void {
    this.closeInvite();
    this.panel = null;
    this.communitySearch = null;
    this.sidebar?.parentElement?.classList.remove("show-teams");
  }

  private togglePanel(next: Panel): void {
    const closing = this.panel === next;
    this.resetPanel();
    if (!closing) this.panel = next;
    this.renderRoomHeader();
    const trigger = next === "files" ? "more" : next;
    this.header.querySelector<HTMLElement>("#" + trigger + "-toggle")?.focus();
    if (this.panel === "teams") {
      (this.sidebar.querySelector<HTMLElement>("[aria-current]") ?? this.sidebar.querySelector("a") ?? this.addTeam)?.focus();
    } else if (this.panel === "files") {
      this.header.querySelector<HTMLElement>("#files-panel")?.focus();
    }
  }

  private dismissOutside = (ev: globalThis.Event): void => {
    if (!this.panel) return;
    const target = ev.target as Node;
    if (this.header.contains(target) || (this.panel === "teams" && this.sidebar.parentElement?.contains(target))) return;
    this.resetPanel();
    this.renderRoomHeader();
  };

  private escapePanel = (ev: KeyboardEvent): void => {
    if (ev.key === "Escape" && !ev.defaultPrevented && this.panel) this.togglePanel(this.panel);
  };

  private teamPicker(name: string): HTMLElement {
    const open = this.panel === "teams";
    this.sidebar.parentElement?.classList.toggle("show-teams", open);
    return this.el("button", { type: "button", class: "teams-toggle", id: "teams-toggle",
      "aria-label": "Switch teams: " + name, "aria-expanded": String(open), "aria-controls": "team-panel",
      onclick: () => this.togglePanel("teams") }, this.el("span", {}, name));
  }

  /** The members list's Invite members box: open for this team, with its link maker. */
  private inviteOpen: string | null = null;
  private inviter: ConnectCard | null = null;

  private renderRoomHeader(): void {
    if (!this.header) return;
    clear(this.header);
    this.header.removeAttribute("aria-hidden");
    if (!this.room) {
      if (!this.discovered && !this.roomWhy) {
        this.header.setAttribute("aria-hidden", "true");
        this.header.append(...roomHeadSkeleton(this.env.doc));
      } else {
        this.header.append(this.teamPicker("Teams"));
      }
      return;
    }
    const channel = this.room.channel;
    const team = this.teams.find((t) => t.channel === channel);
    // The invite key only adds members (spec §5.2): it is not one.
    const members = (team?.members ?? []).map(([pk]) => pk).filter((pk) => pk !== this.inviteKey);
    const added = this.addedExperts(channel);
    const open = this.panel === "members" && members.length + added.length > 0;
    // "4 members and 1 expert": experts are counted apart, since they are not members.
    const count = members.length + (members.length === 1 ? " member" : " members")
      + (added.length ? " and " + added.length + (added.length === 1 ? " expert" : " experts") : "");
    const name = this.teamLabel(team, channel);
    const tool = (id: "members" | "experts" | "more", label: string, controls: string) => {
      const expanded = this.panel === id || (id === "more" && this.panel === "files");
      return this.el("button", { type: "button", class: id + "-toggle", id: id + "-toggle", title: label,
        "aria-expanded": String(expanded), "aria-controls": expanded ? controls : null,
        disabled: id === "members" && !members.length && !added.length,
        onclick: () => this.togglePanel(id === "more" && this.panel === "files" ? "files" : id) },
        this.el("span", { class: "sr-only" }, label));
    };
    this.header.append(this.el("div", { class: "room-title" }, this.el("h2", {}, name), this.teamPicker(name)),
      this.el("div", { class: "room-tools" },
        tool("members", count, "members-list"),
        tool("experts", added.length ? "Add more experts" : "Add an expert", "experts-panel"),
        tool("more", "More options", this.panel === "files" ? "files-panel" : "more-panel")));
    if (this.panel === "more") {
      this.header.append(this.el("div", { class: "more-panel", id: "more-panel" },
        this.push?.button,
        this.el("button", { type: "button", id: "files-toggle", onclick: () => {
          this.filesWant = [];
          this.togglePanel("files");
        } }, "Files"),
        this.el("button", { type: "button", id: "quick-invite", disabled: !members.length, onclick: () => {
          this.panel = "members";
          this.toggleInvite(channel);
        } }, "Invite members"),
        this.el("a", { href: "/account" }, "My account"),
        this.el("button", { type: "button", class: "danger", disabled: this.leaving, onclick: () => void this.leave(channel) }, "Leave")));
    }
    if (this.panel === "experts") this.header.appendChild(this.expertsPanel(channel));
    if (this.panel === "files") {
      this.header.appendChild(this.el("section", { class: "files-panel", id: "files-panel", tabindex: "-1", "aria-labelledby": "files-title" },
        this.el("div", { class: "row" }, this.el("h2", { id: "files-title" }, "Files"),
          this.el("button", { type: "button", id: "files-close", class: "btn sm", "aria-label": "Close files",
            onclick: () => this.togglePanel("files") }, "Close")),
        this.settingForm(channel)));
    }
    if (!open) return;
    this.askProfiles(members);
    // You first, then by name.
    const sorted = [...members].sort((a, b) => (a === this.me ? -1 : b === this.me ? 1 : this.displayName(a).localeCompare(this.displayName(b))));
    const inviting = this.inviteOpen === channel && this.inviter?.channel === channel;
    this.header.appendChild(this.el("div", { class: "members-panel" },
      this.el("ul", { class: "members-list", id: "members-list", "aria-label": "Members" },
        ...sorted.map((pk) => this.el("li", { title: npubOf(pk) }, this.displayName(pk))),
        // Consultants, not members: listed here so the room shows who answers, in the experts' yellow.
        ...added.map((e) => this.el("li", { class: "expert", title: this.expertTitle(e) }, this.expertName(e),
          this.sellers.has(e.pubkey) && " · @" + this.expertHandle(e),
          !this.available(e) && this.el("button", { type: "button", class: "btn sm", "aria-label": "Remove " + this.expertHandle(e),
            disabled: this.rosterBusy.has(this.busyKey(channel, e)), onclick: () => void this.removeExpert(channel, e) }, "Remove")))),
      // Any member can invite (spec §5.2): the one place a team's invite link is made after its first.
      this.el("button", { type: "button", class: "btn ghost invite-toggle", id: "invite-toggle", "aria-expanded": String(inviting),
        "aria-controls": inviting ? "invite-members" : null, onclick: () => this.toggleInvite(channel) }, "Invite members"),
      inviting ? this.el("div", { id: "invite-members", class: "invite-members-box" }, this.inviter!.render(this.env.doc)) : null));
  }

  /** Open or close Invite members; opening reuses this tab's link for the team, else makes one. */
  private toggleInvite(channel: string): void {
    if (this.inviteOpen === channel) {
      this.closeInvite();
    } else {
      this.closeInvite();
      this.inviteOpen = channel;
      const api = new TeamApi(this.env.registrationUrl ?? REGISTRATION_URL, this.signer!, this.env.fetch);
      const inviter = new ConnectCard(channel, this.signer!, this.inviteKey, api, this.conn!, this.env.session,
        this.env.timers, () => this.env.now(), () => {
          if (this.inviter === inviter && this.room?.channel === channel) this.renderHeaderQuietly();
        }, "members");
      this.inviter = inviter;
      // The team's member list as the relay has it now (a live subscription may not carry a
      // replaced one): whether the invite key is still in it decides if a saved link is good.
      void this.conn!.query([{ kinds: [MEMBER_LIST_KIND], "#d": [channel], authors: [this.relayKey] }]).catch(() => [] as Event[]).then((events) => {
        if (this.inviter !== inviter || this.stopped) return;
        for (const ev of events) this.memberEvents.set(ev.id, ev);
        this.recompute();
        inviter.update(this.teams.find((t) => t.channel === channel));
      });
    }
    this.renderRoomHeader();
    this.header.querySelector<HTMLElement>("#invite-toggle")?.focus();
  }

  private closeInvite(): void {
    this.inviter?.stop();
    this.inviter = null;
    this.inviteOpen = null;
  }

  /**
   * The header again (a name loaded, an expert came or went), keeping the focus where it was: the
   * same form control, id or accessible name, else a fallback within the current disclosure.
   */
  private renderHeaderQuietly(): void {
    if (!this.header) return;
    // During notification lookup discovery has finished but the room still
    // shows its skeleton. Only renderRoom may switch that whole view at once.
    if (!this.room && this.composer?.querySelector(".sk-compose")) return;
    const a = this.env.doc.activeElement as HTMLElement | null;
    const inside = !!a && a !== this.header && this.header.contains(a);
    const inFiles = inside && a!.closest("#files-panel");
    const id = inside ? a!.id : "", label = inside ? a!.getAttribute("aria-label") : null;
    this.renderRoomHeader();
    if (!inside) return;
    // The cached settings form is reattached, unless permissions or allowed types changed.
    if (inFiles && this.header.contains(a) && !a!.matches(":disabled")) {
      a!.focus();
      return;
    }
    const same = (id ? this.header.querySelector<HTMLElement>("#" + id) : null)
      ?? [...this.header.querySelectorAll<HTMLElement>("button")].find((b) => label !== null && b.getAttribute("aria-label") === label);
    // A control the invite box no longer has (a link came or went): back to its button.
    const fallback = inFiles ? "#files-panel" : a!.closest("#invite-members") ? "#invite-toggle" : "#experts-toggle";
    (same ?? this.header.querySelector<HTMLElement>(fallback) ?? this.header.querySelector<HTMLElement>("#experts-toggle"))?.focus();
  }

  private renderMessages(scrollToEnd = false): void {
    if (!this.list || !this.room) return;
    if (scrollToEnd) this.pinned = true;
    const room = this.room;
    const atEnd = this.list.scrollHeight - this.list.scrollTop - this.list.clientHeight < 40;
    this.files.detach();
    clear(this.list);
    this.busy(this.list, !room.loadedHistory, "Loading messages");
    if (!room.loadedHistory) {
      const connecting = this.connect?.channel === room.channel && this.connect.active();
      if (connecting) this.list.append(...starterSkeleton(this.env.doc, !this.addedExperts(room.channel).length));
      else this.list.appendChild(messagesSkeleton(this.env.doc));
      return;
    }
    if (room.loadingOlder) this.list.appendChild(this.el("p", { class: "fine older" }, "Loading older messages…"));
    else if (!room.noOlder) this.list.appendChild(this.el("button", { type: "button", class: "btn ghost older", onclick: () => void this.loadOlder() }, "Load older messages"));
    const shown = [...room.messages.values()].sort(byTime);
    if (this.connect?.channel === room.channel && this.connect.active()) {
      this.list.append(this.connect.render(this.env.doc));
      if (!this.addedExperts(room.channel).length) this.list.append(this.expertOffer(room.channel));
    }
    else if (this.joinedStarter === room.channel) this.list.append(this.el("p", {class:"fine", role:"status"}, "A new member joined your team."));
    else if (!shown.length && !room.outgoing.size) this.list.appendChild(this.el("p", { class: "fine empty" }, "No messages yet. Say hello."));
    const roles = this.handleRoles(room.channel);
    let last = 0;
    for (const e of shown) {
      this.list.appendChild(this.messageRow(e, null, roles));
      last = Math.max(last, e.created_at);
    }
    room.lastShown = shown.at(-1) ?? null;
    for (const o of room.outgoing.values()) this.list.appendChild(this.messageRow(o.event, o, roles));
    for (const a of this.asks.get(room.channel) ?? []) this.list.appendChild(this.askRow(room.channel, a));
    if (last) this.markRead(room.channel, last);
    // On short screens keep the top of the invite visible instead of jumping to its footer.
    if ((shown.length || room.outgoing.size) && (scrollToEnd || atEnd)) this.list.scrollTop = this.list.scrollHeight;
    if (this.pushPreview) {
      const row = [...this.list.querySelectorAll<HTMLElement>(".msg")].find(el => el.dataset.id === this.pushPreview?.event);
      if (row) {
        row.classList.add("push-target");
        if (!this.pushPreview.scrolled) row.scrollIntoView?.({ block: "center" });
      }
      this.pushPreview.scrolled = true;
      this.pinned = this.list.scrollHeight - this.list.scrollTop - this.list.clientHeight < 40;
    }
    this.push?.updateFocus();
  }

  private messageRow(e: Event, out: Outgoing | null, roles?: HandleRoles): HTMLElement {
    const when = new Date(e.created_at * 1000);
    const line = this.rosterRow(e, out);
    if (line) return line;
    // An expert's answer is posted by the member who asked (expert.ts): shown under the expert's
    // name, with who posted it, since that member's key is what vouches for it.
    const tagged = e.tags.find((t) => t[0] === EXPERT_TAG)?.[1];
    const expert = tagged ? this.catalog().find((x) => x.pubkey === tagged) : undefined;
    const text = expert ? answerBody(e.content) : e.content;
    const who = expert
      ? [this.el("span", { class: "who", title: this.expertTitle(expert) }, this.expertName(expert)), this.el("span", { class: "tag" }, this.sellers.has(expert.pubkey) ? "Community expert" : "Expert"),
        this.el("span", { class: "via", title: npubOf(e.pubkey) }, "asked by " + this.displayName(e.pubkey))]
      : [this.el("span", { class: "who", title: npubOf(e.pubkey) }, this.displayName(e.pubkey))];
    const files = this.files.attachments(e, this.room?.channel ?? "");
    const stamp = this.el("time", { datetime: when.toISOString() }, when.toLocaleString([], { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" }));
    // Keep Sending out of the bubble's layout: a separate line expands short
    // replies and shifts the whole bottom-pinned feed when the relay confirms.
    const sending = !expert && out?.state === "pending";
    const row = this.el("article", { class: "msg" + (expert ? " expert" : e.pubkey === this.me ? " mine" : "") + (out ? " " + out.state : ""), "data-id": e.id },
      this.el("div", { class: "meta" }, ...who,
        sending ? this.el("span", { class: "sending-stamp", role: "status" }, stamp, this.el("span", {}, "Sending…")) : stamp),
      this.el("div", { class: "text", dir: "auto" }, ...renderText(this.env.doc, text, roles)),
      files);
    if (!sending) this.outStatus(row, out);
    return row;
  }

  // ---------------------------------------------------------------- attachments (docs/specs/web-chat-attachments.md)

  /** The team whose attachment setting is open under the header, and types a red chip asked to turn on. */
  private filesWant: Class[] = [];
  /** The open setting form, kept across header rebuilds so ticks in progress survive a name loading. */
  private setting?: { key: string; el: HTMLElement };
  /** Teams whose files are uploading now. */
  private sendingFiles = new Set<string>();

  private settingKey(channel: string): string {
    return JSON.stringify([channel, [...this.allowed(channel)], this.privileged(channel)]);
  }

  private settingForm(channel: string): HTMLElement {
    const key = this.settingKey(channel) + this.filesWant.join();
    if (this.setting?.key !== key) {
      this.setting = { key, el: this.files.settingControl(channel, types => this.saveSetting(channel, types), this.filesWant) };
    }
    return this.setting.el;
  }

  /** "Turn on" on a red chip: the setting opens with that type ticked; the owner saves it. */
  private openSetting(channel: string, types: Class[]): void {
    this.resetPanel();
    this.panel = "files";
    this.filesWant = types;
    this.renderRoomHeader();
    this.header.querySelector<HTMLElement>("#files-panel input:not(:disabled)")?.focus();
  }

  /** Publish the team's attachment setting (kind 9002); null when stored, else the reason it was not. */
  private async saveSetting(channel: string, types: Class[]): Promise<string | null> {
    let event: Event;
    try {
      event = await this.signer!.sign(settingTemplate(channel, types, Math.floor(this.env.now() / 1000)));
    } catch (e) {
      return e instanceof ExtensionError ? e.message : "Could not sign the change (" + String(e) + ").";
    }
    const r = await this.conn!.publish(event);
    if (!r.ok) return "The relay refused the change: " + r.reason;
    // The relay re-signs the team's 39000 with the new set: read it now rather than wait for it live.
    const got = await this.conn!.query([{ kinds: [CHANNEL_METADATA_KIND], "#d": [channel], authors: [this.relayKey] }]);
    if (this.stopped) return null;
    for (const e of got) this.memberEvents.set(e.id, e);
    this.filesWant = [];
    await this.afterMembershipChange();
    return null;
  }

  private lastTeam(channel?: string | null): string | null {
    if (!this.env.standalone) return null;
    const key = "chat.last." + this.me;
    try {
      if (channel === undefined) return this.env.local.getItem(key);
      if (channel === null) this.env.local.removeItem(key);
      else this.env.local.setItem(key, channel);
    } catch { /* A launch preference must not prevent opening the room. */ }
    return null;
  }

  private readDraft(channel: string): string {
    try { return this.env.session.getItem(this.draftKey(channel)) ?? ""; }
    catch { return ""; }
  }

  private draftKey(channel: string): string {
    return "maxplayer-draft:" + this.me + ":" + channel;
  }

  // Session only: keep text across room changes and updates, never enqueue a send.
  private saveDraft(channel: string, text: string): void {
    try {
      if (text) this.env.session.setItem(this.draftKey(channel), text);
      else {
        this.env.session.removeItem(this.draftKey(channel));
        this.env.session.removeItem(this.draftKey(channel) + ":mentions");
      }
    } catch { /* Storage full: leave the live composer usable. */ }
  }

  /** Send's label and state follow the files: "Uploading…" while they go up. */
  private refreshSend(channel: string): void {
    if (this.room?.channel !== channel) return;
    const button = this.composer?.querySelector<HTMLButtonElement>("#send-button");
    if (!button) return;
    const busy = this.sendingFiles.has(channel);
    button.disabled = busy || (!!this.env.standalone && this.connState !== "online");
    button.textContent = busy ? "Uploading…" : "↑";
    button.setAttribute("aria-label", busy ? "Uploading…" : "Send");
  }

  /** Upload every file, then post one kind 9 with an imeta per file (§4.3); nothing is posted until all are up. */
  private async sendWithFiles(channel: string, text: string, box: HTMLTextAreaElement, recipients: Map<string, string>, reset: () => void): Promise<void> {
    if (this.sendingFiles.has(channel)) return;
    this.sendingFiles.add(channel);
    this.refreshSend(channel);
    let imeta: string[][] | null;
    try {
      imeta = await this.files.upload(channel);
    } finally {
      this.sendingFiles.delete(channel);
      this.refreshSend(channel);
    }
    if (!imeta) {
      if (this.room?.channel === channel) this.showError(this.files.blocked(channel) ?? "Not every file is on the relay: fix or remove the ones in red, then Send again.");
      return;
    }
    if (!this.currentMentions(channel, recipients)) {
      if (this.room?.channel === channel) this.showError("Team mentions changed during upload. Choose the members again.");
      return;
    }
    // The box is emptied only now, and only if it still holds what was sent.
    if (box.value === text || (!text && !box.value.trim())) {
      box.value = "";
      reset();
      const draft = this.readDraft(channel);
      if (draft === text || (!text && !draft.trim())) this.saveDraft(channel, "");
    }
    await this.send(channel, text, recipients, imeta);
  }

  private outStatus(row: HTMLElement, out: Outgoing | null): void {
    if (out?.state === "pending") row.appendChild(this.el("p", { class: "fine status" }, "Sending…"));
    if (out?.state === "failed") {
      row.appendChild(this.el("p", { class: "error status", role: "alert" }, "Not sent: " + visibleText(out.reason) + " ",
        this.el("button", { type: "button", class: "btn ghost", onclick: () => void this.retry(out) }, "Retry")));
    }
  }

  /**
   * A roster line (expert.ts rosterTemplate) as one line across the chat, so every member sees an
   * expert come and go and knows it is not a new member. Null for any other message.
   */
  private rosterRow(e: Event, out: Outgoing | null): HTMLElement | null {
    const r = readRoster(e);
    const expert = r ? this.catalog().find((x) => x.pubkey === r.pubkey) : undefined;
    if (!r || !expert) return null;
    const who = this.displayName(e.pubkey);
    const name = this.el("strong", { class: "expert-name", title: this.expertTitle(expert) }, this.expertName(expert));
    const line = r.action === "added"
      ? [who + " added ", name, " as an expert. It is not a member: it sees only messages that mention @" + this.expertHandle(expert) + "."]
      : [who + " removed the expert ", name, "."];
    const row = this.el("div", { class: "msg roster" + (out ? " " + out.state : ""), "data-id": e.id, role: "note" },
      this.el("p", { class: "text" }, ...line));
    this.outStatus(row, out);
    return row;
  }

  // ---------------------------------------------------------------- send and leave

  private async send(channel: string, text: string, recipients: Map<string, string>, imeta: string[][] = []): Promise<void> {
    // Decided before sending: the question goes to the team as typed, and only the addressed text
    // goes to the expert, once the team has it.
    const added = this.addedExperts(channel);
    // Only official experts get the single-expert shortcut. Community requests require an @mention.
    const implicit = added.length === 1 && this.official().includes(added[0]!) && this.aloneHere(channel);
    const to = this.secretKey && text ? addressed(text, added, implicit, (e) => this.expertHandle(e)) : null;
    const tags = [...new Set(recipients.values())].map(pk => ["p", pk]);
    const event = await this.signMessage(channel, text, [...tags, ...imeta]);
    // Signed: the files are in the message now; a refusal keeps them there, with Retry.
    if (event && imeta.length) this.files.clear(channel);
    if (event && await this.deliver(channel, event) && to) for (const e of to.experts) this.askExpert(channel, e, to.ask);
  }

  private async signMessage(channel: string, text: string, tags: string[][]): Promise<Event | null> {
    try {
      return await this.signer!.sign(messageTemplate(channel, text, Math.floor(this.env.now() / 1000), tags));
    } catch (e) {
      this.showError(e instanceof ExtensionError ? e.message : "Could not sign the message (" + String(e) + ").");
      return null;
    }
  }

  private async deliver(channel: string, event: Event): Promise<boolean> {
    const box = this.outbox(channel);
    box.set(event.id, { event, state: "pending" });
    if (this.room?.channel === channel) this.renderMessages(true);
    const r = await this.conn!.publish(event);
    // The person may be in another team by now: the result is kept in that team's outbox and shown
    // when they come back to it.
    const cur = this.room?.channel === channel ? this.room : null;
    if (r.ok) {
      // Stored (OK true, or "duplicate:" when an earlier try already got through).
      box.delete(event.id);
      if (cur && !cur.messages.has(event.id)) this.addMessages([event]);
      else if (!cur) this.noteMessage(event);
      if (cur) this.renderMessages(true);
      this.renderSidebar();
    } else {
      box.set(event.id, { event, state: "failed", reason: r.reason });
      if (cur) this.renderMessages(true);
      else this.renderSidebar();
    }
    return r.ok;
  }

  /** A refused message was not stored: Retry signs a new event with a fresh created_at (spec §5.3). */
  private async retry(out: Outgoing): Promise<void> {
    this.warnIfDisconnected();
    const channel = out.event.tags.find((t) => t[0] === "h")?.[1];
    if (!channel) return;
    // The same message again, tags included: an expert's answer or roster line stays one. A roster
    // line is dated after the newest line for its expert, as when it was first made (postRoster).
    const roster = readRoster(out.event);
    // A roster line waits for any other line about the same expert (postRoster), one at a time.
    // Any other message once at a time too: a double click across a second would post it twice.
    const busy = roster ? channel + ":" + roster.pubkey : "retry:" + out.event.id;
    if (this.rosterBusy.has(busy)) return;
    this.rosterBusy.add(busy);
    try {
      await this.resend(channel, out, roster);
    } finally {
      this.rosterBusy.delete(busy);
    }
  }

  private async resend(channel: string, out: Outgoing, roster: ReturnType<typeof readRoster>): Promise<void> {
    const expert = roster ? this.catalog().find(x => x.pubkey === roster.pubkey) : undefined;
    if (roster?.action === "added" && (!expert || !this.available(expert))) {
      this.showError("This expert is not available for free right now.");
      return;
    }
    const prev = roster ? this.rosters.get(channel)?.get(roster.pubkey) : undefined;
    let event: Event | null;
    try {
      event = await this.signer!.sign({ kind: out.event.kind, created_at: Math.max(Math.floor(this.env.now() / 1000), prev ? prev.created_at + 1 : 0), tags: out.event.tags, content: out.event.content });
    } catch (e) {
      this.showError(e instanceof ExtensionError ? e.message : "Could not sign the message (" + String(e) + ").");
      event = null;
    }
    // Not signed (a locked extension, a cancelled prompt): the refused row and its Retry stay.
    if (!event) return;
    this.outbox(channel).delete(out.event.id);
    if (await this.deliver(channel, event) && roster) {
      this.noteRoster(channel, [event], false);
      if (expert && roster.action === "added") this.setLocal(channel, expert, true);
      // A removal the team now has: this browser's session with it ends too.
      if (expert && roster.action === "removed") await this.dropExpertHere(channel, expert);
    }
  }

  private async leave(channel: string): Promise<void> {
    const team = this.teams.find((t) => t.channel === channel);
    if (!this.env.confirm("Leave " + this.teamLabel(team, channel) + "? You stop getting its messages, and a member has to invite you again to come back.")) return;
    this.leaving = true;
    this.renderRoomHeader();
    let event: Event;
    try {
      event = await this.signer!.sign(leaveTemplate(channel, this.me, Math.floor(this.env.now() / 1000)));
    } catch (e) {
      this.leaving = false;
      this.renderRoomHeader();
      return this.showError(e instanceof ExtensionError ? e.message : "Could not sign the leave request (" + String(e) + ").");
    }
    const r = await this.conn!.publish(event);
    this.leaving = false;
    if (!r.ok) {
      this.renderRoomHeader();
      return this.showError("The relay did not let you leave: " + visibleText(r.reason));
    }
    this.memberEvents.set(event.id, event);
    // My sessions end; the team keeps its experts (no roster line: the others still use them).
    const closing = this.addedExperts(channel).map((e) => this.dropExpertHere(channel, e, false));
    this.rosters.delete(channel);
    // The relay's next 39002 drops me; until it arrives, the team is hidden here.
    this.saveDraft(channel, "");
    if (this.lastTeam() === channel) this.lastTeam(null);
    this.left.set(channel, event.created_at);
    this.teams = this.teams.filter((t) => t.channel !== channel);
    this.env.history.replaceState(null, "", this.env.location.pathname + this.env.location.search);
    this.closeRoom("You left " + this.teamLabel(team, channel) + ".");
    // The experts' close follow-ups (close() never throws: a relay failure only leaves a parked session).
    await Promise.all(closing);
  }

  private showError(text: string): void {
    const err = this.composer?.querySelector<HTMLElement>(".error");
    if (err) {
      err.textContent = text;
      err.hidden = false;
    } else if (this.stateLine) {
      this.stateLine.textContent = text;
      this.stateLine.hidden = false;
    }
  }

  stop(): void {
    this.env.doc.defaultView?.removeEventListener("online", this.resumeStart);
    this.stopped = true;
    this.shared = undefined;
    this.push?.stop();
    const viewport = this.env.doc.defaultView?.visualViewport;
    viewport?.removeEventListener("resize", this.fitViewport);
    viewport?.removeEventListener("scroll", this.fitViewport);
    this.fitViewport();
    this.feedResize?.disconnect();
    this.env.timers.clearTimeout(this.communityTimer);
    this.env.timers.clearTimeout(this.expiryTimer);
    this.env.doc.removeEventListener("click", this.dismissOutside, true);
    this.env.doc.removeEventListener("keydown", this.escapePanel);
    this.env.doc.removeEventListener("visibilitychange", this.onVisibility);
    if (this.addTeam) this.addTeam.disabled = true;
    this.env.timers.clearTimeout(this.starterTimer);
    this.connect?.stop();
    this.closeInvite();
    for (const s of this.sessions.values()) s.stop();
    this.conn?.stop();
  }

  // ---------------------------------------------------------------- experts (docs/specs/web-chat-experts.md)

  private sessions = new Map<string, ExpertSession>();
  private asks = new Map<string, Ask[]>();
  /** Per (team, expert): the previous question's run, so questions go one at a time and in order. */
  private chains = new Map<string, Promise<void>>();

  /** Per team, each expert's newest roster line (expert.ts teamRoster). */
  private rosters = new Map<string, Map<string, Event>>();

  private official(): Expert[] {
    return this.env.experts ?? EXPERTS;
  }

  private community = new Community();
  private sellers = new Map<string, Expert>();
  private communityReady = false;
  private communityTimer: unknown = null;
  private expiryTimer: unknown = null;
  private communitySearch: HTMLInputElement | null = null;

  private catalog(): Expert[] {
    return [...this.official(), ...this.sellers.values()];
  }

  private available(e: Expert): boolean {
    return !this.sellers.has(e.pubkey) || this.community.available(e.pubkey, Math.floor(this.env.now() / 1000));
  }

  // Apply a batch after EOSE, then only when availability changes, not on every heartbeat.
  private syncCommunity(): void {
    if (this.stopped) return;
    const now = Math.floor(this.env.now() / 1000);
    const keys = this.community.keys(now);
    this.env.timers.clearTimeout(this.expiryTimer);
    const expiry = this.community.nextExpiry(now);
    if (expiry !== null) {
      this.expiryTimer = this.env.timers.setTimeout(() => this.syncCommunity(), expiry * 1000 - this.env.now());
    }
    const fresh: Expert[] = [];
    for (const pubkey of keys) {
      if (this.sellers.has(pubkey)) continue;
      const e = { id: "community-" + pubkey, name: shortNpub(pubkey), pubkey, about: "Community expert" };
      this.sellers.set(pubkey, e);
      fresh.push(e);
    }
    this.updateHandles();
    this.communityReady = true;
    if (this.communitySearch || this.panel === "members") this.renderHeaderQuietly();
    this.refreshComposer();
    if (!fresh.length) return;
    this.askProfiles(fresh.map(e => e.pubkey));
    const channel = this.room?.channel;
    if (channel) void this.loadRoster(channel, fresh).then(() => {
      if (!this.stopped && this.room?.channel === channel) this.resumeAsks(channel, fresh);
    });
  }

  /** The expert's marketplace name (its profile's), else the catalog's until the profile loads. */
  expertName(e: Expert): string {
    return this.names.get(e.pubkey) ?? e.name;
  }

  private handleOwners = new Map<string, string>();
  private communityTags = new Map<string, string>();

  private updateHandles(): void {
    const reserved = new Set(this.official().flatMap(e => [e.id, this.expertHandle(e)]));
    const rostered = new Set<string>();
    for (const roster of this.rosters.values()) {
      for (const [key, line] of roster) if (readRoster(line)?.action === "added") rostered.add(key);
    }
    const names = new Map<string, string>();
    for (const e of this.sellers.values()) {
      if (this.available(e) || rostered.has(e.pubkey)) names.set(e.pubkey, this.expertName(e));
    }
    // Allocation needs a scratch map for collisions within the batch. Discovery alone
    // must not permanently reserve names, including temporary short-npub labels.
    this.communityTags = communityHandles(names, reserved, new Map(this.handleOwners));
    const before = this.handleOwners.size;
    for (const key of rostered) {
      const e = this.sellers.get(key) ?? this.official().find(x => x.pubkey === key);
      if (!e) continue;
      const tag = this.expertHandle(e);
      if (handleFor(tag) === tag && !this.handleOwners.has(tag)) this.handleOwners.set(tag, key);
    }
    if (this.handleOwners.size !== before) {
      try {
        this.env.local.setItem(this.expertsKey() + ":handles", JSON.stringify(Object.fromEntries(this.handleOwners)));
      } catch { /* Keep the page-local pins even if storage is full. */ }
    }
  }

  /** Official names and catalog ids take priority over community profiles. */
  expertHandle(e: Expert): string {
    if (this.sellers.has(e.pubkey)) return this.communityTags.get(e.pubkey) ?? e.id;
    const own = (x: Expert) => {
      const n = this.names.get(x.pubkey);
      return (n != null ? handleFor(n) : null) ?? x.id;
    };
    const h = own(e);
    if (h === e.id) return h;
    const owner = this.handleOwners.get(h);
    if (owner && owner !== e.pubkey) return e.id;
    return this.official().some((x) => x !== e && (own(x) === h || x.id === h)) ? e.id : h;
  }

  /**
   * What the expert's marketplace profile says about it (kind 0 `about`: the model it runs, then what
   * it is for), else the catalog's line until the profile loads or when it has none.
   */
  expertAbout(e: Expert): string {
    const p = this.profiles.get(e.pubkey);
    if (p) {
      try {
        const about = JSON.parse(p.content)?.about;
        if (typeof about === "string" && about.trim()) return visibleText(about.trim().slice(0, 1000));
      } catch {
        // A profile that is not JSON says nothing about the expert.
      }
    }
    return e.about;
  }

  private expertTitle(e: Expert): string {
    return "Expert · sees only messages that mention @" + this.expertHandle(e);
  }

  /** Request official profiles now; discover free community experts without delaying the room. */
  private loadExperts(): void {
    const official = this.official().map(e => e.pubkey);
    this.askProfiles(official);
    const since = Math.floor(this.env.now() / 1000) - LIVE_SECONDS;
    this.conn!.subscribe("community", [{ kinds: [HEARTBEAT_KIND], "#d": [SELLER], since }], event => {
      if (event.pubkey === this.me || official.includes(event.pubkey)) return;
      const now = Math.floor(this.env.now() / 1000);
      const was = this.community.available(event.pubkey, now);
      this.community.update(event, now);
      if (this.communityReady && was !== this.community.available(event.pubkey, now)) {
        this.env.timers.clearTimeout(this.communityTimer);
        this.communityTimer = this.env.timers.setTimeout(() => this.syncCommunity(), 100);
      }
    }, () => this.syncCommunity());
  }

  /**
   * Each expert's newest roster line in the team, however old: one filter per expert on its exact
   * "a" tag with limit 1, so many lines about one expert never push another's out of the answer.
   */
  private async loadRoster(channel: string, experts = this.catalog()): Promise<void> {
    let complete = true;
    const got: Event[] = [];
    const filters: Filter[] = experts.map((e) => ({ kinds: [9], "#h": [channel], "#a": [rosterAddress(e.pubkey)], limit: 1 }));
    try {
      for (const part of chunks(filters, FILTERS_PER_REQ)) got.push(...await this.conn!.query(part, () => { complete = false; }));
    } catch {
      return;
    }
    if (this.stopped) return;
    this.noteRoster(channel, got.filter((e) => isTeamMessage(e, channel, this.inviteKey)));
    if (complete && experts.some(e => !this.sellers.has(e.pubkey))) void this.announceLocal(channel);
  }

  /**
   * New roster lines for a team: the experts it has may change. One that went away ends this
   * browser's session with it (no line: the person who removed it posted one).
   */
  private noteRoster(channel: string, lines: Event[], drop = true): void {
    const before = this.addedExperts(channel);
    const cur = this.rosters.get(channel) ?? new Map<string, Event>();
    this.rosters.set(channel, teamRoster([...cur.values(), ...lines], this.catalog()));
    const after = this.addedExperts(channel);
    const gone = before.filter((e) => !after.includes(e));
    if (drop) for (const e of gone) void this.dropExpertHere(channel, e, false);
    if (after.length !== before.length || gone.length) {
      this.updateHandles();
      if (this.room?.channel === channel) {
        this.renderHeaderQuietly();
        this.refreshComposer();
      }
    }
  }

  /**
   * An expert added here before roster lines existed has no line, so the team never heard of it:
   * say so once, now that the full roster shows nobody did.
   */
  private async announceLocal(channel: string): Promise<void> {
    // Once per team and page: a second roster read (back to the team mid-read) must not post twice.
    if (!this.secretKey || this.announced.has(channel)) return;
    this.announced.add(channel);
    const roster = this.rosters.get(channel);
    const ids = this.localExperts(channel);
    for (const e of this.official().filter((x) => ids.includes(x.id) && !roster?.has(x.pubkey))) await this.postRoster(channel, e, "added");
  }

  private expertsKey(): string {
    return EXPERTS_KEY + ":" + this.me;
  }

  private expertLists(): Record<string, string[]> {
    try {
      const v = JSON.parse(this.env.local.getItem(this.expertsKey()) ?? "{}");
      return v && typeof v === "object" && !Array.isArray(v) ? v : {};
    } catch {
      return {};
    }
  }

  private localExperts(channel: string): string[] {
    const ids = this.expertLists()[channel];
    return Array.isArray(ids) ? ids.filter((x): x is string => typeof x === "string") : [];
  }

  /**
   * The team's experts, in catalog order: each expert's newest roster line decides; an expert with
   * no line yet counts when it was added in this browser.
   */
  addedExperts(channel: string): Expert[] {
    const roster = this.rosters.get(channel);
    const ids = this.localExperts(channel);
    return this.catalog().filter((e) => {
      const line = roster?.get(e.pubkey);
      return line ? readRoster(line)!.action === "added" : ids.includes(e.id);
    });
  }

  private setLocal(channel: string, e: Expert, on: boolean): void {
    // Only official experts predate the team roster. Never persist a community Add, even on Retry.
    if (on && this.sellers.has(e.pubkey)) return;
    const all = this.expertLists();
    const ids = this.localExperts(channel).filter((x) => x !== e.id);
    if (on) ids.push(e.id);
    if (ids.length) all[channel] = ids;
    else delete all[channel];
    this.env.local.setItem(this.expertsKey(), JSON.stringify(all));
  }

  /** A roster line for (team, expert) is being signed or sent: Add and Remove wait for it. */
  private rosterBusy = new Set<string>();
  /** Teams whose experts added here before roster lines were announced (announceLocal) on this page. */
  private announced = new Set<string>();

  private busyKey(channel: string, e: Expert): string {
    return channel + ":" + e.pubkey;
  }

  /**
   * A roster line to the team. It counts here once the relay stored it, so a refused one changes
   * nothing (it shows with Retry, as any message). One at a time per (team, expert).
   */
  /** True once the relay stored the line. */
  private async postRoster(channel: string, e: Expert, action: RosterAction): Promise<boolean> {
    const busy = this.busyKey(channel, e);
    if (this.rosterBusy.has(busy)) return false;
    this.rosterBusy.add(busy);
    this.renderHeaderQuietly();
    try {
      // Newer than the line it replaces, even within the same second or against a member's clock
      // that runs ahead: the newest line decides, and a tie would go to whichever id is lower.
      const prev = this.rosters.get(channel)?.get(e.pubkey);
      const at = Math.max(Math.floor(this.env.now() / 1000), prev ? prev.created_at + 1 : 0);
      let event: Event;
      try {
        event = await this.signer!.sign(rosterTemplate(channel, e, this.expertName(e), this.expertHandle(e), action, at));
      } catch (err) {
        this.showError("Could not sign the note that you " + (action === "added" ? "added " : "removed ") + this.expertName(e) + " (" + String(err) + ").");
        return false;
      }
      // Mine: the caller does what it changes here (removeExpert ends the session itself).
      if (!await this.deliver(channel, event)) return false;
      this.noteRoster(channel, [event], false);
      if (action === "added") this.setLocal(channel, e, true);
      return true;
    } finally {
      this.rosterBusy.delete(busy);
      if (this.room?.channel === channel) {
        this.renderHeaderQuietly();
        this.refreshComposer();
      }
    }
  }

  /** Nobody but me (and the invite key, which only adds members) is in the team. */
  private aloneHere(channel: string): boolean {
    const team = this.teams.find((t) => t.channel === channel);
    return !!team && !team.members.some(([pk]) => pk !== this.me && pk !== this.inviteKey);
  }

  private sessionKey(channel: string, e: Expert): string {
    return EXPERT_SESSION_KEY + ":" + this.me + ":" + channel + ":" + e.id;
  }

  private expertPort(): ExpertPort {
    const conn = this.conn!;
    return {
      me: this.me, secretKey: this.secretKey!,
      publish: (e) => conn.publish(e), subscribe: (id, f, on) => conn.subscribe(id, f, on), unsubscribe: (id) => conn.unsubscribe(id),
      fetch: this.env.fetch, provisionPath: PRIVATE_JOBS_PATH,
      // The relay checks the signed URL against its own host, which the rewrite forwards to.
      provisionUrl: this.env.relayUrl.replace(/^ws/, "http").replace(/\/+$/, "") + PRIVATE_JOBS_PATH,
      now: () => this.env.now(), sleep: (ms) => this.env.sleep(ms), service: this.env.serviceKey,
    };
  }

  private session(channel: string, e: Expert): ExpertSession {
    const key = this.sessionKey(channel, e);
    let s = this.sessions.get(key);
    if (s) return s;
    let saved: SessionState | null = null;
    try {
      const v = JSON.parse(this.env.local.getItem(key) ?? "null");
      if (v && v.v === 1 && v.expert === e.pubkey) saved = v;
    } catch {
      saved = null;
    }
    s = new ExpertSession(this.expertPort(), e, saved, (st) => {
      if (st) this.env.local.setItem(key, JSON.stringify(st));
      else this.env.local.removeItem(key);
    });
    this.sessions.set(key, s);
    return s;
  }

  private addExpert(channel: string, e: Expert): void {
    if (!this.available(e)) {
      this.renderHeaderQuietly();
      return;
    }
    if (!this.secretKey || this.rosterBusy.has(this.busyKey(channel, e))) return;
    const had = this.addedExperts(channel).includes(e);
    // Added here once the team has the line (postRoster), so a refused add leaves nothing behind.
    // Added: back to the conversation, the box saying how to ask.
    this.resetPanel();
    if (this.room?.channel === channel) this.renderRoom();
    this.env.root.querySelector<HTMLElement>("#compose")?.focus();
    // The line every member sees: an expert joined the conversation, not a new member.
    if (!had) void this.postRoster(channel, e, "added");
  }

  /**
   * Remove for the whole team: a roster line, then this browser's session ends. A refused line
   * changes nothing: the team still has the expert, and so does this page (Retry finishes it).
   */
  private async removeExpert(channel: string, e: Expert): Promise<void> {
    // A second click while the first removal is on its way does nothing.
    if (this.rosterBusy.has(this.busyKey(channel, e))) return;
    const had = this.addedExperts(channel).includes(e);
    if (had && !await this.postRoster(channel, e, "removed")) return;
    await this.dropExpertHere(channel, e);
  }

  /** This browser stops using the expert in this team: its questions are dropped and its session closed. */
  private async dropExpertHere(channel: string, e: Expert, render = true): Promise<void> {
    this.setLocal(channel, e, false);
    const asks = this.asks.get(channel) ?? [];
    this.asks.set(channel, asks.filter((a) => a.expert !== e));
    // Its "Thinking…" rows go now, even when the caller renders nothing else.
    if (!render && asks.some((a) => a.expert === e)) this.renderAsks(channel);
    const key = this.sessionKey(channel, e);
    // Already closing (my own removal line echoed back, say): one close follow-up, not two.
    const closing = this.closingSessions.has(key);
    const s = this.sessions.get(key) ?? (!closing && this.env.local.getItem(key) && this.secretKey && this.conn ? this.session(channel, e) : null);
    this.sessions.delete(key);
    this.chains.delete(key);
    if (render && this.room?.channel === channel) this.renderRoom();
    if (!s) {
      if (!closing) this.env.local.removeItem(key);
      return;
    }
    this.closingSessions.add(key);
    try {
      // Ends the expert's parked session; a session that was never awarded just goes.
      await s.close();
    } finally {
      this.closingSessions.delete(key);
    }
    // Re-added while closing: the new session owns the key now.
    if (!this.sessions.has(key)) this.env.local.removeItem(key);
  }

  private closingSessions = new Set<string>();

  /** A question the page was waiting on when it closed: picked up again, without re-posting it. */
  private resumeAsks(channel: string, only?: Expert[]): void {
    if (!this.secretKey) return;
    for (const e of this.addedExperts(channel)) {
      if (only && !only.includes(e)) continue;
      const key = this.sessionKey(channel, e);
      if (this.chains.has(key)) continue;
      const pending = this.session(channel, e).pending();
      if (pending) this.askExpert(channel, e, pending);
    }
  }

  private askExpert(channel: string, expert: Expert, text: string): void {
    const ask: Ask = { expert, text, phase: "waiting" };
    this.asks.set(channel, [...(this.asks.get(channel) ?? []), ask]);
    this.renderAsks(channel);
    const key = this.sessionKey(channel, expert);
    // Removing the expert drops its asks; a dropped ask never runs, even if the expert is added again.
    const live = () => !this.stopped && this.addedExperts(channel).includes(expert) && (this.asks.get(channel) ?? []).includes(ask);
    const run = (this.chains.get(key) ?? Promise.resolve()).then(async () => {
      if (!live()) return this.dropAsk(channel, ask);
      try {
        if (!this.available(expert)) throw new Error("This expert is no longer available for free.");
        const answer = await this.session(channel, expert).ask(text, (p) => {
          ask.phase = p;
          this.renderAsks(channel);
        });
        if (!live()) return this.dropAsk(channel, ask);
        this.dropAsk(channel, ask);
        await this.postAnswer(channel, expert, answer);
      } catch (e) {
        if (e instanceof ExpertError && e.code === "stopped") return;
        ask.phase = "error";
        ask.error = e instanceof Error ? e.message : String(e);
        this.renderAsks(channel);
      }
    });
    this.chains.set(key, run.catch(() => undefined));
  }

  private dropAsk(channel: string, ask: Ask): void {
    this.asks.set(channel, (this.asks.get(channel) ?? []).filter((a) => a !== ask));
    this.renderAsks(channel);
  }

  private renderAsks(channel: string): void {
    if (this.room?.channel === channel && this.room.loadedHistory) this.renderMessages(true);
  }

  /**
   * The checked answer, posted to the team by me: kind 9 like any message, tagged with the expert
   * and its result id, headed with the expert's name for plain clients, split if it is long.
   */
  private async postAnswer(channel: string, expert: Expert, a: Answer): Promise<void> {
    const name = this.expertName(expert);
    const notes: string[] = [];
    if (a.restarted || a.contextReset) notes.push("(" + name + " started a new conversation, so it does not remember earlier questions.)");
    if (a.status === "out_of_time") notes.push("(" + name + " ran out of time, so this answer may be incomplete.)");
    const prefix = answerPrefix(name);
    const parts = splitAnswer(a.text + (notes.length ? "\n\n" + notes.join("\n") : ""), MAX_TEXT_CHARS - prefix.length - 12);
    for (let i = 0; i < parts.length; i++) {
      const content = prefix + (parts.length > 1 ? "(" + (i + 1) + "/" + parts.length + ") " : "") + parts[i];
      let event: Event;
      try {
        event = await this.signer!.sign({ kind: 9, created_at: Math.floor(this.env.now() / 1000), tags: [["h", channel], [EXPERT_TAG, expert.pubkey, a.result]], content });
      } catch (e) {
        return this.showError("Could not sign " + name + "'s answer (" + String(e) + ").");
      }
      await this.deliver(channel, event);
    }
  }

  private askRow(channel: string, a: Ask): HTMLElement {
    const failed = a.phase === "error";
    return this.el("div", { class: "msg expert asking" + (failed ? " failed" : ""), role: failed ? "alert" : "status" },
      this.el("div", { class: "meta" }, this.el("span", { class: "who" }, this.expertName(a.expert)), this.el("span", { class: "tag" }, this.sellers.has(a.expert.pubkey) ? "Community expert" : "Expert")),
      failed
        ? this.el("p", { class: "error status" }, visibleText(a.error ?? "Something went wrong.") + " ",
          this.el("button", { type: "button", class: "btn ghost", onclick: () => {
            this.dropAsk(channel, a);
            this.askExpert(channel, a.expert, a.text);
          } }, "Ask again"),
          this.el("button", { type: "button", class: "btn ghost", onclick: () => this.dropAsk(channel, a) }, "Dismiss"))
        : this.el("p", { class: "text thinking" }, ASK_LABEL[a.phase as Phase | "waiting"]));
  }

  private composePlaceholder(channel: string): string {
    const added = this.addedExperts(channel);
    const first = added.find(e => this.available(e));
    // A key in a browser extension cannot ask experts here (send ignores mentions): no hint to.
    if (!first || !this.secretKey) return "Message " + this.teamLabel(this.teams.find(t => t.channel === channel), channel);
    return added.length === 1 && this.official().includes(added[0]!) && this.aloneHere(channel) ? "Ask " + this.expertName(added[0]!)
      : "Message";
  }

  /** The box's hint again (a name loaded, an expert came or went) without rebuilding it: the draft stays. */
  private refreshComposer(): void {
    const box = this.composer?.querySelector<HTMLTextAreaElement>("#compose");
    if (box && this.room) box.placeholder = this.composePlaceholder(this.room.channel);
  }

  // Visual only: a handle in text is not evidence of a notification or an expert job.
  private handleRoles(channel: string): HandleRoles {
    const roles = new Map<string, "member" | "expert">();
    for (const m of this.mentionOptions(channel)) if (m.member) roles.set(m.handle, "member");
    // The picker omits the viewer, but incoming messages can address them.
    const mine = handleFor(this.names.get(this.me) ?? shortNpub(this.me));
    if (mine) roles.set(mine, "member");
    for (const e of this.addedExperts(channel)) roles.set(this.expertHandle(e), "expert");
    return roles;
  }

  private mentionOptions(channel: string): Mention[] {
    const experts = this.addedExperts(channel);
    const reserved = new Set(experts.map(e => this.expertHandle(e)));
    const names = new Map<string, string>();
    for (const [pk] of this.teams.find(t => t.channel === channel)?.members ?? []) {
      if (pk === this.me || pk === this.inviteKey) continue;
      names.set(pk, handleFor(this.displayName(pk)) ?? "member-" + pk.slice(0, 8));
    }
    const handles = communityHandles(names, reserved, new Map());
    return [
      ...Array.from(handles, ([pubkey, handle]) => ({ pubkey, handle, name: this.displayName(pubkey), member: true })),
      ...experts.filter(e => this.available(e)).map(e => ({
        pubkey: e.pubkey, handle: this.expertHandle(e), name: this.expertName(e), member: false,
      })),
    ];
  }

  // Never redirect a selected handle to a new member or a newly added expert.
  private currentMentions(channel: string, selected: Map<string, string>): boolean {
    if (!selected.size) return true;
    const options = this.mentionOptions(channel).filter(m => m.member);
    const members = new Set(options.map(m => m.pubkey));
    const owners = new Map(options.map(m => [m.handle, m.pubkey]));
    const experts = new Set(this.addedExperts(channel).map(e => this.expertHandle(e)));
    // A profile can arrive after selection. Keep the pinned key unless it left or the handle was taken.
    return [...selected].every(([handle, pk]) => members.has(pk) && !experts.has(handle)
      && (!owners.has(handle) || owners.get(handle) === pk));
  }

  /**
   * "@" in the box lists members and experts, as Discord and X list people: typing narrows the list,
   * Up and Down choose, Enter or Tab (or a click) put the whole handle in, Escape closes it. So the
   * person sees who a mention reaches before sending.
   */
  private mentionPicker(channel: string, box: HTMLTextAreaElement) {
    const draft = this.draftKey(channel) + ":mentions";
    const selected = new Map<string, string>();
    try {
      const saved = JSON.parse(this.env.session.getItem(draft) ?? "[]");
      for (const [handle, pk] of saved) if (typeof handle === "string" && typeof pk === "string" && /^[0-9a-f]{64}$/.test(pk)) selected.set(handle, pk);
    } catch { /* No saved picks. */ }
    const prune = () => {
      // Only explicit picker selections notify. Pasted or quoted text cannot ping a team.
      if (!selected.size) return;
      const tokens = new Set(Array.from(box.value.matchAll(/(?:^|[\s(])@([\w-]+)/g), m => m[1]!.toLowerCase()));
      for (const handle of selected.keys()) if (!tokens.has(handle)) selected.delete(handle);
    };
    prune();
    const save = () => {
      this.saveDraft(channel, box.value);
      prune();
      try {
        if (selected.size) this.env.session.setItem(draft, JSON.stringify([...selected]));
        else this.env.session.removeItem(draft);
      } catch { /* Still usable without storage. */ }
    };
    box.addEventListener("input", save);
    const list = this.el("ul", { class: "mention-list", id: "mention-list", role: "listbox", "aria-label": "Team members and experts", hidden: true });
    // A combobox whose popup is the list (ARIA 1.2): expanded while it shows.
    box.setAttribute("role", "combobox");
    box.setAttribute("aria-controls", "mention-list");
    box.setAttribute("aria-expanded", "false");
    let shown: Mention[] = [];
    let active = 0;
    // Where the "@" being completed starts in the box.
    let at = -1;
    const close = () => {
      shown = [];
      at = -1;
      clear(list);
      list.hidden = true;
      box.setAttribute("aria-expanded", "false");
      box.removeAttribute("aria-activedescendant");
    };
    const pick = (e: Mention) => {
      const caret = box.selectionStart ?? box.value.length;
      const insert = "@" + e.handle + " ";
      box.value = box.value.slice(0, at) + insert + box.value.slice(caret);
      if (e.member) selected.set(e.handle, e.pubkey);
      save();
      const to = at + insert.length;
      box.setSelectionRange(to, to);
      close();
      box.focus();
    };
    const draw = () => {
      clear(list);
      shown.forEach((e, i) => {
        list.appendChild(this.el("li", { id: "mention-" + i, role: "option", class: "mention" + (i === active ? " active" : ""), "aria-selected": String(i === active),
          // Keeps the focus (and the caret) in the box.
          onmousedown: (ev) => ev.preventDefault(),
          onclick: () => pick(e) },
          this.el("span", { class: e.member ? "member-handle" : "expert-handle", title: e.name + " · " + npubOf(e.pubkey) }, "@" + e.handle),
          this.el("span", { class: "mention-role" }, e.member ? "Member" : "Expert")));
      });
      list.hidden = !shown.length;
      if (active === 0) list.scrollTop = 0;
      box.setAttribute("aria-expanded", String(!!shown.length));
      if (shown.length) box.setAttribute("aria-activedescendant", "mention-" + active);
      else box.removeAttribute("aria-activedescendant");
    };
    const update = () => {
      const caret = box.selectionStart ?? box.value.length;
      // The same rule as a mention (expert.ts addressed): at the start, or after a space or "(".
      const m = /(^|[\s(])@([\w-]*)$/.exec(box.value.slice(0, caret));
      if (!m) return close();
      const q = m[2]!.toLowerCase();
      const options = this.mentionOptions(channel);
      const hit = (e: Mention, f: (s: string) => boolean) => f(e.handle) || f(e.name.toLowerCase());
      const first = options.filter(e => hit(e, s => s.startsWith(q)));
      const next = [...first, ...options.filter(e => !hit(e, s => s.startsWith(q)) && hit(e, s => s.includes(q)))];
      if (next.length !== shown.length || next.some((e, i) => e.handle !== shown[i]?.handle)) active = 0;
      at = caret - m[2]!.length - 1;
      shown = next;
      draw();
    };
    box.addEventListener("input", update);
    box.addEventListener("click", update);
    box.addEventListener("keyup", (ev) => {
      if (["ArrowLeft", "ArrowRight", "Home", "End"].includes((ev as KeyboardEvent).key)) update();
    });
    box.addEventListener("blur", close);
    const key = (k: KeyboardEvent): boolean => {
      if (list.hidden || !shown.length || k.isComposing) return false;
      if (k.key === "ArrowDown" || k.key === "ArrowUp") {
        active = (active + (k.key === "ArrowDown" ? 1 : shown.length - 1)) % shown.length;
        k.preventDefault();
        draw();
        list.children[active]?.scrollIntoView?.({ block: "nearest" });
        return true;
      }
      // Shift+Tab still moves the focus back.
      if ((k.key === "Enter" || k.key === "Tab") && !k.shiftKey) {
        k.preventDefault();
        pick(shown[active]!);
        return true;
      }
      if (k.key === "Escape") {
        // Only the list closes, not the experts or members disclosure above.
        k.preventDefault();
        k.stopPropagation();
        close();
        return true;
      }
      return false;
    };
    return { list, key, recipients: () => { prune(); return new Map(selected); }, reset: () => { close(); selected.clear(); } };
  }

  private expertsPanel(channel: string): HTMLElement {
    const search = this.communitySearch;
    const panel = this.el("section", { class: "experts-panel", id: "experts-panel", "aria-label": "Experts" });
    const title = this.el("h2", {}, search ? "All experts" : "Maxplayer experts");
    const swap = (input: HTMLInputElement | null) => {
      this.communitySearch = input;
      this.renderRoomHeader();
      this.header.querySelector<HTMLElement>(input ? "#experts-back" : "#experts-all")?.focus();
    };
    if (search) {
      panel.append(this.el("div", { class: "expert-bar" },
        this.el("button", { id: "experts-back", type: "button", class: "btn sm", "aria-label": "Back to Maxplayer experts", onclick: () => swap(null) }, "←"), title), this.el("div", { class: "expert-search" }, search));
    } else {
      panel.append(this.el("div", { class: "expert-bar" }, title,
        this.el("button", { id: "experts-all", type: "button", class: "btn sm", onclick: () => {
          swap(this.el("input", { type: "search", id: "expert-search", autocomplete: "off", placeholder: "Search by name or skill", "aria-label": "Search by name or skill" }));
        } }, "All experts")));
    }
    panel.append(this.el("p", { class: "fine" }, (search ? "Free experts from the community." : "Free experts from Maxplayer.") + " Experts only see messages you address to them."));
    if (!this.secretKey) panel.append(this.el("p", { class: "note" }, "Experts need a key kept by this page. Your key is in a browser extension, which cannot open experts' private answers here yet."));
    const list = this.el("ul", { class: "experts-list" });
    panel.append(list);
    const draw = () => {
      const added = this.addedExperts(channel);
      const query = search?.value.trim().toLowerCase() ?? "";
      const experts = search ? [...this.sellers.values()].filter(e => this.available(e))
        .sort((a, b) => this.expertName(a).localeCompare(this.expertName(b))) : this.official();
      clear(list);
      for (const e of experts) {
        const name = this.expertName(e), handle = "@" + this.expertHandle(e), about = this.expertAbout(e);
        if (query && ![name, handle, about].some(s => s.toLowerCase().includes(query))) continue;
        const has = added.includes(e);
        list.append(this.el("li", { class: "expert-card" },
          this.el("div", { class: "expert-head", title: npubOf(e.pubkey) }, this.el("strong", {}, name), this.el("span", { class: "expert-handle" }, handle)),
          this.el("p", { class: "fine" }, about),
          this.el("button", { type: "button", id: "expert-" + e.pubkey, class: "btn sm" + (has ? " ghost" : " primary"),
            disabled: (!this.secretKey && !has) || this.rosterBusy.has(this.busyKey(channel, e)),
            "aria-label": (has ? "Remove " : "Add ") + name + (search ? " " + handle : ""),
            onclick: () => has ? void this.removeExpert(channel, e) : this.addExpert(channel, e) }, has ? "Remove" : "Add")));
      }
      if (search && !list.children.length) list.append(this.el("li", { class: "expert-empty", role: "status" },
        !this.communityReady ? "Looking for experts…" : query ? "No matching experts." : "No free community experts available right now."));
    };
    if (search) search.oninput = draw;
    draw();
    return panel;
  }

  /** Beside "Connect your agent" in a new team: the other way to start (no agent needed). */
  private expertOffer(channel: string): HTMLElement {
    // One action: the panel lists every expert, says what they see and lets you add one.
    const title = "Connect an expert";
    return this.el("section", { class: "connect-frame expert-offer", "aria-label": title },
      this.el("h2", {}, title),
      this.el("p", {}, EXPERT_OFFER_COPY),
      this.el("button", { type: "button", class: "btn primary", onclick: () => {
        this.resetPanel();
        this.panel = "experts";
        this.renderRoomHeader();
        this.header.querySelector<HTMLElement>("#experts-panel")?.scrollIntoView?.({ block: "nearest" });
        this.header.querySelector<HTMLElement>("#experts-panel button")?.focus();
      } }, "Browse experts"));
  }
}
