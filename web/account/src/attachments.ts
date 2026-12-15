/**
 * Attachments in the browser chat (docs/specs/web-chat-attachments.md): the rules the page shares
 * with `maxplayer team` (crates/maxplayer-core/src/team_attachments.rs, maxplayer-team blossom.rs and
 * attach.rs). Pure functions; testdata/web-rules/attachments.json pins `imeta` parsing, the upload
 * classifier, file names and the kind 24242 to the Rust side (crates/maxplayer-team/tests/web_rules.rs).
 */
import type { Event, EventTemplate } from "nostr-tools/pure";
import { base64 } from "./nip98.ts";
import type { Signer } from "./signer.ts";

/** An attachment type, as the team setting names it (setting spec §2.1). */
export type Class = "image" | "video" | "audio" | "file";
/** The setting's types in the relay's order. */
export const CLASSES: readonly Class[] = ["image", "video", "audio", "file"];
/** The types the page offers in its setting control: audio waits for the relay (§3.4). */
export const OFFERED: readonly Class[] = ["image", "video", "file"];
/** What a team accepts until an owner or admin chooses (DEFAULT_ATTACHMENT_TYPES, relay and CLI). */
export const DEFAULT_ALLOWED: readonly Class[] = ["image", "video", "file"];

/** Files per message (MAX_PER_MESSAGE). */
export const MAX_PER_MESSAGE = 4;
/** Blossom auth lifetime (AUTH_LIFETIME_SECS): the relay's strict mode allows at most 60 s. */
export const AUTH_LIFETIME_SECS = 55;
/** Longest `filename`, in UTF-8 bytes (MAX_FILENAME_BYTES). */
export const MAX_FILENAME_BYTES = 255;
/** Largest download, for a type with no upload cap (MAX_FETCH_BYTES). */
export const MAX_FETCH_BYTES = 500 * 1024 * 1024;
/** Leading bytes read to classify a file (SNIFF_BYTES). */
export const SNIFF_BYTES = 64 * 1024;
/** Images previewed without asking (§5). */
export const AUTO_PREVIEW_BYTES = 10 * 1024 * 1024;
/** The preview cache's budget (§5). */
export const PREVIEW_CACHE_BYTES = 200 * 1024 * 1024;
/** Downloads above this run one at a time, with the preview cache emptied first (§4.2, peak memory). */
export const LARGE_DOWNLOAD_BYTES = 50 * 1024 * 1024;
/** The most one download holds in memory to hash it before saving (§4.2); bigger ones go to the CLI. */
export const MAX_BROWSER_DOWNLOAD_BYTES = 200 * 1024 * 1024;
/** The canvas rotating a photo is kept under this (the iOS Safari canvas limit, §4.3 step 2). */
export const MAX_ROTATE_PIXELS = 16 * 1000 * 1000;
/** Downloads at a time for automatic previews (§5). */
export const MAX_CONCURRENT_DOWNLOADS = 3;
/** File names and MIME on screen are cut to this many characters (§3.2). */
export const SHOWN_NAME_CHARS = 80;
export const BLOSSOM_KIND = 24242;
export const SETTING_KIND = 9002;
/** The four image types the relay accepts and the page shows (IMAGE_MIMES). */
export const IMAGE_MIMES: readonly string[] = ["image/jpeg", "image/png", "image/gif", "image/webp"];
/** Thumbnails are made by the relay as one of these. */
export const THUMB_MIMES: readonly string[] = ["image/jpeg", "image/png", "image/webp"];

// Copied from the relay (buzz-media validation.rs), as team_attachments.rs does.
const MP4_BRANDS = ["isom", "iso2", "iso3", "iso4", "iso5", "iso6", "iso7", "iso8", "iso9", "mp41", "mp42", "avc1", "dash", "M4V "];

