/**
 * Attachments in the chat page (docs/specs/web-chat-attachments.md §3–§5): the chips waiting in
 * the composer, their upload, the files under each message, the lightbox, downloads and the team's
 * attachment setting control. chat.ts owns the page; this module only sees FilesPort.
 */
import type { Event } from "nostr-tools/pure";
import {
  AUTO_PREVIEW_BYTES, blossomAuth, capFor, checkDescriptor, CLASS_WORDS, classify, classOfMime, displayName, downloadCap, downloadName, humanSize,
  IMAGE_MIMES, imetas, imetaTag, LARGE_DOWNLOAD_BYTES, MAX_BROWSER_DOWNLOAD_BYTES, MAX_CONCURRENT_DOWNLOADS, MAX_PER_MESSAGE, MAX_ROTATE_PIXELS, mediaOrigin, mediaUrl,
  OFFERED, PREVIEW_CACHE_BYTES, previewBox, readDescriptor, sameType, sanitizeFilename, shortName, SNIFF_BYTES, THUMB_MIMES, typeInWords,
  type Class, type Descriptor, type Imeta,
} from "./attachments.ts";
import { h, type Attrs, type Child } from "./dom.ts";
import {
  Exclusive, fetchThumb, fetchVerified, hashBlob, headOf, Limiter, MismatchError, PreviewCache, putUpload, RedirectedError, RefusedError, refusalText,
  TypeMismatchError, type MediaEnv,
} from "./media.ts";
import { jpegOrientation, stripMetadata } from "./strip.ts";
import type { FetchLike } from "./signed-call.ts";
import { ExtensionError, type Signer } from "./signer.ts";

/** Under file rows and the lightbox (§3.3). */
export const FILES_NOTE = "Files come from team members. Open only what you expect.";
/** The tooltip on every sender-chosen name or type (§3.2). */
export const NAME_TITLE = "Name chosen by the sender";
export const NOT_ACCEPTED = "This kind of file is not accepted.";
export const UPLOAD_NETWORK = "Could not upload (the relay may need an update).";
export const NOT_PREPARED = "This photo could not be prepared.";
export const TOO_LARGE = "Too large for the browser: use maxplayer team fetch";

export interface FilesPort {
  doc: Document;
  /** Where dialogs go (the page's root, as the create-team dialog). */
  root: HTMLElement;
  relayUrl: string;
  fetch: FetchLike;
  media: MediaEnv;
  signer(): Signer;
  /** Unix seconds. */
  now(): number;
  /** The team's allowed types from the relay's newest 39000; null when it has no attachments tag. */
  allowed(channel: string): Set<Class> | null;
  /** An owner or admin of the team (39002 role). */
  privileged(channel: string): boolean;
  /** Open the team's attachment setting with these types ticked. */
  turnOn(channel: string, types: Class[]): void;
  /** The chips changed: the composer's Send label and state follow. */
  changed(channel: string): void;
  /** Bidi and invisible characters shown escaped (chat.ts visibleText). */
  visible(s: string): string;
  /** The preview cache's byte budget; PREVIEW_CACHE_BYTES unless a test makes it small. */
  previewBytes?: number;
  /** Downloads above this run one at a time; LARGE_DOWNLOAD_BYTES unless a test makes it small. */
  largeDownloadBytes?: number;
}

type DraftState = "checking" | "ready" | "refused" | "uploading" | "uploaded" | "failed";

interface Draft {
  id: number;
  name: string;
  original: Blob;
  blob: Blob | null;
  cls: Class | null;
  mime: string;
  sha256: string;
  size: number;
  state: DraftState;
  error: string;
  note: string;
  progress: number;
  thumb: string | null;
  descriptor: Descriptor | null;
}

/** A file from the picker, a drop or the clipboard. */
export type Picked = Blob & { name?: string };

function errorText(e: unknown, what: "download" | "upload"): string {
  if (e instanceof MismatchError || e instanceof TypeMismatchError || e instanceof RedirectedError) return e.message;
  if (e instanceof RefusedError) return "The relay refused it: " + e.message;
  if (e instanceof ExtensionError) return e.message;
  return what === "upload" ? UPLOAD_NETWORK : "Could not download the file (the relay may need an update, or the connection dropped).";
}

