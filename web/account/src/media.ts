/**
 * The page's media I/O (docs/specs/web-chat-attachments.md §4, §5): streaming SHA-256, a verified
 * download from this relay's /media/, the upload with progress, image metadata stripping, the
 * in-memory preview cache and the download queue. Everything that touches the browser goes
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
   * Decode an image (camera rotation applied) and encode it again in the same format: no EXIF,
   * GPS, XMP or colour profile survives. Null when the browser cannot.
   */
  reencode(b: Blob, mime: string): Promise<Blob | null>;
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

/** The relay refused a request; its reason is shown as it is. */
export class RefusedError extends Error {}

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
 * progress from the XHR's upload events. Rejects only on a network failure; a refusal resolves
 * with its status and body.
 */
export function putUpload(media: MediaEnv, url: string, body: Blob, headers: Record<string, string>, onProgress: (sent: number, total: number) => void): { done: Promise<UploadResult>; abort(): void } {
  const xhr = media.xhr();
  const done = new Promise<UploadResult>((resolve, reject) => {
    xhr.open("PUT", url);
    for (const [k, v] of Object.entries(headers)) xhr.setRequestHeader(k, v);
    xhr.upload.onprogress = (ev) => onProgress(ev.loaded, ev.lengthComputable ? ev.total : body.size);
    xhr.onload = () => resolve({ status: xhr.status, body: xhr.responseText ?? "" });
    xhr.onerror = () => reject(new Error("network"));
    xhr.onabort = () => reject(new Error("aborted"));
    xhr.ontimeout = () => reject(new Error("network"));
    xhr.send(body);
  });
  return { done, abort: () => xhr.abort() };
}

// ---------------------------------------------------------------- metadata the relay refuses

const PNG_SIG = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
/** Ancillary PNG chunks the relay keeps (buzz-media validate_png_metadata_free). */
const PNG_RENDERING = new Set(["cHRM", "gAMA", "sBIT", "sRGB", "bKGD", "hIST", "tRNS", "sPLT", "acTL", "fcTL", "fdAT"]);

function concat(parts: Uint8Array[]): Uint8Array {
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
  let at = 0;
  for (const p of parts) {
    out.set(p, at);
    at += p.length;
  }
  return out;
}

/**
 * A canvas-made PNG or JPEG trimmed to the relay's structural allowlist: some encoders add a
 * physical-size chunk (pHYs) or a colour profile the relay refuses. Bytes the walk does not
 * understand come back unchanged; the relay still decides. Other types are returned as they are.
 */
export function scrub(bytes: Uint8Array, mime: string): Uint8Array {
  if (mime === "image/png") return scrubPng(bytes) ?? bytes;
  if (mime === "image/jpeg") return scrubJpeg(bytes) ?? bytes;
  return bytes;
}

function scrubPng(b: Uint8Array): Uint8Array | null {
  if (b.length < 8 || !PNG_SIG.every((v, i) => b[i] === v)) return null;
  const view = new DataView(b.buffer, b.byteOffset, b.byteLength);
  const keep: Uint8Array[] = [b.subarray(0, 8)];
  let i = 8;
  while (i + 12 <= b.length) {
    const len = view.getUint32(i);
    const end = i + 12 + len;
    if (end > b.length) return null;
    const kind = String.fromCharCode(b[i + 4]!, b[i + 5]!, b[i + 6]!, b[i + 7]!);
    const ancillary = (b[i + 4]! & 0x20) !== 0;
    if (!ancillary || PNG_RENDERING.has(kind)) keep.push(b.subarray(i, end));
    i = end;
    if (kind === "IEND") return concat(keep);
  }
  return null;
}

function scrubJpeg(b: Uint8Array): Uint8Array | null {
  if (b.length < 4 || b[0] !== 0xff || b[1] !== 0xd8) return null;
  const keep: Uint8Array[] = [b.subarray(0, 2)];
  let i = 2;
  while (i + 4 <= b.length) {
    if (b[i] !== 0xff) return null;
    const marker = b[i + 1]!;
    if (marker === 0xda) {
      // Start of scan: the rest is image data up to EOI; nothing after it is kept.
      let end = b.length;
      while (end > i + 2 && !(b[end - 2] === 0xff && b[end - 1] === 0xd9)) end--;
      if (end <= i + 2) return null;
      keep.push(b.subarray(i, end));
      return concat(keep);
    }
    const len = (b[i + 2]! << 8) | b[i + 3]!;
    const end = i + 2 + len;
    if (len < 2 || end > b.length) return null;
    const payload = b.subarray(i + 4, end);
    const isJfif = marker === 0xe0 && payload.length >= 14 && String.fromCharCode(...payload.subarray(0, 5)) === "JFIF\0" && payload.length === 14 + 3 * payload[12]! * payload[13]!;
    const isAdobe = marker === 0xee && payload.length === 12 && String.fromCharCode(...payload.subarray(0, 5)) === "Adobe";
    const metadata = (marker >= 0xe0 && marker <= 0xef && !isJfif && !isAdobe) || marker === 0xfe;
    if (!metadata) keep.push(b.subarray(i, end));
    i = end;
  }
  return null;
}

// ---------------------------------------------------------------- previews in memory (§5)

/**
 * Preview images as blob: URLs, up to a byte budget, the oldest dropped (and revoked) first.
 * Nothing goes to IndexedDB, so a team's files do not stay on the device.
 */
export class PreviewCache {
  private entries = new Map<string, { url: string; bytes: number }>();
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

  put(key: string, blob: Blob): string {
    const have = this.get(key);
    if (have) return have;
    const url = this.media.createObjectURL(blob);
    this.entries.set(key, { url, bytes: blob.size });
    this.total += blob.size;
    for (const [k, e] of this.entries) {
      if (this.total <= this.budget || k === key) break;
      this.entries.delete(k);
      this.total -= e.bytes;
      this.media.revokeObjectURL(e.url);
    }
    return url;
  }

  get bytes(): number {
    return this.total;
  }

  get size(): number {
    return this.entries.size;
  }

  /** Revoke everything (the team changed). */
  clear(): void {
    for (const e of this.entries.values()) this.media.revokeObjectURL(e.url);
    this.entries.clear();
    this.total = 0;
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
