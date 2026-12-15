/**
 * Image metadata removed by rewriting the container, not redrawing it
 * (docs/specs/web-chat-attachments.md §4.3 step 2). The relay refuses EXIF, XMP, colour profiles
 * and any chunk outside a structural allowlist (buzz-media validation.rs
 * validate_image_metadata_free); this keeps exactly what that allowlist keeps, so a phone photo
 * is accepted without a canvas, animation survives, and the type never changes.
 *
 * Every function returns null for bytes whose structure it does not follow; the caller then sends
 * them as they are and the relay decides.
 */

export interface Stripped {
  bytes: Uint8Array;
  /** Something was dropped (the chip says "location and camera data removed"). */
  removed: boolean;
}

function concat(parts: Uint8Array[]): Uint8Array {
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
  let at = 0;
  for (const p of parts) {
    out.set(p, at);
    at += p.length;
  }
  return out;
}

function ascii(b: Uint8Array, at: number, s: string): boolean {
  if (at + s.length > b.length) return false;
  for (let i = 0; i < s.length; i++) if (b[at + i] !== s.charCodeAt(i)) return false;
  return true;
}

/** JPEG, PNG and WebP stripped; GIF and everything else returned as they are. */
export function stripMetadata(bytes: Uint8Array, mime: string): Stripped | null {
  if (mime === "image/jpeg") return stripJpeg(bytes);
  if (mime === "image/png") return stripPng(bytes);
  if (mime === "image/webp") return stripWebp(bytes);
  return { bytes, removed: false };
}

// ---------------------------------------------------------------- JPEG

/** An APP0, APP14, other APPn or COM segment the relay refuses (validate_jpeg_metadata_free). */
function jpegMetadata(marker: number, payload: Uint8Array): boolean {
  if (marker === 0xe0) {
    const canonicalJfif = payload.length >= 14 && ascii(payload, 0, "JFIF\0") && payload.length === 14 + 3 * payload[12]! * payload[13]!;
    return !canonicalJfif;
  }
  if (marker === 0xee) return !(payload.length === 12 && ascii(payload, 0, "Adobe"));
  return (marker >= 0xe1 && marker <= 0xed) || marker === 0xef || marker === 0xfe;
}

/**
 * Keeps SOI, the frame, tables and scans, a canonical JFIF/Adobe header, and EOI; drops APP1
 * (EXIF, XMP), APP2 (ICC), APP13, the other APPn, COM, and anything after EOI.
 */
export function stripJpeg(b: Uint8Array): Stripped | null {
  if (b.length < 4 || b[0] !== 0xff || b[1] !== 0xd8) return null;
  const out: Uint8Array[] = [b.subarray(0, 2)];
  let removed = false;
  let i = 2;
  for (;;) {
    if (i >= b.length || b[i] !== 0xff) return null;
    let j = i;
    while (j < b.length && b[j] === 0xff) j++;
    if (j >= b.length) return null;
    const marker = b[j]!;
    if (marker === 0xd9) {
      out.push(Uint8Array.of(0xff, 0xd9));
      if (j + 1 < b.length) removed = true;
      return { bytes: concat(out), removed };
    }
    if (marker === 0xd8 || marker === 0x00) return null;
    if ((marker >= 0xd0 && marker <= 0xd7) || marker === 0x01) {
      out.push(Uint8Array.of(0xff, marker));
      i = j + 1;
      continue;
    }
    if (j + 3 > b.length) return null;
    const len = (b[j + 1]! << 8) | b[j + 2]!;
    const end = j + 1 + len;
    if (len < 2 || end > b.length) return null;
    if (jpegMetadata(marker, b.subarray(j + 3, end))) removed = true;
    else out.push(Uint8Array.of(0xff, marker), b.subarray(j + 1, end));
    i = end;
    if (marker === 0xda) {
      // Entropy-coded data runs to the next marker that is neither a stuffed 0x00 nor a restart.
      let k = i;
      while (k < b.length) {
        if (b[k] !== 0xff) {
          k++;
          continue;
        }
        let n = k + 1;
        while (n < b.length && b[n] === 0xff) n++;
        if (n >= b.length) return null;
        if (b[n] === 0x00 || (b[n]! >= 0xd0 && b[n]! <= 0xd7)) {
          k = n + 1;
          continue;
        }
        break;
      }
      out.push(b.subarray(i, k));
      i = k;
    }
  }
}

