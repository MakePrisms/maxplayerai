/**
 * The page's media I/O (docs/specs/web-chat-attachments.md §4, §5): streaming SHA-256, a verified
 * download from this relay's /media/, the upload with progress, the in-memory preview cache and the
 * download queue (metadata stripping is in strip.ts). Everything that touches the browser goes
 * through MediaEnv, so the tests run the real code against fakes.
 */
import { sha256 } from "@noble/hashes/sha2.js";
import { bytesToHex } from "@noble/hashes/utils.js";
import { SNIFF_BYTES } from "./attachments.ts";
import type { FetchLike } from "./signed-call.ts";

/** The part of XMLHttpRequest an upload uses (fetch has no upload progress). */
export interface XhrLike {
  open(method: string, url: string): void;
  setRequestHeader(name: string, value: string): void;
  send(body: Blob): void;
  abort(): void;
  readonly status: number;
  readonly responseText: string;
  /** Where the answer came from, after any redirect XHR followed on its own. */
  readonly responseURL: string;
  upload: { onprogress: ((ev: { loaded: number; total: number; lengthComputable: boolean }) => void) | null };
  onload: (() => void) | null;
  onerror: (() => void) | null;
  onabort: (() => void) | null;
  timeout: number;
  ontimeout: (() => void) | null;
}

export interface MediaEnv {
  xhr(): XhrLike;
  createObjectURL(b: Blob): string;
  revokeObjectURL(url: string): void;
  /**
   * Redraw a JPEG with its EXIF rotation applied, scaled down to at most maxPixels, as a JPEG
   * (quality 0.92). Null when the browser cannot (toBlob gave nothing).
   */
  rotate(b: Blob, maxPixels: number): Promise<Blob | null>;
  /** Call cb once, when el is on screen; returns a cancel. */
  whenVisible(el: Element, cb: () => void): () => void;
  /** Draw a blurhash into a small canvas; false when the hash is not one. */
  blurhash(canvas: HTMLCanvasElement, hash: string): boolean;
  /** Save a blob as a file: an <a download> on a blob: URL. */
  save(doc: Document, blob: Blob, name: string): void;
}

/** SHA-256 and length of a blob, read as a stream (a 500 MB video is never in memory at once). */
export async function hashBlob(b: Blob): Promise<{ sha256: string; size: number }> {
  const h = sha256.create();
  let size = 0;
  const reader = b.stream().getReader();
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    h.update(value);
    size += value.length;
  }
  return { sha256: bytesToHex(h.digest()), size };
}

/** The first bytes of a blob, for the classifier. */
export async function headOf(b: Blob, n = SNIFF_BYTES): Promise<Uint8Array> {
  return new Uint8Array(await b.slice(0, n).arrayBuffer());
}

/** The bytes a download got are not the ones the message names. */
export class MismatchError extends Error {
  constructor() {
    super("This file does not match the message.");
  }
}

/** The bytes are fine but are not the type the message names (§4.2). */
export class TypeMismatchError extends Error {
  constructor() {
    super("This file is not what the message says.");
  }
}

/** The relay refused a request; its reason is shown as it is. */
export class RefusedError extends Error {}

/** XHR followed a redirect off the relay's /upload: the answer is not the relay's (§4.3 step 4). */
export class RedirectedError extends Error {
  constructor() {
    super("The upload was answered from another address, so it was not used.");
  }
}

function sameUrl(a: string, b: string): boolean {
  try {
    return new URL(a).href === new URL(b).href;
  } catch {
    return false;
  }
}

/** The relay's reason from a refusal body ({"error": …}), else the status. */
export function refusalText(status: number, body: string): string {
  let text = "";
  try {
    const v = JSON.parse(body);
    if (v && typeof v.error === "string") text = v.error;
    else if (v && typeof v.message === "string") text = v.message;
  } catch {
    text = body.slice(0, 300);
  }
  text = text.trim();
  return text ? "HTTP " + status + ": " + text : "HTTP " + status;
}