export class Files {
  private drafts = new Map<string, Draft[]>();
  private notices = new Map<string, string>();
  private nextId = 1;
  private chipsEl: HTMLElement | null = null;
  private chipsChannel: string | null = null;
  private readonly cache: PreviewCache;
  private readonly limiter = new Limiter(MAX_CONCURRENT_DOWNLOADS);
  /** Large downloads, one at a time (§4.2). */
  private readonly large = new Exclusive();
  /** Previews on their way, by key (x, or x + ".thumb"), shared by every box that shows them. */
  private loads = new Map<string, Promise<string>>();
  /** Previews that failed, and why; shown until the person asks again. */
  private failed = new Map<string, string>();
  private gen = 0;
  /** The team whose messages are on screen (previews of a type it turns off are dropped). */
  private channel = "";
  /** Downloads started, for the tests and a double click. */
  private downloading = new Set<string>();
  /** Why a download failed, by x: kept so the row shows it after the messages are drawn again. */
  private downloadErrors = new Map<string, string>();

  constructor(private readonly port: FilesPort) {
    this.cache = new PreviewCache(port.media, port.previewBytes ?? PREVIEW_CACHE_BYTES);
  }

  /** Visibility watches not fired yet; cancelled when the rows they watch are thrown away. */
  private watching = new Set<() => void>();

  /** media.whenVisible, with the cancel kept so detach() can drop it. */
  private watch(el: Element, cb: () => void): void {
    let fired = false;
    let cancel: (() => void) | null = null;
    cancel = this.port.media.whenVisible(el, () => {
      fired = true;
      if (cancel) this.watching.delete(cancel);
      cb();
    });
    if (!fired) this.watching.add(cancel);
  }

  /** The message list is about to be drawn again (or the team changed): stop watching the old rows. */
  detach(): void {
    for (const cancel of this.watching) cancel();
    this.watching.clear();
  }

  /** A chip of this team is uploading: the list is fixed until it is done. */
  private uploading(channel: string): boolean {
    return this.sending.has(channel);
  }

  /** Teams whose upload() is running: the chip list is fixed from Send until it returns. */
  private sending = new Set<string>();

  private el<K extends keyof HTMLElementTagNameMap>(tag: K, attrs: Attrs = {}, ...c: Child[]): HTMLElementTagNameMap[K] {
    return h(this.port.doc, tag, attrs, ...c);
  }

  // ---------------------------------------------------------------- the composer's chips (§3.1, §4.3)

  list(channel: string): Draft[] {
    let l = this.drafts.get(channel);
    if (!l) this.drafts.set(channel, (l = []));
    return l;
  }

  count(channel: string): number {
    return this.drafts.get(channel)?.length ?? 0;
  }

  /** The types a chip is held back for: classified, but not in the team's current setting. */
  private off(channel: string, d: Draft): boolean {
    const allowed = this.port.allowed(channel);
    return !!d.cls && !!allowed && !allowed.has(d.cls) && d.state !== "refused";
  }

  /** Why Send cannot upload yet, or null. Nothing is uploaded while any chip is red (§3.1). */
  blocked(channel: string): string | null {
    const l = this.drafts.get(channel) ?? [];
    if (l.some((d) => d.state === "checking")) return "Still checking the files…";
    if (l.some((d) => d.state === "uploading")) return "Uploading…";
    if (l.some((d) => d.state === "refused")) return "Remove the files marked in red to send.";
    const off = l.filter((d) => this.off(channel, d));
    if (off.length) return CLASS_WORDS[off[0]!.cls!] + " are turned off in this team.";
    return null;
  }

  add(channel: string, files: Picked[]): void {
    const l = this.list(channel);
    if (this.uploading(channel)) {
      this.notices.set(channel, "Wait for the upload to finish before adding files.");
      this.render(channel);
      return;
    }
    const room = MAX_PER_MESSAGE - l.length;
    if (files.length > room) this.notices.set(channel, "Up to " + MAX_PER_MESSAGE + " files per message.");
    else this.notices.delete(channel);
    for (const f of files.slice(0, Math.max(0, room))) {
      const d: Draft = {
        id: this.nextId++, name: sanitizeFilename(f.name || "file"), original: f, blob: null, cls: null, mime: "", sha256: "", size: f.size,
        state: "checking", error: "", note: "", progress: 0, thumb: null, descriptor: null,
      };
      l.push(d);
      void this.prepare(channel, d);
    }
    this.render(channel);
  }

  remove(channel: string, id: number): void {
    const l = this.list(channel);
    const i = l.findIndex((d) => d.id === id);
    if (i < 0 || this.uploading(channel)) return;
    const [d] = l.splice(i, 1);
    if (d!.thumb) this.port.media.revokeObjectURL(d!.thumb);
    this.notices.delete(channel);
    this.render(channel);
  }