/** The EXIF orientation (1–8) of a JPEG; 1 when it has none or it cannot be read. */
export function jpegOrientation(b: Uint8Array): number {
  if (b.length < 4 || b[0] !== 0xff || b[1] !== 0xd8) return 1;
  let i = 2;
  // The same walk as stripJpeg: 0xFF fill bytes before a marker, and markers without a length.
  while (i < b.length && b[i] === 0xff) {
    let j = i;
    while (j < b.length && b[j] === 0xff) j++;
    if (j >= b.length) return 1;
    const marker = b[j]!;
    if (marker === 0xda || marker === 0xd9) return 1;
    if ((marker >= 0xd0 && marker <= 0xd7) || marker === 0x01) {
      i = j + 1;
      continue;
    }
    if (j + 3 > b.length) return 1;
    const len = (b[j + 1]! << 8) | b[j + 2]!;
    const end = j + 1 + len;
    if (len < 2 || end > b.length) return 1;
    if (marker === 0xe1 && ascii(b, j + 3, "Exif\0\0")) return exifOrientation(b.subarray(j + 9, end));
    i = end;
  }
  return 1;
}

function exifOrientation(t: Uint8Array): number {
  if (t.length < 8) return 1;
  const le = t[0] === 0x49 && t[1] === 0x49;
  if (!le && !(t[0] === 0x4d && t[1] === 0x4d)) return 1;
  const v = new DataView(t.buffer, t.byteOffset, t.byteLength);
  const u16 = (at: number) => v.getUint16(at, le);
  const u32 = (at: number) => v.getUint32(at, le);
  if (u16(2) !== 42) return 1;
  const ifd = u32(4);
  if (ifd + 2 > t.length) return 1;
  const n = u16(ifd);
  for (let k = 0; k < n; k++) {
    const e = ifd + 2 + 12 * k;
    if (e + 12 > t.length) return 1;
    if (u16(e) === 0x0112) {
      const o = u16(e + 8);
      return o >= 1 && o <= 8 ? o : 1;
    }
  }
  return 1;
}

// ---------------------------------------------------------------- PNG

const PNG_SIG = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
/** Ancillary chunks the relay keeps (rendering and animation, tRNS included; never pHYs or text). */
const PNG_KEEP = new Set(["cHRM", "gAMA", "sBIT", "sRGB", "bKGD", "hIST", "tRNS", "sPLT", "acTL", "fcTL", "fdAT"]);

/** Keeps the critical chunks and PNG_KEEP; drops eXIf, iCCP, tEXt/zTXt/iTXt, pHYs, time, private chunks and anything after IEND. */
export function stripPng(b: Uint8Array): Stripped | null {
  if (b.length < 8 || !PNG_SIG.every((v, i) => b[i] === v)) return null;
  const view = new DataView(b.buffer, b.byteOffset, b.byteLength);
  const out: Uint8Array[] = [b.subarray(0, 8)];
  let removed = false;
  let i = 8;
  while (i + 12 <= b.length) {
    const len = view.getUint32(i);
    const end = i + 12 + len;
    if (end > b.length) return null;
    const kind = String.fromCharCode(b[i + 4]!, b[i + 5]!, b[i + 6]!, b[i + 7]!);
    const ancillary = (b[i + 4]! & 0x20) !== 0;
    if (!ancillary || PNG_KEEP.has(kind)) out.push(b.subarray(i, end));
    else removed = true;
    i = end;
    if (kind === "IEND") {
      if (i < b.length) removed = true;
      return { bytes: concat(out), removed };
    }
  }
  return null;
}