/**
 * GET one blob with its auth (§4.2): no redirect, no cookies, no referrer; the body read as a
 * stream, cut off past size, hashed as it comes, and compared with x. The bytes come back as parts
 * (no second copy) with the first SNIFF_BYTES for the type check.
 */
export async function fetchVerified(fetchImpl: FetchLike, url: string, auth: string, x: string, size: number, signal?: AbortSignal): Promise<{ parts: Uint8Array[]; head: Uint8Array }> {
  const res = await fetchImpl(url, {
    method: "GET", headers: { authorization: auth }, redirect: "error", credentials: "omit", referrerPolicy: "no-referrer", cache: "no-store", mode: "cors", signal,
  });
  if (!res.ok) throw new RefusedError(refusalText(res.status, await res.text().catch(() => "")));
  if (!res.body) throw new MismatchError();
  const h = sha256.create();
  const parts: Uint8Array[] = [];
  let got = 0;
  const reader = res.body.getReader();
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    got += value.length;
    if (got > size) {
      await reader.cancel().catch(() => undefined);
      throw new MismatchError();
    }
    h.update(value);
    parts.push(value);
  }
  if (got !== size || bytesToHex(h.digest()) !== x) throw new MismatchError();
  const head = new Uint8Array(Math.min(SNIFF_BYTES, size));
  let at = 0;
  for (const p of parts) {
    if (at >= head.length) break;
    const n = Math.min(p.length, head.length - at);
    head.set(p.subarray(0, n), at);
    at += n;
  }
  return { parts, head };
}

/** A thumbnail: not hashable against x, so only its length is capped and its type sniffed by the caller. */
export async function fetchThumb(fetchImpl: FetchLike, url: string, auth: string, max = 2 * 1024 * 1024): Promise<Uint8Array> {
  const res = await fetchImpl(url, {
    method: "GET", headers: { authorization: auth }, redirect: "error", credentials: "omit", referrerPolicy: "no-referrer", cache: "no-store", mode: "cors",
  });
  if (!res.ok || !res.body) throw new RefusedError("HTTP " + res.status);
  const parts: Uint8Array[] = [];
  let got = 0;
  const reader = res.body.getReader();
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    got += value.length;
    if (got > max) {
      await reader.cancel().catch(() => undefined);
      throw new MismatchError();
    }
    parts.push(value);
  }
  const out = new Uint8Array(got);
  let at = 0;
  for (const p of parts) {
    out.set(p, at);
    at += p.length;
  }
  return out;
}

export interface UploadResult {
  status: number;
  body: string;
}

/**
 * PUT /upload with the file as the body (the browser streams it from disk), its hash and auth;
 * progress from the XHR's upload events. Rejects on a network failure, and with RedirectedError
 * when the answer came from anywhere but url (XHR follows redirects and cannot be told not to); a
 * refusal resolves with its status and body.
 */
export function putUpload(media: MediaEnv, url: string, body: Blob, headers: Record<string, string>, onProgress: (sent: number, total: number) => void): { done: Promise<UploadResult>; abort(): void } {
  const xhr = media.xhr();
  const done = new Promise<UploadResult>((resolve, reject) => {
    xhr.open("PUT", url);
    for (const [k, v] of Object.entries(headers)) xhr.setRequestHeader(k, v);
    xhr.upload.onprogress = (ev) => onProgress(ev.loaded, ev.lengthComputable ? ev.total : body.size);
    xhr.onload = () => (sameUrl(xhr.responseURL, url) ? resolve({ status: xhr.status, body: xhr.responseText ?? "" }) : reject(new RedirectedError()));
    xhr.onerror = () => reject(new Error("network"));
    xhr.onabort = () => reject(new Error("aborted"));
    xhr.ontimeout = () => reject(new Error("network"));
    xhr.send(body);
  });
  return { done, abort: () => xhr.abort() };
}

// ---------------------------------------------------------------- previews in memory (§5)

/**
 * Preview images as blob: URLs, up to a byte budget, the oldest dropped (and revoked) first.
 * Nothing goes to IndexedDB, so a team's files do not stay on the device.
 */
