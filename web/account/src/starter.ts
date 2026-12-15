/** The browser, never the signup service, signs team creation and member additions. */
import type { Event } from "nostr-tools/pure";
import type { TeamEntry } from "./teams.ts";
import { normalizeLabel, normalizeTeamName } from "./label.ts";
import { h } from "./dom.ts";
import type { TeamApi } from "./team-api.ts";
import type { Connection, Timers } from "./connection.ts";
import type { Signer } from "./signer.ts";
import { inviteSkeleton } from "./skeleton.ts";

import { sha256 } from "@noble/hashes/sha2.js";
import { bytesToHex } from "@noble/hashes/utils.js";

// RFC 9562 UUIDv8 (application-defined SHA-256 namespace). An ID is not
// authority: only our signed creation and the relay's owner roster count.
export function starterId(pubkey: string): string {
  const bytes = sha256(new TextEncoder().encode("maxplayer:starter:v1:" + pubkey)).slice(0, 16);
  bytes[6] = (bytes[6]! & 15) | 0x80;
  bytes[8] = (bytes[8]! & 63) | 0x80;
  const id = bytesToHex(bytes);
  return [id.slice(0,8), id.slice(8,12), id.slice(12,16), id.slice(16,20), id.slice(20)].join("-");
}

const CHANNEL = /^[0-9a-f]{8}-[0-9a-f]{4}-[48][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
export const MARKER = "starter-v1";

export function starterTemplate(channel: string, me: string, label: string | null, created_at: number) {
  const name = label && normalizeLabel(label);
  return teamTemplate(channel, me, name ? name.slice(0, 57).trimEnd() + "'s Team" : "My Team", created_at, MARKER);
}

export const MANUAL = "web-team-v1";

export function teamTemplate(channel: string, me: string, name: string, created_at: number, marker = MANUAL) {
  if (!CHANNEL.test(channel) || normalizeTeamName(name) !== name) throw new Error("Invalid team");
  return { kind: 9007, created_at, content: "", tags: [
    ["h", channel], ["name", name],
    ["visibility", "private"], ["channel_type", "stream"],
    ["about", "maxplayer-team/1 " + me], ["client", marker],
  ] };
}

/** Only our own signed creation, backed by the relay's private metadata and current owner role. */
export function ownWebTeam(events: Event[], teams: TeamEntry[], me: string, markers = [MARKER, MANUAL]): TeamEntry | undefined {
  return teams.find(t => t.members.some(([pk, role]) => pk === me && role === "owner") &&
    events.some(e => e.kind === 9007 && e.pubkey === me &&
      e.tags.some(([k,v]) => k === "h" && v === t.channel) &&
      e.tags.some(([k,v]) => k === "client" && v && markers.includes(v))));
}

interface Link { link: string; expires: number }

/** Cache the bearer link only in this tab, scoped to signer and room, never in a team message. */
export class ConnectCard {
  /**
   * Links being made, per tab key (signer, team): the first-team card and the members list's box
   * for the same team share one request instead of each adding the invite key and making a link.
   */
  private static making = new Map<string, Promise<Link>>();
  private link: Link | null = null;
  private reveal = false;
  private state: "idle" | "loading" | "failed" | "expired" | "joined" = "idle";
  private readonly key: string;
  private hasInviteKey = false;
  private expiry: unknown = null;

  /**
   * `members`: the members list's Invite members box, for any member of any team (the relay takes
   * the invite key's 9000 from members, and the service checks the inviter is one). Otherwise the
   * first-team card, which retires when someone joins. Both reuse this tab's link for the team.
   */
  constructor(readonly channel: string, private signer: Signer, private inviteKey: string,
              private api: TeamApi, private conn: Connection, private session: Storage,
              private timers: Timers, private now: () => number, private refresh: () => void,
              private readonly mode: "starter" | "members" = "starter") {
    this.key = "maxplayer-connect:" + signer.pubkey + ":" + channel;
  }

  private valid(l: Link): boolean {
    return typeof l.link === "string" && /^https:\/\/www\.maxplayer\.ai\/join\/[A-Za-z0-9_-]{43}$/.test(l.link)
      && Number.isFinite(l.expires) && l.expires > this.now();
  }

  private show(l: Link): void {
    this.link = l;
    this.reveal = true;
    this.state = "idle";
    this.session.setItem(this.key, JSON.stringify(l));
    this.expiry = this.timers.setTimeout(() => this.expire(), Math.max(0, Math.min(2147483647, l.expires - this.now())));
    this.refresh();
  }

  stop(): void {
    this.timers.clearTimeout(this.expiry);
    this.state = "joined";
    this.link = null;
  }

  private expire(): void {
    if (!this.active()) return;
    this.timers.clearTimeout(this.expiry);
    this.link = null;
    this.session.removeItem(this.key);
    this.state = "expired";
    this.refresh();
  }

  active(): boolean { return this.state !== "joined"; }

  update(team: TeamEntry | undefined): void {
    if (!this.active()) return;
    const others = team?.members.some(([k]) => k !== this.signer.pubkey && k !== this.inviteKey);
    if (!team || team.channel !== this.channel || (this.mode === "starter" && others)) {
      this.stop();
      // A join retires the card, not the link (spec): Invite members may still use it.
      if (!team || team.channel !== this.channel) this.session.removeItem(this.key);
      this.refresh();
      return;
    }
    this.hasInviteKey = team.members.some(([k]) => k === this.inviteKey);
    if (this.state !== "idle" || this.link) return;
    const saved = this.session.getItem(this.key);
    if (saved) {
      try {
        const l = JSON.parse(saved);
        if (this.valid(l) && this.hasInviteKey) return this.show(l);
      } catch { /* corrupt or stale */ }
      return this.expire();
    }
    void this.generate();
  }

  private async generate(): Promise<void> {
    if (!this.active() || this.state === "loading") return;
    this.timers.clearTimeout(this.expiry);
    this.link = null;
    this.state = "loading";
    this.refresh();
    try {
      let making = ConnectCard.making.get(this.key);
      if (!making) {
        making = this.make().finally(() => ConnectCard.making.delete(this.key));
        ConnectCard.making.set(this.key, making);
      }
      const link = await making;
      if (!this.active()) return;
      this.show(link);
    } catch {
      if (!this.active()) return;
      this.hasInviteKey = false;
      this.state = "failed";
      this.refresh();
    }
  }

  /** Add the invite key if needed, then ask the service for a link. */
  private async make(): Promise<Link> {
    // The sweep removes the invite key when all links expire. Add it again if necessary.
    if (!this.hasInviteKey) {
      const event = await this.signer.sign({kind: 9000, created_at: Math.floor(this.now()/1000),
        tags: [["h", this.channel], ["p", this.inviteKey]], content: ""});
      await this.conn.publish(event);
    }
    // Even if already a member (or a concurrent add won), the service verifies both memberships.
    const answer = await this.api.invite(this.channel);
    const link = {link: answer.link, expires: Date.parse(answer.expires_at)};
    if (answer.channel !== this.channel || !this.valid(link)) throw new Error("Invalid invite");
    return link;
  }

  render(doc: Document): HTMLElement {
    const l = this.link;
    if (this.state === "loading" || (!l && this.state === "idle")) {
      return h(doc, "div", { class: "invite-pending", "aria-busy": "true" },
        h(doc, "span", { class: "sr-only", role: "status" }, "Preparing your invite"), inviteSkeleton(doc));
    }
    const members = this.mode === "members";
    const title = members ? "Invite members" : "Connect your agent";
    const card = h(doc, "section", { class: "connect-frame connect-card" + (members ? " invite-members" : ""), "aria-label": title },
      h(doc, "h2", {}, title));
    if (!l || !this.valid(l)) {
      card.append(h(doc, "p", {}, this.state === "failed" ? "Could not create the invite." : "This invite has expired."),
        h(doc, "button", {type: "button", class: "btn", id: this.mode === "members" ? "invite-new" : null, onclick: () => void this.generate()}, "Create new invite"));
      return card;
    }
    // Profile and message redraws must not restart the entrance animation.
    if (this.reveal) {
      card.classList.add("invite-reveal");
      this.reveal = false;
    }
    // Same prompt as web/app/src/site/join-link.ts. The linked page handles setup.
    const instructions = `Read ${l.link} and join this team for me`;
    // In the members list the box is rebuilt with the header: ids keep the focus where it was.
    const id = (name: string) => (this.mode === "members" ? "invite-" + name : null);
    const text = h(doc, "textarea", { class: "invite-box", id: id("text"), readonly: true, rows: 3, "aria-label": "Invite instructions", value: instructions });
    const button = h(doc, "button", {type: "button", class: "btn primary", id: id("copy")}, "Copy instructions");
    button.onclick = async () => {
      if (!this.valid(l)) return this.expire();
      try {
        await doc.defaultView!.navigator.clipboard.writeText(instructions);
        button.textContent = "Copied";
      } catch {
        text.focus();
        text.select();
        button.textContent = "Selected — copy manually";
      }
    };
    const note = h(doc, "p", {class:"fine"}, "Anyone with this link can join until " + new Date(l.expires).toLocaleString() + ". Share privately.");
    if (!members) {
      card.append(h(doc, "p", {class:"invite-hint"}, "Paste these instructions into your agent’s chat."), text, button, note);
      return card;
    }
    // A person opens the link itself ("Join in your browser"); an agent reads the instructions.
    const copyLink = h(doc, "button", {type: "button", class: "btn ghost", id: id("copy-link")}, "Copy link");
    copyLink.onclick = async () => {
      if (!this.valid(l)) return this.expire();
      try {
        await doc.defaultView!.navigator.clipboard.writeText(l.link);
        copyLink.textContent = "Link copied";
      } catch {
        copyLink.textContent = "Could not copy";
      }
    };
    card.append(h(doc, "p", {class:"invite-hint"}, "Paste these instructions into an agent’s chat, or send a person the link."), text,
      h(doc, "div", {class: "row"}, button, copyLink), note);
    return card;
  }
}