// ---------------------------------------------------------------- WebP

/** VP8X flags for an ICC profile, EXIF and XMP: the relay refuses them even without their chunks. */
const VP8X_METADATA = 0x20 | 0x08 | 0x04;
/** What an animation frame (ANMF) may hold after its 16-byte header. */
const FRAME_KEEP = new Set(["ALPH", "VP8 ", "VP8L"]);
const WEBP_KEEP = new Set(["VP8 ", "VP8L", "VP8X", "ALPH", "ANIM", "ANMF"]);

function riffChunk(kind: string, payload: Uint8Array): Uint8Array {
  const out = new Uint8Array(8 + payload.length + (payload.length & 1));
  for (let i = 0; i < 4; i++) out[i] = kind.charCodeAt(i);
  new DataView(out.buffer).setUint32(4, payload.length, true);
  out.set(payload, 8);
  return out;
}

/** Each RIFF chunk in [from, to): kind, payload and the next offset; null when one runs past the end. */
function riffChunks(b: Uint8Array, from: number, to: number): Array<{ kind: string; payload: Uint8Array; raw: Uint8Array }> | null {
  const view = new DataView(b.buffer, b.byteOffset, b.byteLength);
  const out: Array<{ kind: string; payload: Uint8Array; raw: Uint8Array }> = [];
  let i = from;
  while (i < to) {
    if (i + 8 > to) return null;
    const kind = String.fromCharCode(b[i]!, b[i + 1]!, b[i + 2]!, b[i + 3]!);
    const len = view.getUint32(i + 4, true);
    const next = i + 8 + len + (len & 1);
    if (next > to) return null;
    out.push({ kind, payload: b.subarray(i + 8, i + 8 + len), raw: b.subarray(i, next) });
    i = next;
  }
  return out;
}

/**
 * Drops the EXIF, "XMP " and ICCP chunks (and any chunk the relay does not know), clears their
 * VP8X flags, keeps animation (ANIM, ANMF with only image data inside), and fixes the RIFF size.
 */
export function stripWebp(b: Uint8Array): Stripped | null {
  if (b.length < 12 || !ascii(b, 0, "RIFF") || !ascii(b, 8, "WEBP")) return null;
  const declared = new DataView(b.buffer, b.byteOffset, b.byteLength).getUint32(4, true);
  const end = 8 + declared;
  if (end > b.length || end < 12) return null;
  let removed = end < b.length;
  const chunks = riffChunks(b, 12, end);
  if (!chunks) return null;
  const out: Uint8Array[] = [];
  for (const c of chunks) {
    if (!WEBP_KEEP.has(c.kind)) {
      removed = true;
      continue;
    }
    if (c.kind === "VP8X") {
      if (c.payload.length < 1) return null;
      if (c.payload[0]! & VP8X_METADATA) {
        const p = c.payload.slice();
        p[0] = p[0]! & ~VP8X_METADATA;
        out.push(riffChunk("VP8X", p));
        removed = true;
      } else out.push(c.raw);
    } else if (c.kind === "ANMF") {
      if (c.payload.length < 16) return null;
      const inner = riffChunks(c.payload, 16, c.payload.length);
      if (!inner) return null;
      const keep = inner.filter((f) => FRAME_KEEP.has(f.kind));
      if (keep.length === inner.length) out.push(c.raw);
      else {
        removed = true;
        out.push(riffChunk("ANMF", concat([c.payload.subarray(0, 16), ...keep.map((f) => f.raw)])));
      }
    } else out.push(c.raw);
  }
  const body = concat(out);
  const head = new Uint8Array(12);
  head.set([0x52, 0x49, 0x46, 0x46], 0);
  new DataView(head.buffer).setUint32(4, 4 + body.length, true);
  head.set([0x57, 0x45, 0x42, 0x50], 8);
  return { bytes: concat([head, body]), removed };
}