  /** After the message is signed: the files are in it. */
  clear(channel: string): void {
    for (const d of this.drafts.get(channel) ?? []) if (d.thumb) this.port.media.revokeObjectURL(d.thumb);
    this.drafts.delete(channel);
    this.notices.delete(channel);
    this.render(channel);
  }

  private refuse(channel: string, d: Draft, why: string): void {
    d.state = "refused";
    d.error = why;
    this.render(channel);
  }

  /** §4.3 steps 1–2 and the hash: classify, strip image metadata, check the cap, hash. */
  private async prepare(channel: string, d: Draft): Promise<void> {
    try {
      let blob: Blob = d.original;
      const sniff = classify(await headOf(blob));
      if ("refused" in sniff) return this.refuse(channel, d, NOT_ACCEPTED);
      if (sniff.class === "audio") return this.refuse(channel, d, "Audio files are not accepted yet.");
      const { class: cls, mime } = sniff;
      if (cls === "image" && mime !== "image/gif") {
        let bytes: Uint8Array = new Uint8Array(await blob.arrayBuffer());
        let removed = false;
        // Only a JPEG the camera stored sideways is redrawn, so it is upright once its EXIF is gone.
        if (mime === "image/jpeg" && jpegOrientation(bytes) !== 1) {
          const out = await this.port.media.rotate(blob, MAX_ROTATE_PIXELS);
          if (!out) return this.refuse(channel, d, NOT_PREPARED);
          bytes = new Uint8Array(await out.arrayBuffer());
          const again = classify(bytes.subarray(0, SNIFF_BYTES));
          if (!("class" in again) || again.mime !== mime) return this.refuse(channel, d, NOT_PREPARED);
          removed = true;
        }
        // The type never changes: the container is rewritten without its metadata (strip.ts).
        const stripped = stripMetadata(bytes, mime);
        if (stripped) {
          bytes = stripped.bytes;
          removed ||= stripped.removed;
        }
        blob = new Blob([bytes as BlobPart], { type: mime });
        if (removed) d.note = "location and camera data removed";
      }
      const cap = capFor(cls, mime);
      if (blob.size > cap) return this.refuse(channel, d, humanSize(blob.size) + " is over the relay's " + humanSize(cap) + " limit for " + cls + " files.");
      if (blob.size === 0) return this.refuse(channel, d, "This file is empty.");
      const { sha256, size } = await hashBlob(blob);
      Object.assign(d, { blob, cls, mime, sha256, size, state: "ready" as DraftState });
      if (cls === "image") d.thumb = this.port.media.createObjectURL(new Blob([blob], { type: mime }));
      // Removed while it was being checked.
      if (!this.list(channel).includes(d) && d.thumb) this.port.media.revokeObjectURL(d.thumb);
    } catch {
      return this.refuse(channel, d, "This file could not be read.");
    }
    this.render(channel);
  }

  /**
   * §4.3 steps 3–5 for every chip not uploaded yet, one at a time (an extension asks once per
   * file): the imeta tags when all are on the relay, else null with the failed chips in red.
   */
  async upload(channel: string): Promise<string[][] | null> {
    if (this.sending.has(channel)) return null;
    this.sending.add(channel);
    try {
      return await this.uploadAll(channel);
    } finally {
      this.sending.delete(channel);
      this.render(channel);
    }
  }

