/**
 * The binary metadata stripper (src/strip.ts, docs/specs/web-chat-attachments.md §4.3 step 2) and
 * the display rules for sender-chosen fields (§3.3, §4.1).
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { jpegOrientation, stripJpeg, stripMetadata, stripPng, stripWebp } from "../src/strip.ts";
import { displayName, downloadName, extensionFor, mediaUrl, parseDim, previewBox, sameType } from "../src/attachments.ts";
import { browserMedia } from "../src/media-browser.ts";
import { Window as HappyWindow } from "happy-dom";
import { ADOBE, cameraJpeg, cleanJpeg, cleanPng, cleanWebp, editorPng, fillJpeg, GIF, includes, mp4, plainWebp, riff, taggedWebp, wchunk } from "./media-fixtures.ts";

test("JPEG: EXIF, XMP, ICC, IPTC, comments (also between scans), a JFXX header and bytes after EOI go; the scans stay byte for byte", () => {
  const out = stripJpeg(cameraJpeg())!;
  assert.ok(out.removed);
  assert.deepEqual(out.bytes, cleanJpeg());
  for (const s of ["Exif", "GPS", "xmpmeta", "ICC_PROFILE", "Photoshop", "phone", "JFXX", "trailing"]) assert.ok(!includes(out.bytes, s), s + " removed");
});

test("JPEG: a clean file comes back unchanged, Adobe and canonical JFIF headers kept", () => {
  for (const clean of [cleanJpeg(), cleanJpeg(ADOBE)]) {
    const out = stripJpeg(clean)!;
    assert.equal(out.removed, false);
    assert.deepEqual(out.bytes, clean);
  }
});

test("JPEG: 0xFF fill bytes before markers (and inside a scan) are followed, not mistaken for a marker", () => {
  const { input, expected } = fillJpeg();
  const out = stripJpeg(input)!;
  assert.ok(out, "the walk understands fill bytes");
  assert.ok(out.removed);
  assert.deepEqual(out.bytes, expected);
  assert.ok(!includes(out.bytes, "Exif"));
  assert.equal(jpegOrientation(input), 1);
});

test("JPEG orientation is found past fill bytes and length-less markers, so a sideways photo is still rotated", () => {
  const { input, expected } = fillJpeg(6);
  assert.equal(jpegOrientation(input), 6, "a fill byte before the EXIF APP1");
  assert.deepEqual(stripJpeg(input)!.bytes, expected);
  // A TEM (0xFF01) and a stray restart marker before the APP1: no length to read, skipped.
  const withTem = new Uint8Array([0xff, 0xd8, 0xff, 0x01, 0xff, 0xd3, ...input.subarray(2)]);
  assert.equal(jpegOrientation(withTem), 6);
});

test("JPEG orientation from EXIF, both byte orders; 1 without EXIF or an orientation", () => {
  assert.equal(jpegOrientation(cameraJpeg(6)), 6);
  assert.equal(jpegOrientation(cameraJpeg(8, false)), 8);
  assert.equal(jpegOrientation(cameraJpeg(1)), 1);
  assert.equal(jpegOrientation(cameraJpeg(null)), 1);
  assert.equal(jpegOrientation(cleanJpeg()), 1);
  assert.equal(jpegOrientation(cameraJpeg(9)), 1, "out of range");
});

test("PNG: iCCP, eXIf, tEXt/zTXt/iTXt, pHYs, tIME, private chunks and bytes after IEND go; tRNS, sRGB, gAMA and APNG frames stay", () => {
  const out = stripPng(editorPng())!;
  assert.ok(out.removed);
  assert.deepEqual(out.bytes, cleanPng());
  const again = stripPng(cleanPng())!;
  assert.equal(again.removed, false);
  assert.deepEqual(again.bytes, cleanPng());
});

test("WebP: ICCP, EXIF and XMP chunks and their VP8X flags go, animation stays, the RIFF size is fixed", () => {
  const out = stripWebp(taggedWebp())!;
  assert.ok(out.removed);
  assert.deepEqual(out.bytes, cleanWebp());
  const flags = out.bytes[20]!;
  assert.equal(flags & 0x2c, 0, "no ICC/EXIF/XMP flags");
  assert.equal(flags, 0x12, "alpha and animation kept");
  assert.equal(new DataView(out.bytes.buffer).getUint32(4, true), out.bytes.length - 8);
  for (const clean of [cleanWebp(), plainWebp()]) {
    const same = stripWebp(clean)!;
    assert.equal(same.removed, false);
    assert.deepEqual(same.bytes, clean);
  }
});

test("WebP: odd-length chunks keep their padding byte, dropped ones take theirs along, and the RIFF size is rewritten", () => {
  const vp8l = [0x2f, 3, 0, 2, 0]; // 5 bytes: padded to 6
  const input = riff([wchunk("VP8X", [0x08 | 0x10, 0, 0, 0, 3, 0, 0, 2, 0, 0]), wchunk("EXIF", [1, 2, 3]), wchunk("VP8L", vp8l)]);
  const out = stripWebp(input)!;
  assert.deepEqual(out.bytes, riff([wchunk("VP8X", [0x10, 0, 0, 0, 3, 0, 0, 2, 0, 0]), wchunk("VP8L", vp8l)]));
  const view = new DataView(out.bytes.buffer, out.bytes.byteOffset, out.bytes.byteLength);
  assert.equal(view.getUint32(4, true), out.bytes.length - 8, "RIFF size field (bytes 4-7)");
  assert.equal(out.bytes.length % 2, 0);
  // VP8L at 12 + 18 (VP8X chunk): length 5, then 5 bytes and one zero pad byte.
  assert.equal(new TextDecoder().decode(out.bytes.subarray(30, 34)), "VP8L");
  assert.equal(view.getUint32(34, true), 5);
  assert.equal(out.bytes.length, 30 + 8 + 6);
  assert.equal(out.bytes.at(-1), 0);
  // Inside an animation frame too: the stray odd chunk goes, the frame is re-padded.
  assert.deepEqual(stripWebp(taggedWebp())!.bytes, cleanWebp());
});

test("GIF is sent as it is; bytes the stripper cannot follow come back null (the relay decides)", () => {
  assert.deepEqual(stripMetadata(GIF, "image/gif"), { bytes: GIF, removed: false });
  assert.equal(stripJpeg(cleanJpeg().subarray(0, 40)), null, "cut short");
  assert.equal(stripPng(cleanPng().subarray(0, 30)), null);
  const bad = taggedWebp();
  bad[4] = 0xff;
  assert.equal(stripWebp(bad), null, "RIFF size past the end");
});

test("names: \\p{Cf} removed for display and saving; the extension from the MIME map, else plain data kept, else .bin", () => {
  assert.equal(displayName("cat\u202e\u200bgnp.exe"), "catgnp.exe");
  assert.equal(displayName("\u202e"), "file");
  assert.equal(displayName(null), "file");
  assert.equal(downloadName("photo.png", "application/pdf"), "photo.pdf");
  assert.equal(downloadName("IMG.JPEG", "image/jpeg"), "IMG.JPEG");
  assert.equal(downloadName("report", "application/vnd.openxmlformats-officedocument.wordprocessingml.document"), "report.docx");
  assert.equal(downloadName("book.zip", "application/epub+zip"), "book.epub");
  assert.equal(downloadName("data.csv", "text/csv"), "data.csv");
  assert.equal(downloadName("run.sh", "application/octet-stream"), "run.sh.bin");
  assert.equal(downloadName("page.html", "text/html"), "page.html.bin");
  assert.equal(downloadName("notes.md", "application/octet-stream"), "notes.md");
  assert.equal(downloadName("config.YAML", "application/octet-stream"), "config.YAML");
  assert.equal(downloadName("README", "application/octet-stream"), "README.bin");
  assert.equal(downloadName("evil\u202egpj.exe", "application/octet-stream"), "evilgpj.exe.bin");
  assert.equal(downloadName("../x.svg", "image/svg+xml"), ".._x.svg.bin");
  for (const [m, e] of [["application/zip", "zip"], ["application/vnd.oasis.opendocument.presentation", "odp"], ["application/json", "json"], ["text/plain", "txt"]]) {
    assert.equal(extensionFor(m!), e);
  }
  assert.equal(extensionFor("text/html"), null);
  assert.equal(extensionFor("constructor"), null);
});

test("dim is read strictly as two numbers; anything else gets the 4:3 box", () => {
  assert.deepEqual(parseDim("800x600"), { w: 800, h: 600 });
  assert.deepEqual(parseDim("99999x1"), { w: 99999, h: 1 });
  for (const bad of ["100000x1", "0x5", "800x600;background:url(x)", "800X600", " 800x600", "800x600\n", "8e2x600", null]) assert.equal(parseDim(bad), null, String(bad));
  assert.deepEqual(previewBox("800x600"), { w: 360, h: 270 });
  assert.deepEqual(previewBox("1x99999"), { w: 1, h: 360 });
  assert.deepEqual(previewBox("garbage"), { w: 320, h: 240 });
});

test("media URLs resolve against the relay's https origin, never the page's", () => {
  const relay = "wss://relay.maxplayer.ai";
  const x = "a".repeat(64);
  assert.equal(mediaUrl("/media/" + x + ".png", relay), "https://relay.maxplayer.ai/media/" + x + ".png");
  assert.equal(mediaUrl("https://relay.maxplayer.ai/media/" + x + ".png", relay), "https://relay.maxplayer.ai/media/" + x + ".png");
  assert.equal(mediaUrl("//evil.example/media/" + x + ".png", relay), null);
  assert.equal(mediaUrl("https://account.maxplayer.ai/media/" + x + ".png", relay), null);
  assert.equal(mediaUrl("/upload", relay), null);
});

test("a download's bytes must classify as the type m names", () => {
  assert.ok(sameType(cleanPng(), "image/png"));
  assert.ok(!sameType(cleanPng(), "image/jpeg"));
  assert.ok(!sameType(cleanPng(), "application/pdf"));
  assert.ok(sameType(new TextEncoder().encode("%PDF-1.7"), "application/pdf"));
  assert.ok(sameType(mp4(), "video/mp4"));
  assert.ok(!sameType(new TextEncoder().encode("%PDF-1.7"), "video/mp4"));
  assert.ok(!sameType(new Uint8Array([0x4d, 0x5a, 0, 0]), "application/octet-stream"), "an executable never matches");
  // Audio is classified in step 1, so a download re-sniff knows it.
  const id3 = new TextEncoder().encode("ID3      ");
  assert.ok(sameType(id3, "audio/mpeg"));
  assert.ok(!sameType(id3, "application/octet-stream"), "audio bytes under a file type do not match");
  assert.ok(!sameType(new TextEncoder().encode("%PDF-1.7"), "audio/mpeg"));
});

test("the browser's blurhash draws on a fixed 32x32 canvas and never throws on a bad hash", () => {
  const win = new HappyWindow();
  const media = browserMedia(win as unknown as Window & typeof globalThis);
  const canvas = win.document.createElement("canvas") as unknown as HTMLCanvasElement;
  for (const bad of ["", "x", "\u0000\u0000\u0000\u0000\u0000\u0000", "LEHV6nWB2yk8pyo0adR*.7kCMdnj".repeat(50)]) assert.equal(media.blurhash(canvas, bad), false);
  win.close();
});
