/**
 * Image fixtures for the metadata stripper (src/strip.ts) and the page tests: each comes as the
 * camera or an editor would write it (EXIF with GPS, XMP, ICC, comments, text chunks, trailing
 * bytes) and as the relay accepts it, built from the same parts so the expected output is exact.
 */
const enc = (s: string): number[] => [...new TextEncoder().encode(s)];
const u16be = (v: number) => [(v >> 8) & 255, v & 255];
const u16le = (v: number) => [v & 255, (v >> 8) & 255];
const u32be = (v: number) => [(v >>> 24) & 255, (v >>> 16) & 255, (v >>> 8) & 255, v & 255];
const u32le = (v: number) => [v & 255, (v >>> 8) & 255, (v >>> 16) & 255, (v >>> 24) & 255];

// ---------------------------------------------------------------- JPEG

export const jseg = (marker: number, payload: number[]): number[] => [0xff, marker, ...u16be(payload.length + 2), ...payload];

/** An APP1 EXIF block: IFD0 with the orientation, then a GPS position in the clear. */
export function exif(orientation: number | null, littleEndian = true): number[] {
  const u16 = littleEndian ? u16le : u16be;
  const u32 = littleEndian ? u32le : u32be;
  const entries = orientation === null ? [] : [...u16(0x0112), ...u16(3), ...u32(1), ...u16(orientation), 0, 0];
  return jseg(0xe1, [...enc("Exif\0\0"), ...enc(littleEndian ? "II" : "MM"), ...u16(42), ...u32(8), ...u16(orientation === null ? 0 : 1), ...entries, ...u32(0), ...enc("GPS 45.8150N 15.9819E")]);
}

export const JFIF = jseg(0xe0, [...enc("JFIF\0"), 1, 1, 0, 0, 1, 0, 1, 0, 0]);
export const ADOBE = jseg(0xee, [...enc("Adobe"), 0, 100, 0, 0, 0, 0, 1]);
const JFXX = jseg(0xe0, [...enc("JFXX\0"), 0x10, 1, 2, 3]);
const XMP = jseg(0xe1, [...enc("http://ns.adobe.com/xap/1.0/\0<x:xmpmeta><exif:GPSLatitude>45,48.9N</exif:GPSLatitude></x:xmpmeta>")]);
const ICC = jseg(0xe2, [...enc("ICC_PROFILE\0"), 1, 1, ...enc("Display P3 profile bytes")]);
const IPTC = jseg(0xed, [...enc("Photoshop 3.0\0"), ...enc("8BIM by-line: someone")]);
const COM = jseg(0xfe, enc("shot on a phone at home"));
const DQT = jseg(0xdb, [0, ...new Array<number>(64).fill(1)]);
const SOF2 = jseg(0xc2, [8, 0, 4, 0, 3, 1, 1, 0x11, 0]);
const DHT = jseg(0xc4, [0, ...new Array<number>(16).fill(0)]);
const SOS = jseg(0xda, [1, 1, 0, 0, 63, 0]);
/** Entropy-coded data with a stuffed 0xFF00, a restart marker and fill bytes, as real scans have. */
const SCAN1 = [0x12, 0xff, 0x00, 0x34, 0xff, 0xd0, 0x56, 0x78];
const SCAN2 = [0x9a, 0xff, 0x00, 0xbc, 0xff, 0xd1, 0xde];
const EOI = [0xff, 0xd9];

/** A progressive JPEG as the relay accepts it (two scans, tables between them). */
export function cleanJpeg(head: number[] = JFIF): Uint8Array {
  return new Uint8Array([0xff, 0xd8, ...head, DQT, SOF2, DHT, SOS, SCAN1, DHT, SOS, SCAN2, EOI].flat());
}

/** The same JPEG as a phone writes it: EXIF (orientation, GPS), XMP, ICC, IPTC, a comment, a JFXX thumbnail header, a second scan's comment, and bytes after EOI. */
export function cameraJpeg(orientation: number | null = 1, littleEndian = true): Uint8Array {
  return new Uint8Array([0xff, 0xd8, JFIF, exif(orientation, littleEndian), JFXX, XMP, ICC, IPTC, COM, DQT, SOF2, DHT, SOS, SCAN1, COM, DHT, SOS, SCAN2, EOI, enc("trailing data after EOI")].flat());
}

/**
 * A JPEG whose markers carry 0xFF fill bytes (ITU-T T.81 B.1.1.2), one inside a scan before a
 * restart marker, plus EXIF; and what the stripper makes of it (fills before markers collapsed,
 * the scan's bytes kept as they are).
 */
export function fillJpeg(orientation = 1): { input: Uint8Array; expected: Uint8Array } {
  const scan1 = [0x12, 0xff, 0x00, 0x34, 0xff, 0xff, 0xd0, 0x56, 0x78];
  // Fill bytes before JFIF, before the EXIF APP1 and before DQT.
  const input = [0xff, 0xd8, 0xff, ...JFIF, [0xff], exif(orientation), [0xff, 0xff], DQT, SOF2, DHT, SOS, scan1, [0xff], DHT, SOS, SCAN2, [0xff, 0xff], EOI].flat();
  const expected = [0xff, 0xd8, JFIF, DQT, SOF2, DHT, SOS, scan1, DHT, SOS, SCAN2, EOI].flat();
  return { input: new Uint8Array(input), expected: new Uint8Array(expected) };
}