/** Rust's `str::trim` whitespace (Unicode White_Space). JS's trim also strips U+FEFF; Rust does not. */
const RUST_SPACE = /^[\t\n\v\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+|[\t\n\v\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+$/g;
function rustTrim(s: string): string {
  return s.replace(RUST_SPACE, "");
}

/** The relay's rule (Class::of_mime): the MIME's top level, any case. */
export function classOfMime(mime: string): Class {
  const top = rustTrim(mime.split("/")[0] ?? "").toLowerCase();
  return top === "image" || top === "video" || top === "audio" ? top : "file";
}

/** The relay's default upload cap for a type and MIME (Class::cap); audio has none (0). */
export function capFor(cls: Class, mime: string): number {
  if (cls === "image") return mime === "image/gif" ? 10 * 1024 * 1024 : 50 * 1024 * 1024;
  if (cls === "video") return 500 * 1024 * 1024;
  if (cls === "audio") return 0;
  return 100 * 1024 * 1024;
}

/** The most a download of this attachment may read: its type's upload cap (§4.2). */
export function downloadCap(cls: Class, mime: string): number {
  return capFor(cls, mime) || MAX_FETCH_BYTES;
}

function hex64(s: string): boolean {
  return /^[0-9a-f]{64}$/.test(s);
}

/** `relay.example` or `relay.example:8443` for a `wss://`/`ws://` relay URL (relay_host). */
export function relayHost(relay: string): string | null {
  let u: URL;
  try {
    u = new URL(relay);
  } catch {
    return null;
  }
  if (!u.hostname) return null;
  return u.port ? u.hostname.toLowerCase() + ":" + u.port : u.hostname.toLowerCase();
}

/** The origin media lives on: `wss://h` -> `https://h`, `ws://h` -> `http://h` (media_origin). */
export function mediaOrigin(relay: string): string | null {
  let scheme: string;
  try {
    const p = new URL(relay).protocol;
    if (p === "wss:") scheme = "https";
    else if (p === "ws:") scheme = "http";
    else return null;
  } catch {
    return null;
  }
  const host = relayHost(relay);
  return host ? scheme + "://" + host : null;
}

/** The §4.1 URL rule (is_local_media_url): this relay's `/media/<x>.<ext>`, nothing else. */
export function isLocalMediaUrl(url: string, relay: string, x: string): boolean {
  let rest: string;
  if (url.startsWith("/media/")) rest = url.slice("/media/".length);
  else {
    const origin = mediaOrigin(relay);
    if (!origin || !url.startsWith(origin)) return false;
    const after = url.slice(origin.length);
    if (!after.startsWith("/media/")) return false;
    rest = after.slice("/media/".length);
  }
  if (/[?#%/]/.test(rest)) return false;
  const dot = rest.indexOf(".");
  if (dot < 0) return false;
  const hash = rest.slice(0, dot);
  const ext = rest.slice(dot + 1);
  return hash === x && /^[a-z0-9]{1,8}$/.test(ext);
}

/** The thumbnail rule (is_local_thumb_url): this relay's `/media/<x>.thumb.<ext>`, same blob. */
export function isLocalThumbUrl(thumb: string, relay: string, x: string): boolean {
  let path: string | null = null;
  if (thumb.startsWith("/media/")) path = thumb.slice("/media/".length);
  else {
    const origin = mediaOrigin(relay);
    if (origin && thumb.startsWith(origin) && thumb.slice(origin.length).startsWith("/media/")) path = thumb.slice(origin.length + "/media/".length);
  }
  if (path === null || !path.startsWith(x)) return false;
  const after = path.slice(x.length);
  if (!after.startsWith(".thumb.")) return false;
  return hex64(x) && /^[a-z0-9]{1,8}$/.test(after.slice(".thumb.".length));
}

/**
 * The absolute URL of a checked media path, always on the relay's own origin (§4.1): a relative
 * `/media/…` resolves against the relay, never against the page's origin.
 */
export function mediaUrl(url: string, relay: string): string | null {
  const origin = mediaOrigin(relay);
  if (!origin) return null;
  if (!url.startsWith("/media/") && !url.startsWith(origin + "/media/")) return null;
  let u: URL;
  try {
    u = new URL(url, origin + "/");
  } catch {
    return null;
  }
  return u.origin === origin && u.pathname.startsWith("/media/") ? u.href : null;
}

/** One attachment of a message, after the §4.1 rules. */
export interface Imeta {
  url: string;
  m: string;
  x: string;
  size: number;
  dim: string | null;
  filename: string | null;
  /** Kept only under isLocalThumbUrl. */
  thumb: string | null;
  /** As sent; checked by the blurhash decoder before use. */
  blurhash: string | null;
  class: Class;
}

const U64_MAX = 18446744073709551615n;

/** One `imeta` tag's fields (after "imeta"): the attachment, or null when it breaks the rules (parse_imeta). */
export function parseImeta(fields: readonly unknown[], relay: string): Imeta | null {
  const url: string[] = [], m: string[] = [], x: string[] = [], size: string[] = [];
  let dim: string | null = null, filename: string | null = null, thumb: string | null = null, blurhash: string | null = null;
  for (const field of fields) {
    if (typeof field !== "string") continue;
    const sp = field.indexOf(" ");
    if (sp < 0) continue;
    const key = field.slice(0, sp), value = field.slice(sp + 1);
    if (key === "url") url.push(value);
    else if (key === "m") m.push(value);
    else if (key === "x") x.push(value);
    else if (key === "size") size.push(value);
    else if (key === "dim") dim = value;
    else if (key === "filename") filename = value;
    else if (key === "thumb") thumb = value;
    else if (key === "blurhash") blurhash = value;
  }
  if (url.length !== 1 || m.length !== 1 || x.length !== 1 || size.length !== 1) return null;
  // Rust's u64 parse: an optional +, then digits, at most u64::MAX.
  if (!/^\+?[0-9]+$/.test(size[0]!) || BigInt(size[0]!.replace(/^\+/, "")) > U64_MAX) return null;
  const [u, mime, hash] = [url[0]!, m[0]!, x[0]!];
  if (!hex64(hash) || !mime || !isLocalMediaUrl(u, relay, hash)) return null;
  return {
    url: u, m: mime, x: hash, size: Number(size[0]!.replace(/^\+/, "")), dim, filename,
    thumb: thumb !== null && isLocalThumbUrl(thumb, relay, hash) ? thumb : null,
    blurhash, class: classOfMime(mime),
  };
}

/** Every `imeta` of a message in tag order: the attachment, or null for an invalid one (imetas). */
export function imetas(e: Pick<Event, "tags">, relay: string): Array<Imeta | null> {
  return e.tags.filter((t) => t[0] === "imeta").map((t) => parseImeta(t.slice(1), relay));
}

/** `dim` as two numbers, only when it is exactly `^[1-9]\d{0,4}x[1-9]\d{0,4}$` (§4.1). */
export function parseDim(dim: string | null): { w: number; h: number } | null {
  const m = typeof dim === "string" ? /^([1-9][0-9]{0,4})x([1-9][0-9]{0,4})$/.exec(dim) : null;
  return m ? { w: Number(m[1]), h: Number(m[2]) } : null;
}

/** A preview box from `dim`: at most 360×360 CSS px, aspect kept; 4:3 without a usable one. */
export function previewBox(dim: string | null, max = 360): { w: number; h: number } {
  const d = parseDim(dim);
  if (!d) return { w: 320, h: 240 };
  const scale = Math.min(1, max / d.w, max / d.h);
  return { w: Math.max(1, Math.round(d.w * scale)), h: Math.max(1, Math.round(d.h * scale)) };
}

// ---------------------------------------------------------------- the upload classifier (§4.3)

/** What the relay would make of a file: accepted as a type and MIME, or refused (the MIME it looks like). */
export type Sniff = { class: Class; mime: string } | { refused: string };

function ascii(b: Uint8Array, at: number, s: string): boolean {
  if (b.length < at + s.length) return false;
  for (let i = 0; i < s.length; i++) if (b[at + i] !== s.charCodeAt(i)) return false;
  return true;
}

function bytesAt(b: Uint8Array, at: number, xs: number[]): boolean {
  if (b.length < at + xs.length) return false;
  return xs.every((v, i) => b[at + i] === v);
}

/** The ftyp box's payload (major brand, version, compatible brands), as ftyp_payload. */
function ftypPayload(b: Uint8Array): Uint8Array | null {
  if (b.length < 16 || !ascii(b, 4, "ftyp")) return null;
  const view = new DataView(b.buffer, b.byteOffset, b.byteLength);
  const compact = view.getUint32(0);
  let declared: number, header: number;
  if (compact === 1) {
    if (b.length < 24) return null;
    declared = Number(view.getBigUint64(8));
    header = 16;
  } else if (compact === 0) {
    declared = b.length;
    header = 8;
  } else {
    declared = compact;
    header = 8;
  }
  if (declared < header + 8) return null;
  const end = Math.min(declared, b.length);
  return end >= header + 8 ? b.subarray(header, end) : null;
}

function isMp4(b: Uint8Array): boolean {
  const p = ftypPayload(b);
  if (!p) return false;
  const brand = (at: number) => MP4_BRANDS.includes(String.fromCharCode(...p.subarray(at, at + 4)));
  if (brand(0)) return true;
  for (let at = 8; at + 4 <= p.length; at += 4) if (brand(at)) return true;
  return false;
}

/**
 * Classify a file from its first bytes (SNIFF_BYTES), the subset of `classify` the page checks
 * before uploading (§4.3 step 1): the four images, mp4, other ISO-BMFF and image/video magic
 * (refused), executables (refused), common audio (the relay takes none yet), else a file. The
 * relay still sniffs everything; anything missed here it refuses there.
 */
export function classify(b: Uint8Array): Sniff {
  // Every ISO-BMFF goes to the relay's video pipeline, which takes only the mp4 brands.
  if (b.length > 11 && ascii(b, 4, "ftyp")) return isMp4(b) ? { class: "video", mime: "video/mp4" } : { refused: "application/iso-bmff" };
  // infer's order: applications first, then images, video and audio.
  if (b.length > 52 && bytesAt(b, 0, [0x7f, 0x45, 0x4c, 0x46])) return { refused: "application/x-executable" };
  if (b.length > 1 && ascii(b, 0, "MZ")) return { refused: "application/vnd.microsoft.portable-executable" };
  if (b.length >= 4 && ((b[0] === 0xcf || b[0] === 0xce) && bytesAt(b, 1, [0xfa, 0xed, 0xfe]) || bytesAt(b, 0, [0xfe, 0xed, 0xfa]) && (b[3] === 0xcf || b[3] === 0xce))) {
    return { refused: "application/x-mach-binary" };
  }
  if (b.length > 2 && bytesAt(b, 0, [0xff, 0xd8, 0xff])) return { class: "image", mime: "image/jpeg" };
  if (b.length > 12 && bytesAt(b, 0, [0, 0, 0, 0x0c, 0x6a, 0x50, 0x20, 0x20, 0x0d, 0x0a, 0x87, 0x0a, 0])) return { refused: "image/jp2" };
  if (b.length > 3 && bytesAt(b, 0, [0x89, 0x50, 0x4e, 0x47])) return { class: "image", mime: "image/png" };
  if (b.length > 2 && ascii(b, 0, "GIF")) return { class: "image", mime: "image/gif" };
  if (b.length > 11 && ascii(b, 8, "WEBP")) return { class: "image", mime: "image/webp" };
  if (b.length > 9 && (bytesAt(b, 0, [0x49, 0x49, 0x2a, 0]) || bytesAt(b, 0, [0x4d, 0x4d, 0, 0x2a]))) return { refused: "image/tiff" };
  if (b.length > 1 && ascii(b, 0, "BM")) return { refused: "image/bmp" };
  if (b.length > 2 && bytesAt(b, 0, [0x49, 0x49, 0xbc])) return { refused: "image/vnd.ms-photo" };
  if (b.length > 3 && ascii(b, 0, "8BPS")) return { refused: "image/vnd.adobe.photoshop" };
  if (b.length > 3 && bytesAt(b, 0, [0, 0, 1, 0])) return { refused: "image/vnd.microsoft.icon" };
  if ((b.length > 2 && bytesAt(b, 0, [0xff, 0x0a])) || (b.length > 11 && bytesAt(b, 0, [0, 0, 0, 0x0c, 0x4a, 0x58, 0x4c, 0x20, 0x0d, 0x0a, 0x87, 0x0a]))) return { refused: "image/jxl" };
  if (b.length > 3 && bytesAt(b, 0, [0x1a, 0x45, 0xdf, 0xa3])) return { refused: "video/webm" };
  if (b.length > 15 && (ascii(b, 4, "moov") || ascii(b, 4, "mdat") || ascii(b, 12, "mdat"))) return { refused: "video/quicktime" };
  if (b.length > 10 && ascii(b, 0, "RIFF") && ascii(b, 8, "AVI")) return { refused: "video/x-msvideo" };
  if (b.length > 9 && bytesAt(b, 0, [0x30, 0x26, 0xb2, 0x75, 0x8e, 0x66, 0xcf, 0x11, 0xa6, 0xd9])) return { refused: "video/x-ms-wmv" };
  if (b.length > 3 && bytesAt(b, 0, [0, 0, 1]) && b[3]! >= 0xb0 && b[3]! <= 0xbf) return { refused: "video/mpeg" };
  if (b.length > 3 && bytesAt(b, 0, [0x46, 0x4c, 0x56, 0x01])) return { refused: "video/x-flv" };
  if (b.length > 2 && (ascii(b, 0, "ID3") || bytesAt(b, 0, [0xff, 0xfb]))) return { class: "audio", mime: "audio/mpeg" };
  if (b.length > 3 && ascii(b, 0, "OggS")) return { class: "audio", mime: "audio/ogg" };
  if (b.length > 3 && ascii(b, 0, "fLaC")) return { class: "audio", mime: "audio/x-flac" };
  if (b.length > 11 && ascii(b, 0, "RIFF") && ascii(b, 8, "WAVE")) return { class: "audio", mime: "audio/x-wav" };
  return { class: "file", mime: "application/octet-stream" };
}

/** Whether these bytes are the image type `mime` names (display needs both to agree, §2.2). */
export function sniffsAs(head: Uint8Array, mime: string): boolean {
  const s = classify(head);
  return "class" in s && s.class === "image" && s.mime === mime;
}

/**
 * Whether a download's first bytes classify to the type `m` names (§4.2, fetch spec §4.5): the
 * same class, and for images and video the same MIME. Bytes the classifier refuses never match.
 */
export function sameType(head: Uint8Array, m: string): boolean {
  const s = classify(head);
  if ("refused" in s || s.class !== classOfMime(m)) return false;
  return s.class === "image" || s.class === "video" ? s.mime === m : true;
}

// ---------------------------------------------------------------- names and sizes

function wellFormed(s: string): string {
  return s.replace(/[\ud800-\udbff](?![\udc00-\udfff])|(?<![\ud800-\udbff])[\udc00-\udfff]/g, "\ufffd");
}

const encoder = new TextEncoder();

/** A sender file name made safe for `imeta` (sanitize_filename): `/`, `\` and controls become `_`, cut at 255 bytes on a character boundary, `file` when nothing is left. */
export function sanitizeFilename(name: string): string {
  let out = "";
  let bytes = 0;
  for (const ch of wellFormed(name)) {
    const c = ch === "/" || ch === "\\" || /^\p{Cc}$/u.test(ch) ? "_" : ch;
    const n = encoder.encode(c).length;
    if (bytes + n > MAX_FILENAME_BYTES) break;
    out += c;
    bytes += n;
  }
  return rustTrim(out) === "" ? "file" : out;
}

/**
 * A sender's file name as the page shows and saves it (§3.3): sanitize_filename, then Unicode
 * format characters (\p{Cf}: bidi overrides, zero-width marks) removed; `file` if nothing is left.
 */
export function displayName(filename: string | null): string {
  const name = sanitizeFilename(filename ?? "").replace(/\p{Cf}/gu, "");
  return rustTrim(name) === "" ? "file" : name;
}

/** The extension a download takes from the relay's MIME (§3.3), or null for a MIME not in the map. */
const EXTENSIONS: Record<string, string> = {
  "image/png": "png",
  "image/jpeg": "jpg",
  "image/gif": "gif",
  "image/webp": "webp",
  "video/mp4": "mp4",
  "application/pdf": "pdf",
  "application/zip": "zip",
  "application/vnd.openxmlformats-officedocument.wordprocessingml.document": "docx",
  "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet": "xlsx",
  "application/vnd.openxmlformats-officedocument.presentationml.presentation": "pptx",
  "application/vnd.oasis.opendocument.text": "odt",
  "application/vnd.oasis.opendocument.spreadsheet": "ods",
  "application/vnd.oasis.opendocument.presentation": "odp",
  "application/epub+zip": "epub",
  "text/plain": "txt",
  "text/csv": "csv",
  "application/json": "json",
};

export function extensionFor(mime: string): string | null {
  return Object.prototype.hasOwnProperty.call(EXTENSIONS, mime) ? EXTENSIONS[mime]! : null;
}

/** Extensions a name may keep when the MIME is not in the map: plain data that nothing runs or renders. */
const PLAIN_DATA = new Set(["txt", "md", "csv", "tsv", "json", "log", "yaml", "yml", "toml"]);

/**
 * The name a download is saved under (§3.3): displayName, with the extension of the relay's MIME
 * when it is in the map (`photo.png` sent as a PDF saves as `photo.pdf`); for any other MIME the
 * name keeps a plain-data extension, else `.bin` is appended (`run.sh` → `run.sh.bin`).
 */
export function downloadName(filename: string | null, mime: string): string {
  const name = displayName(filename);
  const dot = name.lastIndexOf(".");
  const base = dot > 0 ? name.slice(0, dot) : name;
  const have = dot > 0 ? name.slice(dot + 1).toLowerCase() : "";
  const ext = extensionFor(mime);
  if (ext === null) return PLAIN_DATA.has(have) ? name : name + ".bin";
  if (have === ext || (ext === "jpg" && have === "jpeg")) return name;
  return base + "." + ext;
}

/** Sizes as people read them, as the CLI writes them (human_size): `12 KB`, `3.4 MB`. */
export function humanSize(bytes: number): string {
  const K = 1024;
  if (bytes < K) return bytes + " B";
  if (bytes < K * K) return Math.ceil(bytes / K) + " KB";
  if (bytes < K * K * K) return (bytes / (K * K)).toFixed(1) + " MB";
  return (bytes / (K * K * K)).toFixed(1) + " GB";
}

const IN_WORDS: Record<string, string> = {
  "application/pdf": "PDF",
  "application/zip": "ZIP archive",
  "application/gzip": "gzip archive",
  "application/x-tar": "tar archive",
  "application/x-7z-compressed": "7z archive",
  "application/vnd.rar": "RAR archive",
  "text/plain": "Text",
  "text/csv": "CSV",
  "application/json": "JSON",
  "application/vnd.openxmlformats-officedocument.wordprocessingml.document": "Word document",
  "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet": "Excel spreadsheet",
  "application/vnd.openxmlformats-officedocument.presentationml.presentation": "PowerPoint presentation",
  "application/msword": "Word document",
  "application/vnd.ms-excel": "Excel spreadsheet",
  "application/vnd.oasis.opendocument.text": "OpenDocument text",
  "application/vnd.oasis.opendocument.spreadsheet": "OpenDocument spreadsheet",
  "application/octet-stream": "File",
  "video/mp4": "MP4 video",
  "image/jpeg": "JPEG image",
  "image/png": "PNG image",
  "image/gif": "GIF image",
  "image/webp": "WebP image",
};

/** The type in words (§3.2): "PDF", "ZIP archive", otherwise the MIME. */
export function typeInWords(mime: string): string {
  return IN_WORDS[mime] ?? mime;
}

/** Cut to SHOWN_NAME_CHARS characters with an ellipsis (§3.2). */
export function shortName(s: string, max = SHOWN_NAME_CHARS): string {
  const chars = [...s];
  return chars.length <= max ? s : chars.slice(0, max - 1).join("") + "…";
}

// ---------------------------------------------------------------- Blossom (kind 24242)

export type Verb = "upload" | "get";

/** The unsigned kind 24242 a Blossom request carries (blossom_event): content, t, x, server, expiration. */
export function blossomTemplate(verb: Verb, x: string, relay: string, createdAt: number): EventTemplate {
  if (!hex64(x)) throw new Error("blossom: invalid sha256");
  const host = relayHost(relay);
  if (!host) throw new Error("blossom: invalid relay url");
  return {
    kind: BLOSSOM_KIND,
    created_at: createdAt,
    content: (verb === "upload" ? "Upload " : "Get ") + x,
    tags: [["t", verb], ["x", x], ["server", host], ["expiration", String(createdAt + AUTH_LIFETIME_SECS)]],
  };
}

/** `Authorization: Nostr <base64>` for one request, signed just before use (blossom_auth). */
export async function blossomAuth(signer: Signer, verb: Verb, x: string, relay: string, now: number): Promise<string> {
  const event = await signer.sign(blossomTemplate(verb, x, relay, now));
  return "Nostr " + base64(encoder.encode(JSON.stringify(event)));
}

// ---------------------------------------------------------------- upload descriptor and the message

/** The Blossom descriptor `PUT /upload` returns. */
export interface Descriptor {
  url: string;
  sha256: string;
  size: number;
  type: string;
  dim?: string;
  blurhash?: string;
  thumb?: string;
  duration?: number;
}

/** The descriptor as JSON, or null when it is not one (missing or mistyped fields). */
export function readDescriptor(v: unknown): Descriptor | null {
  if (!v || typeof v !== "object") return null;
  const d = v as Record<string, unknown>;
  if (typeof d.url !== "string" || typeof d.sha256 !== "string" || typeof d.size !== "number" || typeof d.type !== "string") return null;
  const opt = (k: string) => (typeof d[k] === "string" ? (d[k] as string) : undefined);
  return {
    url: d.url, sha256: d.sha256, size: d.size, type: d.type, dim: opt("dim"), blurhash: opt("blurhash"), thumb: opt("thumb"),
    duration: typeof d.duration === "number" && Number.isFinite(d.duration) ? d.duration : undefined,
  };
}

/** check_descriptor: the relay stored these bytes, under a local media URL, with a type. Null when fine, else why not. */
export function checkDescriptor(d: Descriptor, sha256: string, size: number, relay: string): string | null {
  if (d.sha256 !== sha256 || d.size !== size) return "the relay stored different bytes (hash or size differ)";
  if (!isLocalMediaUrl(d.url, relay, sha256)) return "the relay returned a media URL outside this relay";
  if (!d.type.trim() || /\s/.test(d.type)) return "the relay returned no type";
  return null;
}

/** The `imeta` tag for one uploaded file, fields in the order `maxplayer team send` writes them. */
export function imetaTag(d: Descriptor, filename: string, relay: string): string[] {
  const tag = ["imeta", "url " + d.url, "m " + d.type, "x " + d.sha256, "size " + d.size];
  if (d.dim) tag.push("dim " + d.dim);
  if (d.blurhash) tag.push("blurhash " + d.blurhash);
  if (d.thumb && isLocalThumbUrl(d.thumb, relay, d.sha256)) tag.push("thumb " + d.thumb);
  if (classOfMime(d.type) === "video" && d.duration !== undefined) tag.push("duration " + String(d.duration));
  tag.push("filename " + sanitizeFilename(filename));
  return tag;
}

// ---------------------------------------------------------------- the team setting (setting spec §2)

/**
 * The team's allowed types from the relay's 39000: the known values its `attachments` tag lists
 * (a bare tag is none). No tag, or no 39000 yet, is the default (DEFAULT_ALLOWED): the relay lets a
 * team whose owner never chose accept image, video and file, and publishes that list; a team's
 * 39000 signed before the relay had the setting carries no tag.
 */
export function allowedTypes(meta: Pick<Event, "tags"> | undefined): Set<Class> {
  const tag = meta?.tags.find((t) => t[0] === "attachments");
  if (!tag) return new Set(DEFAULT_ALLOWED);
  return new Set(tag.slice(1).filter((v): v is Class => (CLASSES as readonly string[]).includes(v)));
}

/** Kind 9002 setting the team's types (`maxplayer team settings --attachments`), in the relay's order. */
export function settingTemplate(channel: string, types: Iterable<Class>, createdAt: number): EventTemplate {
  const want = new Set(types);
  return { kind: SETTING_KIND, created_at: createdAt, content: "", tags: [["h", channel], ["attachments", ...CLASSES.filter((c) => want.has(c))]] };
}

/** "image", "video", "file" in words for the setting control and refusals. */
export const CLASS_WORDS: Record<Class, string> = { image: "Images", video: "Videos", audio: "Audio", file: "Files" };