export class PreviewCache {
  private entries = new Map<string, { url: string; bytes: number; tag: string; pins: number }>();
  private total = 0;
  constructor(private readonly media: MediaEnv, private readonly budget: number) {}

  get(key: string): string | undefined {
    const e = this.entries.get(key);
    if (!e) return undefined;
    // Most recently used last.
    this.entries.delete(key);
    this.entries.set(key, e);
    return e.url;
  }

  /** tag: the attachment's type, so a setting change can drop what is now turned off. */
  put(key: string, blob: Blob, tag = ""): string {
    const have = this.get(key);
    if (have) return have;
    const url = this.media.createObjectURL(blob);
    this.entries.set(key, { url, bytes: blob.size, tag, pins: 0 });
    this.total += blob.size;
    this.evict(key);
    return url;
  }

  /** Oldest first until within budget; keep (just stored) and pinned entries (open in the lightbox) stay. */
  private evict(keep: string | null): void {
    for (const [k, e] of this.entries) {
      if (this.total <= this.budget) break;
      if (k === keep || e.pins) continue;
      this.entries.delete(k);
      this.total -= e.bytes;
      this.media.revokeObjectURL(e.url);
    }
  }

  get bytes(): number {
    return this.total;
  }

  get size(): number {
    return this.entries.size;
  }

  /** Keep an entry (and its URL) while something shows it full size; unpin when that closes. */
  pin(key: string): void {
    const e = this.entries.get(key);
    if (e) e.pins++;
  }

  /** A pin may have held the cache over budget: unpinning catches up (this entry, if oldest, goes too). */
  unpin(key: string): void {
    const e = this.entries.get(key);
    if (e && e.pins > 0) e.pins--;
    if (this.total > this.budget) this.evict(null);
  }

  /** Revoke every entry not pinned (a large download is about to need the memory, §4.2). */
  dropUnpinned(): void {
    for (const [k, e] of [...this.entries]) {
      if (e.pins) continue;
      this.entries.delete(k);
      this.total -= e.bytes;
      this.media.revokeObjectURL(e.url);
    }
  }

  /** Revoke the entries whose tag matches (a type the team just turned off). */
  dropWhere(match: (tag: string) => boolean): void {
    for (const [k, e] of [...this.entries]) {
      if (!match(e.tag)) continue;
      this.entries.delete(k);
      this.total -= e.bytes;
      this.media.revokeObjectURL(e.url);
    }
  }

  /** Revoke everything (the team changed). */
  clear(): void {
    for (const e of this.entries.values()) this.media.revokeObjectURL(e.url);
    this.entries.clear();
    this.total = 0;
  }
}

/** One task at a time, in the order asked; a failure does not stop the next. */
export class Exclusive {
  private tail: Promise<void> = Promise.resolve();
  private waiting = 0;

  run<T>(task: () => Promise<T>): Promise<T> {
    this.waiting++;
    const result = this.tail.then(() => {
      this.waiting--;
      return task();
    });
    this.tail = result.then(() => undefined, () => undefined);
    return result;
  }

  /** Tasks queued and not started yet. */
  get queued(): number {
    return this.waiting;
  }
}

/** At most n tasks at a time, in the order asked; a new generation drops what has not started. */
export class Limiter {
  private running = 0;
  private queue: Array<{ gen: number; run: () => Promise<void> }> = [];
  private gen = 0;
  constructor(private readonly n: number) {}

  add(run: () => Promise<void>): void {
    this.queue.push({ gen: this.gen, run });
    this.next();
  }

  /** Forget queued work (the team changed); running downloads finish and are dropped by their caller. */
  reset(): void {
    this.gen++;
    this.queue = [];
  }

  get active(): number {
    return this.running;
  }

  private next(): void {
    while (this.running < this.n && this.queue.length) {
      const job = this.queue.shift()!;
      if (job.gen !== this.gen) continue;
      this.running++;
      void job.run().catch(() => undefined).finally(() => {
        this.running--;
        this.next();
      });
    }
  }
}