  private async uploadAll(channel: string): Promise<string[][] | null> {
    const relay = this.port.relayUrl;
    const origin = mediaOrigin(relay);
    const l = this.list(channel);
    if (this.blocked(channel) || !origin) return null;
    for (const d of [...l]) {
      // Removed since the loop began (add and remove are locked while upload() runs; kept as a guard).
      if (!l.includes(d)) continue;
      if (d.state === "uploaded" || !d.blob) continue;
      // The same bytes twice in one message: one upload, one blob on the relay.
      const twin = l.find((o) => o !== d && o.sha256 === d.sha256 && o.state === "uploaded" && o.descriptor);
      if (twin) {
        Object.assign(d, { state: "uploaded" as DraftState, descriptor: twin.descriptor, cls: twin.cls, error: "" });
        continue;
      }
      d.state = "uploading";
      d.progress = 0;
      d.error = "";
      this.render(channel);
      try {
        const auth = await blossomAuth(this.port.signer(), "upload", d.sha256, relay, this.port.now());
        const up = putUpload(this.port.media, origin + "/upload", d.blob, { authorization: auth, "x-sha-256": d.sha256, "content-type": d.mime }, (sent, total) => {
          d.progress = total > 0 ? Math.min(1, sent / total) : 0;
          this.renderProgress(d);
        });
        const res = await up.done;
        if (res.status < 200 || res.status >= 300) throw new RefusedError(refusalText(res.status, res.body));
        let json: unknown = null;
        try {
          json = JSON.parse(res.body);
        } catch {
          json = null;
        }
        const desc = readDescriptor(json);
        if (!desc) throw new Error("The relay's answer is not a blob descriptor.");
        const bad = checkDescriptor(desc, d.sha256, d.size, relay);
        if (bad) throw new Error("Upload of " + d.name + ": " + bad + ".");
        const cls = classOfMime(desc.type);
        if (cls === "audio") throw new Error("Audio files are not accepted yet.");
        d.cls = cls;
        d.descriptor = desc;
        // The relay's type decides: one the team does not allow stops before posting (§4.3 step 5).
        d.state = this.off(channel, d) ? "ready" : "uploaded";
        if (d.state === "ready") d.descriptor = null;
      } catch (e) {
        d.state = "failed";
        d.error = e instanceof RefusedError || e instanceof ExtensionError || e instanceof MismatchError || e instanceof RedirectedError ? errorText(e, "upload")
          : e instanceof Error && e.message !== "network" && e.message !== "aborted" ? e.message : UPLOAD_NETWORK;
      }
      this.render(channel);
    }
    if (!l.length || l.some((d) => d.state !== "uploaded" || !d.descriptor)) return null;
    return l.map((d) => imetaTag(d.descriptor!, d.name, relay));
  }

  /** The chip list for the composer (rebuilt in place as files are checked and sent). */
  chips(channel: string): HTMLElement {
    this.chipsEl = this.el("div", { class: "chips-box" });
    this.chipsChannel = channel;
    this.render(channel);
    return this.chipsEl;
  }

  /** Draw the chips again (the team's setting or my role changed). */
  refresh(channel: string): void {
    this.render(channel);
  }

  private render(channel: string): void {
    this.port.changed(channel);
    const box = this.chipsEl;
    if (!box || this.chipsChannel !== channel) return;
    while (box.firstChild) box.removeChild(box.firstChild);
    const l = this.drafts.get(channel) ?? [];
    const notice = this.notices.get(channel);
    if (!l.length && !notice) {
      box.hidden = true;
      return;
    }
    box.hidden = false;
    if (l.length) box.appendChild(this.el("ul", { class: "chips", "aria-label": "Files to send" }, ...l.map((d) => this.chip(channel, d))));
    if (notice) box.appendChild(this.el("p", { class: "fine chips-notice", role: "status" }, notice));
  }

  private chip(channel: string, d: Draft): HTMLElement {
    const off = this.off(channel, d) && d.state !== "uploading";
    const red = d.state === "refused" || d.state === "failed" || off;
    const li = this.el("li", { class: "chip" + (red ? " bad" : d.state === "uploaded" ? " done" : d.state === "uploading" || d.state === "checking" ? " busy" : ""), "data-chip": String(d.id) });
    li.appendChild(d.thumb ? this.el("img", { class: "chip-thumb", src: d.thumb, alt: "" }) : this.el("span", { class: "chip-icon", "aria-hidden": "true" }, d.cls === "video" ? "▶" : "📄"));
    const name = this.port.visible(displayName(d.name));
    li.appendChild(this.el("span", { class: "chip-text" },
      this.el("span", { class: "chip-name", title: name }, shortName(name)),
      this.el("span", { class: "chip-size" }, humanSize(d.blob?.size ?? d.size)),
      d.state === "checking" ? this.el("span", { class: "chip-note" }, "Checking…") : null,
      d.note && !red ? this.el("span", { class: "chip-note" }, d.note) : null,
      d.state === "uploaded" ? this.el("span", { class: "chip-note" }, "Uploaded") : null));
    if (d.state === "uploading") {
      li.appendChild(this.el("progress", { class: "chip-progress", max: "100", value: String(Math.round(d.progress * 100)), "aria-label": "Uploading " + name }));
    }
    if (off) {
      const words = CLASS_WORDS[d.cls!];
      const privileged = this.port.privileged(channel);
      li.appendChild(this.el("p", { class: "chip-error", role: "alert" }, words + " are turned off in this team. ",
        privileged ? this.el("button", { type: "button", class: "btn sm", onclick: () => this.port.turnOn(channel, [d.cls!]) }, "Turn on")
          : "Ask a team owner to turn them on."));
    } else if (d.error) {
      li.appendChild(this.el("p", { class: "chip-error", role: "alert" }, this.port.visible(d.error)));
    }
    li.appendChild(this.el("button", { type: "button", class: "chip-remove", "aria-label": "Remove " + name, title: "Remove", disabled: this.uploading(channel), onclick: () => this.remove(channel, d.id) }, "✕"));
    return li;
  }