// ---------------------------------------------------------------- PNG

export function pchunk(kind: string, data: number[]): number[] {
  // The CRC is not checked by the stripper or the relay's metadata walk; zeros keep the fixture readable.
  return [...u32be(data.length), ...enc(kind), ...data, 0, 0, 0, 0];
}

const PNG_SIG = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
const IHDR = pchunk("IHDR", [0, 0, 0, 4, 0, 0, 0, 3, 8, 6, 0, 0, 0]);
const PLTE = pchunk("PLTE", [0, 0, 0, 255, 255, 255]);
const TRNS = pchunk("tRNS", [0, 255]);
const SRGB = pchunk("sRGB", [0]);
const GAMA = pchunk("gAMA", u32be(45455));
const ACTL = pchunk("acTL", [...u32be(2), ...u32be(0)]);
const FCTL = pchunk("fcTL", new Array<number>(26).fill(0));
const IDAT = pchunk("IDAT", [1, 2, 3, 4, 5, 6]);
const FDAT = pchunk("fdAT", [...u32be(1), 7, 8, 9]);
const IEND = pchunk("IEND", []);

/** An animated PNG with transparency as the relay accepts it. */
export function cleanPng(): Uint8Array {
  return new Uint8Array([PNG_SIG, IHDR, SRGB, GAMA, PLTE, TRNS, ACTL, FCTL, IDAT, FCTL, FDAT, IEND].flat());
}

/** The same PNG from an editor: ICC profile, EXIF, three kinds of text, physical size, time, a private chunk, bytes after IEND. */
export function editorPng(): Uint8Array {
  return new Uint8Array([PNG_SIG, IHDR, pchunk("iCCP", [...enc("P3\0"), 0, 1, 2]), SRGB, GAMA, pchunk("eXIf", enc("MM\0*GPS")), PLTE, TRNS,
    pchunk("tEXt", enc("Author\0someone")), pchunk("zTXt", enc("Comment\0\0xx")), pchunk("iTXt", enc("XML:com.adobe.xmp\0\0\0\0\0<x/>")),
    pchunk("pHYs", [0, 0, 11, 19, 0, 0, 11, 19, 1]), pchunk("tIME", [7, 234, 12, 15, 10, 0, 0]), ACTL, FCTL, IDAT, pchunk("prVt", enc("private")),
    FCTL, FDAT, IEND, enc("after IEND")].flat());
}

// ---------------------------------------------------------------- WebP

export function wchunk(kind: string, data: number[]): number[] {
  return [...enc(kind), ...u32le(data.length), ...data, ...(data.length & 1 ? [0] : [])];
}

export function riff(chunks: number[][]): Uint8Array {
  const body = chunks.flat();
  return new Uint8Array([...enc("RIFF"), ...u32le(4 + body.length), ...enc("WEBP"), ...body]);
}

const vp8x = (flags: number) => wchunk("VP8X", [flags, 0, 0, 0, 3, 0, 0, 2, 0, 0]);
const ANIM = wchunk("ANIM", [255, 255, 255, 255, 0, 0]);
const VP8L = wchunk("VP8L", [0x2f, 3, 0, 2, 0]);
const frame = (inner: number[][]) => wchunk("ANMF", [...new Array<number>(16).fill(0), ...inner.flat()]);

/** An animated WebP with alpha as the relay accepts it (VP8X flags: alpha, animation). */
export function cleanWebp(): Uint8Array {
  return riff([vp8x(0x10 | 0x02), ANIM, frame([VP8L]), frame([VP8L])]);
}

/** The same WebP with an ICC profile, EXIF and XMP (and their VP8X flags), a stray chunk in a frame, and bytes past the RIFF size. */
export function taggedWebp(): Uint8Array {
  const r = riff([vp8x(0x20 | 0x10 | 0x08 | 0x04 | 0x02), wchunk("ICCP", enc("P3 profile")), ANIM, frame([VP8L, wchunk("XYZW", [1, 2, 3])]), frame([VP8L]),
    wchunk("EXIF", enc("MM\0*GPS 45.8150N")), wchunk("XMP ", enc("<x:xmpmeta/>"))]);
  return new Uint8Array([...r, ...enc("junk")]);
}

/** A single-frame lossless WebP without VP8X: nothing to strip. */
export function plainWebp(): Uint8Array {
  return riff([VP8L]);
}

// ---------------------------------------------------------------- others

export const GIF = new Uint8Array([...enc("GIF89a"), 1, 0, 1, 0, 0, 0, 0, 0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x4c, 0x01, 0, 0x3b]);

/** An mp4 header: ftyp isom, then a moov box (the classifier reads only the start). */
export function mp4(seed = 1): Uint8Array {
  return new Uint8Array([...u32be(24), ...enc("ftypisom"), 0, 0, 2, 0, ...enc("isommp41"), ...u32be(16), ...enc("moov"), seed, 2, 3, 4, 5, 6, 7, 8]);
}

export function includes(hay: Uint8Array, needle: string): boolean {
  return new TextDecoder("latin1").decode(hay).includes(needle);
}