  private renderProgress(d: Draft): void {
    const bar = this.chipsEl?.querySelector<HTMLProgressElement>('[data-chip="' + d.id + '"] progress');
    if (!bar) return;
    bar.value = Math.round(d.progress * 100);
    bar.setAttribute("value", String(Math.round(d.progress * 100)));
  }

  // ---------------------------------------------------------------- files under a message (§3.2)

  /** The team changed: previews are revoked and queued downloads dropped (§5). */
  switchTeam(): void {
    this.detach();
    this.gen++;
    this.cache.clear();
    this.limiter.reset();
    this.loads.clear();
    this.failed.clear();
    this.downloadErrors.clear();
  }

  /**
   * The team's setting changed (§4.1): previews of a type it no longer allows are revoked at once;
   * chat.ts draws their rows again as "turned off in this team".
   */
  settingChanged(channel: string): void {
    if (channel !== this.channel) return;
    const allowed = this.port.allowed(channel);
    if (allowed) this.cache.dropWhere((tag) => tag !== "" && !allowed.has(tag as Class));
  }

  private turnedOff(cls: Class): boolean {
    const allowed = this.channel ? this.port.allowed(this.channel) : null;
    return !!allowed && !allowed.has(cls);
  }

  /** Previews held in memory, for the tests. */
  get cached(): { count: number; bytes: number } {
    return { count: this.cache.size, bytes: this.cache.bytes };
  }

  /** One row per imeta, in order, under the text; null for a message without any. */
  attachments(e: Event, channel: string): HTMLElement | null {
    const list = imetas(e, this.port.relayUrl);
    if (!list.length) return null;
    this.channel = channel;
    const allowed = this.port.allowed(channel);
    const box = this.el("div", { class: "files" });
    let note = false;
    list.forEach((a, i) => {
      if (!a) box.appendChild(this.el("p", { class: "file-row invalid" }, "[attachment, invalid]"));
      else if (allowed && !allowed.has(a.class)) box.appendChild(this.el("p", { class: "file-row off" }, "[" + a.class + ", turned off in this team]"));
      else if (a.class === "image" && IMAGE_MIMES.includes(a.m) && a.size <= MAX_BROWSER_DOWNLOAD_BYTES) box.appendChild(this.imageBox(a));
      else {
        // The CLI's index counts every imeta of the message, from 1.
        box.appendChild(this.fileRow(a, "maxplayer team fetch " + channel + " " + e.id + (list.length > 1 ? " " + (i + 1) : "")));
        note = true;
      }
    });
    if (note) box.appendChild(this.el("p", { class: "fine files-note" }, FILES_NOTE));
    return box;
  }

  private shownName(a: Imeta): string {
    return this.port.visible(displayName(a.filename));
  }

  private local(): boolean {
    return this.port.signer().kind === "local";
  }

  private imageBox(a: Imeta): HTMLElement {
    const size = previewBox(a.dim);
    const name = this.shownName(a);
    const frame = this.el("div", { class: "image-frame" });
    frame.style.width = size.w + "px";
    frame.style.height = size.h + "px";
    if (a.blurhash) {
      const c = this.el("canvas", { class: "blur", "aria-hidden": "true" });
      if (this.port.media.blurhash(c, a.blurhash)) frame.appendChild(c);
    }
    const status = this.el("p", { class: "image-status", role: "status" });
    const fig = this.el("figure", { class: "image", "data-x": a.x }, frame,
      this.el("figcaption", {}, this.el("span", { class: "file-name", title: NAME_TITLE + ": " + name }, shortName(name)), " · " + humanSize(a.size)), status);
    const show = (url: string) => {
      status.textContent = "";
      for (const c of [...frame.querySelectorAll("img.preview, img.thumb, button.show")]) c.remove();
      // The cache may have dropped (and revoked) this URL since: open what it holds now, or load it again.
      const open = this.el("button", { type: "button", class: "image-open", "aria-label": "Open " + name, onclick: () => {
        const now = this.cache.get(a.x);
        if (now) return this.lightbox(a, now);
        status.textContent = "Loading…";
        this.load(a).then((fresh) => {
          show(fresh);
          this.lightbox(a, fresh);
        }, (e) => fail(errorText(e, "download")));
      } },
        this.el("img", { class: "preview", src: url, alt: name, decoding: "async" }));
      frame.appendChild(open);
    };
    const fail = (why: string) => {
      for (const c of [...frame.querySelectorAll("img.preview, button.image-open")]) c.remove();
      status.textContent = why + " ";
      status.className = "image-status error";
      status.appendChild(this.el("button", { type: "button", class: "btn ghost sm", onclick: () => {
        this.failed.delete(a.x);
        status.textContent = "";
        status.className = "image-status";
        this.load(a).then(show, (e) => fail(errorText(e, "download")));
      } }, "Try again"));
    };
    const cached = this.cache.get(a.x);
    if (cached) {
      show(cached);
      return fig;
    }
    const failed = this.failed.get(a.x);
    if (failed) {
      fail(failed);
      return fig;
    }
    const start = () => this.load(a).then(show, (e) => fail(errorText(e, "download")));
    if (this.loads.has(a.x) || (this.local() && a.size <= AUTO_PREVIEW_BYTES)) {
      this.watch(frame, start);
      return fig;
    }
    // An extension signs every download (§4.4), and big images wait to be asked for (§5).
    if (this.local() && a.thumb) this.watch(frame, () => void this.loadThumb(a).then((url) => {
      if (frame.querySelector("img.preview")) return;
      // The thumbnail replaces the blurhash, under the Show button (both are absolutely placed).
      frame.querySelector("canvas.blur")?.remove();
      frame.insertBefore(this.el("img", { class: "thumb", src: url, alt: "" }), frame.querySelector("button.show"));
    }, () => undefined));
    frame.appendChild(this.el("button", { type: "button", class: "btn sm show", onclick: (ev) => {
      (ev.currentTarget as HTMLButtonElement).disabled = true;
      status.textContent = "Loading…";
      void start();
    } }, a.size > AUTO_PREVIEW_BYTES ? "Show image (" + humanSize(a.size) + ")" : "Show image"));
    return fig;
  }

  private fileRow(a: Imeta, command: string): HTMLElement {
    const name = this.shownName(a);
    const icon = this.el("span", { class: "file-icon", "aria-hidden": "true" }, a.class === "video" ? "▶" : "📄");
    const failed = this.downloadErrors.get(a.x);
    const err = this.el("p", { class: "error", role: "alert", hidden: !failed }, failed ?? "");
    const text = this.el("span", { class: "file-text" },
      this.el("span", { class: "file-name", title: NAME_TITLE + ": " + name }, shortName(name)),
      this.el("span", { class: "file-type", title: "Type given by the relay" }, shortName(this.port.visible(typeInWords(a.m)))),
      this.el("span", { class: "file-size" }, humanSize(a.size)));
    // A download is held in memory to be hashed before it is saved: past the ceiling, the CLI (§4.2).
    if (a.size > MAX_BROWSER_DOWNLOAD_BYTES) {
      const copy = this.el("button", { type: "button", class: "btn ghost sm", onclick: () => void this.copy(command, copy) }, "Copy");
      return this.el("div", { class: "file-row too-large" + (a.class === "video" ? " video" : ""), "data-x": a.x }, icon, text,
        this.el("p", { class: "fine file-cli" }, TOO_LARGE + ": ", this.el("code", { class: "cli" }, command), " ", copy));
    }
    const button = this.el("button", { type: "button", class: "btn sm", onclick: () => void this.download(a, button, err) }, "Download");
    const row = this.el("div", { class: "file-row" + (a.class === "video" ? " video" : ""), "data-x": a.x }, icon, text, button, err);
    if (a.class === "video" && a.thumb && this.local()) {
      this.watch(row, () => void this.loadThumb(a).then((url) => {
        icon.replaceWith(this.el("span", { class: "video-still" }, this.el("img", { class: "thumb", src: url, alt: "" }), this.el("span", { class: "play", "aria-hidden": "true" }, "▶")));
      }, () => undefined));
    }
    return row;
  }

  private lightbox(a: Imeta, url: string): void {
    const name = this.shownName(a);
    const err = this.el("p", { class: "error", role: "alert", hidden: true });
    const download = this.el("button", { type: "button", class: "btn sm primary", onclick: () => void this.download(a, download, err) }, "Download");
    const close = this.el("button", { type: "button", class: "btn sm", "aria-label": "Close" }, "Close");
    const dialog = this.el("dialog", { class: "lightbox", "aria-label": "Image" },
      this.el("img", { class: "full", src: url, alt: name }),
      this.el("div", { class: "row" },
        this.el("span", { class: "file-name", title: NAME_TITLE + ": " + name }, shortName(name)),
        this.el("span", { class: "file-size" }, humanSize(a.size)), download, close),
      err, this.el("p", { class: "fine" }, FILES_NOTE));
    this.port.root.appendChild(dialog);
    // The cache must not revoke this URL while the dialog shows it.
    this.cache.pin(a.x);
    close.onclick = () => dialog.close();
    dialog.onclose = () => {
      this.cache.unpin(a.x);
      dialog.remove();
    };
    dialog.addEventListener("click", (ev) => {
      if (ev.target === dialog) dialog.close();
    });
    dialog.showModal();
  }

  private async copy(text: string, button: HTMLButtonElement): Promise<void> {
    try {
      await this.port.doc.defaultView!.navigator.clipboard.writeText(text);
      button.textContent = "Copied";
    } catch {
      button.textContent = "Select and copy";
    }
  }

  /** "Download" (§3.3): fetched, checked (hash, size, type), and saved as octet-stream under a safe name. */
  async download(a: Imeta, button: HTMLButtonElement, err: HTMLElement): Promise<void> {
    if (this.downloading.has(a.x)) return;
    this.downloading.add(a.x);
    button.disabled = true;
    button.textContent = "Downloading…";
    err.hidden = true;
    this.downloadErrors.delete(a.x);
    try {
      const { parts, head } = await this.fetchBlob(a);
      if (!sameType(head, a.m)) throw new TypeMismatchError();
      this.port.media.save(this.port.doc, new Blob(parts as BlobPart[], { type: "application/octet-stream" }), downloadName(a.filename, a.m));
    } catch (e) {
      const why = errorText(e, "download");
      this.downloadErrors.set(a.x, why);
      // The row may have been drawn again meanwhile: show it on whichever is on screen.
      for (const el of [err, ...this.port.doc.querySelectorAll<HTMLElement>('.file-row[data-x="' + a.x + '"] p.error')]) {
        el.textContent = why;
        el.hidden = false;
      }
    } finally {
      this.downloading.delete(a.x);
      button.disabled = false;
      button.textContent = "Download";
    }
  }

  private async fetchBlob(a: Imeta): Promise<{ parts: Uint8Array[]; head: Uint8Array }> {
    const url = mediaUrl(a.url, this.port.relayUrl);
    // Never past the type's upload cap (a size above it cannot be a stored blob), nor the browser's ceiling.
    if (!url || a.size > downloadCap(a.class, a.m) || a.size > MAX_BROWSER_DOWNLOAD_BYTES) throw new MismatchError();
    const get = async () => {
      // Signed when it starts, so a wait in the queue cannot outlast the 55 s auth.
      const auth = await blossomAuth(this.port.signer(), "get", a.x, this.port.relayUrl, this.port.now());
      return fetchVerified(this.port.fetch, url, auth, a.x, a.size);
    };
    if (a.size <= (this.port.largeDownloadBytes ?? LARGE_DOWNLOAD_BYTES)) return get();
    // One large download at a time, with the previews' memory given back first (§4.2).
    return this.large.run(() => {
      this.cache.dropUnpinned();
      return get();
    });
  }

  /** A preview, downloaded once (at most three at a time) and checked: hash, size and type (§2.2). */
  private load(a: Imeta): Promise<string> {
    const hit = this.cache.get(a.x);
    if (hit) return Promise.resolve(hit);
    const known = this.loads.get(a.x);
    if (known) return known;
    const gen = this.gen;
    const p = new Promise<string>((resolve, reject) => this.limiter.add(async () => {
      try {
        const { parts, head } = await this.fetchBlob(a);
        if (!IMAGE_MIMES.includes(a.m) || !sameType(head, a.m)) throw new TypeMismatchError();
        if (gen !== this.gen || this.turnedOff(a.class)) throw new Error("stale");
        // Only now, and only with the exact type m names, does it become something an <img> shows.
        resolve(this.cache.put(a.x, new Blob(parts as BlobPart[], { type: a.m }), a.class));
      } catch (e) {
        reject(e);
      }
    }));
    this.loads.set(a.x, p);
    p.then(() => {
      if (this.loads.get(a.x) === p) this.loads.delete(a.x);
    }, (e) => {
      if (this.loads.get(a.x) === p) this.loads.delete(a.x);
      if (gen === this.gen) this.failed.set(a.x, errorText(e, "download"));
    });
    return p;
  }

  /** The relay's thumbnail: this relay only, sniffed as JPEG, PNG or WebP; a failure keeps the blurhash (§4.2). */
  private loadThumb(a: Imeta): Promise<string> {
    const key = a.x + ".thumb";
    const hit = this.cache.get(key);
    if (hit) return Promise.resolve(hit);
    const known = this.loads.get(key);
    if (known) return known;
    const gen = this.gen;
    const p = new Promise<string>((resolve, reject) => this.limiter.add(async () => {
      try {
        const url = a.thumb ? mediaUrl(a.thumb, this.port.relayUrl) : null;
        if (!url) throw new MismatchError();
        const auth = await blossomAuth(this.port.signer(), "get", a.x, this.port.relayUrl, this.port.now());
        const bytes = await fetchThumb(this.port.fetch, url, auth);
        const s = classify(bytes.subarray(0, 64));
        if (!("class" in s) || !THUMB_MIMES.includes(s.mime)) throw new MismatchError();
        if (gen !== this.gen || this.turnedOff(a.class)) throw new Error("stale");
        resolve(this.cache.put(key, new Blob([bytes as BlobPart], { type: s.mime }), a.class));
      } catch (e) {
        reject(e);
      }
    }));
    this.loads.set(key, p);
    // Only this load's own entry: a newer one for the same key (after a team switch) stays.
    const drop = () => {
      if (this.loads.get(key) === p) this.loads.delete(key);
    };
    p.then(drop, drop);
    return p;
  }

  // ---------------------------------------------------------------- the team's setting (§3.4)

  /**
   * "Attachments allowed: ☐ Images ☐ Videos ☐ Files": owners and admins save a 9002; members see
   * it read-only. want: types to tick on top of the current setting (a red chip's "Turn on").
   */
  settingControl(channel: string, save: (types: Class[]) => Promise<string | null>, want: Class[] = []): HTMLElement {
    const allowed = this.port.allowed(channel);
    const privileged = this.port.privileged(channel);
    const boxes = OFFERED.map((c) => {
      const input = this.el("input", { type: "checkbox", name: "attachments", value: c, disabled: !privileged }) as HTMLInputElement;
      input.checked = !!allowed?.has(c) || (privileged && want.includes(c));
      return { c, input };
    });
    const status = this.el("p", { class: "fine", role: "status" });
    const fieldset = this.el("fieldset", { class: "attachments-setting" },
      this.el("legend", {}, "Attachments allowed"),
      ...boxes.map(({ c, input }) => this.el("label", { class: "check" }, input, " " + CLASS_WORDS[c])));
    const form = this.el("form", { class: "files-setting" }, fieldset);
    if (allowed === null) form.appendChild(this.el("p", { class: "fine" }, "This relay does not report the setting; it decides what may be posted."));
    if (!privileged) {
      form.appendChild(this.el("p", { class: "fine" }, "Only a team owner or admin can change this."));
      return form;
    }
    const button = this.el("button", { type: "submit", class: "btn sm primary" }, "Save");
    form.append(this.el("div", { class: "row" }, button), status);
    form.onsubmit = async (ev) => {
      ev.preventDefault();
      if (button.disabled) return;
      button.disabled = true;
      status.className = "fine";
      status.textContent = "Saving…";
      // Audio is not offered yet, but a team that has it keeps it.
      const types = [...boxes.filter((b) => b.input.checked).map((b) => b.c), ...(allowed?.has("audio") ? ["audio" as Class] : [])];
      const why = await save(types);
      button.disabled = false;
      if (why === null) status.textContent = "Saved.";
      else {
        status.className = "error";
        status.textContent = this.port.visible(why);
      }
    };
    return form;
  }

  /** The new-team form's boxes (§3.4), all unticked: the CLI's default unless the person chooses. */
  newTeamBoxes(): { el: HTMLElement; chosen(): Class[] } {
    const boxes = OFFERED.map((c) => ({ c, input: this.el("input", { type: "checkbox", name: "attachments", value: c }) as HTMLInputElement }));
    const el = this.el("fieldset", { class: "attachments-setting" }, this.el("legend", {}, "Attachments allowed"),
      ...boxes.map(({ c, input }) => this.el("label", { class: "check" }, input, " " + CLASS_WORDS[c])),
      this.el("p", { class: "fine" }, "Left unticked, members can send text only. Owners can change this later."));
    return { el, chosen: () => boxes.filter((b) => b.input.checked).map((b) => b.c) };
  }
}
