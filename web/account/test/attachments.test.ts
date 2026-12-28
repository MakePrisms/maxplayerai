/**
 * Attachments in the chat page end to end (docs/specs/web-chat-attachments.md §8): the real page on
 * happy-dom against the fake relay, its Blossom endpoints (FakeBlossom) and a fake MediaEnv.
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { IDBFactory } from "fake-indexeddb";
import { finalizeEvent, generateSecretKey, getPublicKey, type Event } from "nostr-tools/pure";
import { sha256 } from "@noble/hashes/sha2.js";
import { bytesToHex } from "@noble/hashes/utils.js";
import { ChatPage } from "../src/chat.ts";
import { IMAGE_MIMES } from "../src/attachments.ts";
import { KeyStore } from "../src/store.ts";
import { chatEnv, harness, submit, type Harness } from "./fakes.ts";
import { ADOBE, cameraJpeg, cleanJpeg, cleanPng, cleanWebp, includes, mp4, plainWebp, taggedWebp } from "./media-fixtures.ts";

const T = 1_796_900_000;
const TEAM = "aaaaaaaa-1111-4000-8000-000000000001";
const TEAM2 = "cccccccc-3333-4000-8000-000000000003";
const MEDIA = "https://relay.maxplayer.ai/media/";

function relayEvent(relaySk: Uint8Array, kind: number, tags: string[][], at = T): Event {
  return finalizeEvent({ kind, created_at: at, tags, content: "" }, relaySk);
}

/** A team: 39000 with the attachments setting (null: no tag, as a 39000 signed before the relay had it, which is the default), 39002 with roles. */
function team(relaySk: Uint8Array, channel: string, members: Array<[string, string]>, attachments: string[] | null, at = T): Event[] {
  const meta = [["d", channel], ["name", "Crew " + channel.slice(0, 2)], ["private"], ["closed"]];
  if (attachments) meta.push(["attachments", ...attachments]);
  return [
    relayEvent(relaySk, 9000, [["h", channel], ["p", members[0]![0]]], at),
    relayEvent(relaySk, 39000, meta, at),
    relayEvent(relaySk, 39002, [["d", channel], ...members.map(([pk, role]) => ["p", pk, "", role])], at),
  ];
}

function chunk(kind: string, data: number[]): number[] {
  const len = data.length;
  return [len >>> 24, (len >>> 16) & 255, (len >>> 8) & 255, len & 255, ...[...kind].map((c) => c.charCodeAt(0)), ...data, 0, 0, 0, 0];
}

/** A PNG with a physical-size chunk (pHYs), which the relay refuses, unless stripped. */
function png(seed = 1): Uint8Array {
  return new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a,
    ...chunk("IHDR", [0, 0, 0, 4, 0, 0, 0, 3, 8, 6, 0, 0, 0]),
    ...chunk("pHYs", [0, 0, 11, 19, 0, 0, 11, 19, 1]),
    ...chunk("IDAT", [seed, 2, 3, 4, 5, 6]),
    ...chunk("IEND", [])]);
}

/** The same PNG as the relay stores it (no pHYs). */
function stored(seed = 1): Uint8Array {
  const b = png(seed);
  const at = 8 + 25;
  return new Uint8Array([...b.subarray(0, at), ...b.subarray(at + 21)]);
}

const PDF = new TextEncoder().encode("%PDF-1.7\n1 0 obj << >> endobj\ntrailer\n%%EOF\n");

const hex = (b: Uint8Array) => bytesToHex(sha256(b));

function imeta(x: string, m: string, size: number, ext: string, ...extra: string[]): string[] {
  return ["imeta", "url " + MEDIA + x + "." + ext, "m " + m, "x " + x, "size " + size, ...extra];
}

function fileMsg(sk: Uint8Array, channel: string, text: string, tags: string[][], at: number): Event {
  return finalizeEvent({ kind: 9, created_at: at, tags: [["h", channel], ...tags], content: text }, sk);
}

interface Opts {
  role?: string;
  attachments?: string[] | null;
  extension?: boolean;
  /** The preview cache's budget, small to see eviction. */
  previewBytes?: number;
  /** The large-download threshold, small to see the one-at-a-time rule. */
  largeDownloadBytes?: number;
  before?: (w: { h: Harness; alice: Uint8Array; me: string; relaySk: Uint8Array }) => void;
}

async function open(opts: Opts = {}) {
  const sk = generateSecretKey();
  const me = getPublicKey(sk);
  const idb = new IDBFactory();
  const nostr = opts.extension ? { getPublicKey: async () => me, signEvent: async (t: any) => finalizeEvent(t, sk) } : undefined;
  await new KeyStore(idb).save(opts.extension ? { type: "extension", pubkey: me } : { type: "local", secretKey: sk, savedAt: 1 });
  const h = harness({ idb, url: "https://app.maxplayer.ai/chat#" + TEAM, nostr: () => nostr });
  const relaySk = generateSecretKey();
  h.service.relaySelf = getPublicKey(relaySk);
  h.relay.members.add(me);
  const alice = generateSecretKey();
  h.relay.members.add(getPublicKey(alice));
  const members: Array<[string, string]> = [[me, opts.role ?? "member"], [getPublicKey(alice), "owner"]];
  h.relay.events.push(...team(relaySk, TEAM, members, opts.attachments === undefined ? ["image", "video", "file"] : opts.attachments));
  h.relay.events.push(...team(relaySk, TEAM2, members, ["image", "video", "file"]));
  opts.before?.({ h, alice, me, relaySk });
  const env = chatEnv(h);
  if (opts.previewBytes) env.previewBytes = opts.previewBytes;
  if (opts.largeDownloadBytes) env.largeDownloadBytes = opts.largeDownloadBytes;
  const page = new ChatPage(env);
  void page.start();
  await h.until(() => !!h.root.querySelector("#compose"), "the room");
  return { h, page, me, sk, alice, relaySk, members };
}

/** Paste files into the message box, as a person pasting a screenshot. */
function paste(h: Harness, files: File[]): void {
  const W = h.window as any;
  const ev = new W.Event("paste", { bubbles: true, cancelable: true });
  Object.defineProperty(ev, "clipboardData", { value: { files } });
  h.q("#compose").dispatchEvent(ev);
}

/** Drop files on the open team. */
function drop(h: Harness, files: File[]): void {
  const W = h.window as any;
  for (const type of ["dragover", "drop"]) {
    const ev = new W.Event(type, { bubbles: true, cancelable: true });
    Object.defineProperty(ev, "dataTransfer", { value: { types: ["Files"], files } });
    h.q(".room").dispatchEvent(ev);
  }
}

const ready = (h: Harness, n: number) => h.qa(".chip").length === n && !h.qa(".chip.busy").length;
const kind9 = (h: Harness) => h.relay.received.filter((e) => e.kind === 9);
const tick = () => new Promise((r) => setTimeout(r, 40));

/** Every <img> on a blob: URL shows a blob of one of the four image types (§2.2). */
function imagesAreImages(h: Harness): void {
  for (const img of h.qa("img")) {
    const src = img.getAttribute("src") ?? "";
    assert.ok(src.startsWith("blob:"), "only blob: images: " + src);
    const blob = h.media.urls.get(src);
    assert.ok(blob && IMAGE_MIMES.includes(blob.type), "an <img> shows only a checked image type, not " + blob?.type);
  }
}

test("a type the team has off: the chip turns red, nothing is uploaded and nothing is posted (member)", async () => {
  const { h, page } = await open({ attachments: [] });
  try {
    paste(h, [new File([png() as BlobPart], "cat.png", { type: "image/png" })]);
    await h.until(() => h.text().includes("Images are turned off in this team."), "red chip");
    assert.ok(h.q(".chip.bad"));
    assert.match(h.text(), /Ask a team owner to turn them on\./);
    assert.throws(() => h.button("Turn on"), "a member gets no Turn on");
    (h.q("#compose") as HTMLTextAreaElement).value = "look";
    submit(h.q("form.send"));
    await tick();
    assert.equal(h.blossom.uploads.length, 0, "nothing uploaded");
    assert.equal(kind9(h).length, 0, "nothing posted");
    assert.match(h.q(".composer .error").textContent ?? "", /turned off/);
  } finally {
    page.stop();
  }
});

test("a 39000 without the attachments tag is the default: images, videos and files are allowed and the setting shows them ticked", async () => {
  const { h, page } = await open({ role: "admin", attachments: null });
  try {
    paste(h, [new File([png() as BlobPart], "cat.png", { type: "image/png" })]);
    drop(h, [new File([PDF as BlobPart], "report.pdf", { type: "application/pdf" })]);
    await h.until(() => ready(h, 2), "two chips checked");
    assert.equal(h.qa(".chip.bad").length, 0, "no red chip");
    assert.doesNotMatch(h.text(), /turned off in this team/);
    submit(h.q("form.send"));
    await h.until(() => h.relay.published.some((e) => e.kind === 9), "posted");
    assert.equal(h.blossom.uploads.length, 2, "both uploaded");
    if (!h.qa("#more-panel").length) h.button("More options").click();
    h.button("Files").click();
    const boxes = h.qa("#files-panel input[type=checkbox]") as HTMLInputElement[];
    assert.deepEqual(boxes.map((b) => b.checked), [true, true, true], "the default: image, video and file");
  } finally {
    page.stop();
  }
});

test("upload: stripped image and a PDF, progress on the chip, then one kind 9 with an imeta per file and no text", async () => {
  const { h, page } = await open();
  try {
    h.blossom.holdUploads = true;
    paste(h, [new File([png() as BlobPart], "cat.png", { type: "image/png" })]);
    drop(h, [new File([PDF as BlobPart], "report.pdf", { type: "application/pdf" })]);
    await h.until(() => ready(h, 2), "two chips checked");
    assert.match(h.text(), /location and camera data removed/);
    assert.deepEqual(h.media.rotated, [], "a PNG is rewritten, never redrawn");
    const box = h.q<HTMLTextAreaElement>("#compose");
    box.value = "   ";
    box.dispatchEvent(new h.window.Event("input") as unknown as globalThis.Event);
    const draft = Array.from({ length: h.env.session.length }, (_, i) => h.env.session.key(i))
      .find(key => key?.startsWith("maxplayer-draft:"));
    assert.ok(draft);
    submit(h.q("form.send"));
    await h.until(() => h.qa("progress.chip-progress").length === 1, "progress");
    // The fake relay reports half the bytes, then holds the upload.
    await h.until(() => Number(h.q("progress.chip-progress").getAttribute("value")) > 40, "part way");
    assert.ok(Number(h.q("progress.chip-progress").getAttribute("value")) < 100);
    assert.equal(h.q<HTMLButtonElement>("#send-button").textContent, "Uploading…");
    assert.ok(h.q<HTMLButtonElement>("#send-button").disabled);
    assert.equal(kind9(h).length, 0, "nothing posted while uploading");
    h.blossom.holdUploads = false;
    h.blossom.releaseUploads();
    await h.until(() => h.relay.published.some((e) => e.kind === 9), "posted");
    const ev = h.relay.published.find((e) => e.kind === 9)!;
    assert.equal(ev.content, "", "text is optional with files");
    assert.equal(h.env.session.getItem(draft), null);
    assert.deepEqual(ev.tags[0], ["h", TEAM]);
    const [img, pdf] = h.blossom.uploads;
    assert.ok(!new TextDecoder().decode(img!.bytes).includes("pHYs"), "the relay gets the image without its metadata chunk");
    assert.equal(img!.contentType, "image/png", "Content-Type is the sniffed MIME");
    assert.equal(pdf!.contentType, "application/octet-stream", "never the browser's guess from the name");
    assert.deepEqual(ev.tags.slice(1), [
      ["imeta", "url " + MEDIA + img!.x + ".png", "m image/png", "x " + img!.x, "size " + img!.bytes.length, "dim 4x3", "blurhash LEHV6nWB2yk8pyo0adR*.7kCMdnj", "filename cat.png"],
      ["imeta", "url " + MEDIA + pdf!.x + ".pdf", "m application/pdf", "x " + pdf!.x, "size " + PDF.length, "filename report.pdf"],
    ]);
    await h.until(() => !h.qa(".chip").length, "chips cleared");
    // The sent image comes back as a preview, the PDF as a download row.
    await h.until(() => h.qa(".files img.preview").length === 1, "preview");
    assert.equal(h.qa(".files .file-row").length, 1);
    assert.match(h.text(), /Files come from team members\. Open only what you expect\./);
    imagesAreImages(h);
  } finally {
    page.stop();
  }
});

test("a refused upload turns its chip red with the relay's reason; nothing is posted until Send works", async () => {
  const { h, page } = await open();
  try {
    h.blossom.refuseUpload = () => ({ status: 413, body: JSON.stringify({ error: "file too large for this relay" }) });
    paste(h, [new File([PDF as BlobPart], "report.pdf"), new File([png() as BlobPart], "cat.png")]);
    await h.until(() => ready(h, 2), "chips");
    (h.q("#compose") as HTMLTextAreaElement).value = "the report";
    submit(h.q("form.send"));
    await h.until(() => h.qa(".chip.bad").length === 2, "red chips");
    assert.match(h.text(), /The relay refused it: HTTP 413: file too large for this relay/);
    assert.equal(kind9(h).length, 0);
    assert.equal((h.q("#compose") as HTMLTextAreaElement).value, "the report", "the text waits with the files");
    // A network failure (an old relay without the CORS change) says so.
    h.blossom.refuseUpload = () => "network";
    submit(h.q("form.send"));
    await h.until(() => h.text().includes("Could not upload (the relay may need an update)."), "network");
    h.blossom.refuseUpload = null;
    submit(h.q("form.send"));
    await h.until(() => h.relay.published.some((e) => e.kind === 9), "posted on the next Send");
    const ev = h.relay.published.find((e) => e.kind === 9)!;
    assert.equal(ev.content, "the report");
    assert.equal(ev.tags.filter((t) => t[0] === "imeta").length, 2);
    assert.equal((h.q("#compose") as HTMLTextAreaElement).value, "");
  } finally {
    page.stop();
  }
});

test("a pending image uses the timestamp slot instead of adding a line below the preview", async () => {
  const { h, page } = await open();
  try {
    // Inspect the pending row before the relay echoes the message or acknowledges it.
    const pending: { row?: Element } = {};
    h.relay.refuse = (e) => {
      if (e.kind === 9) pending.row = h.q(".msg.pending");
      return null;
    };
    paste(h, [new File([png() as BlobPart], "cat.png", { type: "image/png" })]);
    await h.until(() => ready(h, 1), "image ready");
    submit(h.q("form.send"));
    await h.until(() => !!h.root.querySelector(".msg:not(.pending) .image-frame"), "image confirmed");
    const { row } = pending;
    assert.ok(row);
    assert.ok(row.querySelector(".image-frame"));
    assert.equal(row.querySelector(".meta [role=status] span")?.textContent, "Sending…");
    assert.equal(row.querySelector(".meta time")?.textContent, h.q(".msg .meta time").textContent);
    assert.equal(row.querySelector(":scope > .status"), null);
    assert.ok(!h.text().includes("Sending…"));
  } finally {
    page.stop();
  }
});

test("a refused message with files shows the reason and Retry, which posts the same files again", async () => {
  const { h, page } = await open();
  try {
    h.relay.refuse = (e) => (e.kind === 9 ? "rate-limited: slow down" : null);
    paste(h, [new File([PDF as BlobPart], "report.pdf")]);
    await h.until(() => ready(h, 1), "chip");
    submit(h.q("form.send"));
    await h.until(() => /Not sent: rate-limited: slow down/.test(h.text()), "refused");
    const first = kind9(h)[0]!;
    h.relay.refuse = null;
    h.env.now = ((n) => () => n + 5000)(h.env.now());
    h.button("Retry").click();
    await h.until(() => h.relay.published.some((e) => e.kind === 9), "stored");
    const again = h.relay.published.find((e) => e.kind === 9)!;
    assert.notEqual(again.id, first.id);
    assert.deepEqual(again.tags, first.tags, "the same imeta");
    assert.equal(h.blossom.uploads.length, 1, "the file was uploaded once");
  } finally {
    page.stop();
  }
});

test("owner: Turn on opens the setting with the type ticked; saving turns the chip back and the files go out", async () => {
  const { h, page } = await open({
    role: "owner", attachments: [],
    before: ({ h, relaySk }) => {
      h.relay.refuse = (e) => {
        if (e.kind === 9002) h.relay.inject(relayEvent(relaySk, 39000, [["d", TEAM], ["name", "Crew aa"], ["private"], ["closed"], ["attachments", ...e.tags[1]!.slice(1)]], T + 10));
        return null;
      };
    },
  });
  try {
    paste(h, [new File([png() as BlobPart], "cat.png")]);
    await h.until(() => h.text().includes("Images are turned off in this team."), "red chip");
    h.button("Turn on").click();
    await h.until(() => !!h.root.querySelector("#files-panel"), "setting");
    const boxes = h.qa("#files-panel input[type=checkbox]") as HTMLInputElement[];
    assert.deepEqual(boxes.map((b) => [b.value, b.checked, b.disabled]), [["image", true, false], ["video", false, false], ["file", false, false]]);
    submit(h.q("#files-panel form"));
    await h.until(() => h.relay.published.some((e) => e.kind === 9002), "9002");
    assert.deepEqual(h.relay.published.find((e) => e.kind === 9002)!.tags, [["h", TEAM], ["attachments", "image"]]);
    await h.until(() => !h.qa(".chip.bad").length, "chip no longer red");
    submit(h.q("form.send"));
    await h.until(() => h.relay.published.some((e) => e.kind === 9), "posted");
  } finally {
    page.stop();
  }
});

test("Files keeps keyboard focus across background updates, even when controls change", async () => {
  const { h, page } = await open({ role: "admin", attachments: [] });
  try {
    h.button("More options").click();
    h.button("Files").click();
    assert.equal(h.q("#files-panel").getAttribute("aria-labelledby"), "files-title");
    assert.equal(h.q("#files-title").textContent, "Files");
    const box = h.q<HTMLInputElement>("#files-panel input");
    box.checked = true;
    for (const control of [box, h.button("Save")]) {
      control.focus();
      page["renderHeaderQuietly"]();
      assert.equal(h.window.document.activeElement, control as never);
      assert.ok(box.checked);
    }
    // A role change rebuilds the form and takes away Save.
    page["teams"].find(t => t.channel === TEAM)!.members = [];
    page["renderHeaderQuietly"]();
    assert.equal(h.window.document.activeElement?.id, "files-panel");
    h.button("Close files").click();
    assert.equal(h.window.document.activeElement?.id, "more-toggle");
    assert.equal(h.qa("#files-panel").length, 0);
  } finally { page.stop(); }
});

test("the setting: an owner can save it, a refused 9002 shows the relay's reason; a member sees it read-only", async () => {
  {
    const { h, page } = await open({ role: "admin", attachments: [] });
    try {
      if (!h.qa("#more-panel").length) h.button("More options").click();
      h.button("Files").click();
      const boxes = h.qa("#files-panel input[type=checkbox]") as HTMLInputElement[];
      assert.deepEqual(boxes.map((b) => b.checked), [false, false, false], "nothing allowed yet");
      assert.ok(boxes.every((b) => !b.disabled));
      boxes[0]!.checked = true;
      boxes[2]!.checked = true;
      h.relay.refuse = (e) => (e.kind === 9002 ? "restricted: only team owners and admins can change attachments \u202e" : null);
      submit(h.q("#files-panel form"));
      await h.until(() => /The relay refused the change: restricted: only team owners/.test(h.text()), "refusal");
      assert.match(h.text(), /\\u\{202e\}/, "shown escaped");
      const sent = h.relay.received.find((e) => e.kind === 9002)!;
      assert.deepEqual(sent.tags, [["h", TEAM], ["attachments", "image", "file"]]);
    } finally {
      page.stop();
    }
  }
  {
    const { h, page } = await open({ role: "member", attachments: ["image"] });
    try {
      if (!h.qa("#more-panel").length) h.button("More options").click();
      h.button("Files").click();
      const boxes = h.qa("#files-panel input[type=checkbox]") as HTMLInputElement[];
      assert.deepEqual(boxes.map((b) => [b.checked, b.disabled]), [[true, true], [false, true], [false, true]]);
      assert.match(h.text(), /Only a team owner or admin can change this\./);
      assert.throws(() => h.button("Save"));
    } finally {
      page.stop();
    }
  }
});

test("reading: a checked image is shown from a blob: URL with its exact type; the lightbox downloads it as octet-stream", async () => {
  let x = "";
  const { h, page } = await open({
    before: ({ h, alice }) => {
      x = h.blossom.put(stored(), "image/png");
      h.relay.events.push(fileMsg(alice, TEAM, "a cat", [imeta(x, "image/png", stored().length, "png", "dim 800x600", "blurhash LEHV6nWB2yk8pyo0adR*.7kCMdnj", "filename cat \u202e.png")], T - 10));
    },
  });
  try {
    await h.until(() => h.qa(".files img.preview").length === 1, "preview");
    const img = h.q(".files img.preview");
    assert.equal(h.media.urls.get(img.getAttribute("src")!)!.type, "image/png");
    assert.ok(h.media.blurs.length >= 1 && h.media.blurs.every((b) => b === "LEHV6nWB2yk8pyo0adR*.7kCMdnj"), "the blurhash placeholder");
    const frame = h.q<HTMLElement>(".image-frame");
    assert.equal(frame.style.width, "360px", "capped at 360 px, aspect kept");
    assert.equal(frame.style.height, "270px");
    assert.equal(h.q(".files .file-name").textContent, "cat .png", "the sender's bidi override removed");
    assert.equal(h.q(".files .file-name").getAttribute("title")!.startsWith("Name chosen by the sender"), true);
    h.q<HTMLButtonElement>(".image-open").click();
    const box = h.q("dialog.lightbox");
    assert.match(box.textContent!, /Files come from team members/);
    (box.querySelector("button.primary") as HTMLButtonElement).click();
    await h.until(() => h.media.saved.length === 1, "saved");
    assert.equal(h.media.saved[0]!.blob.type, "application/octet-stream");
    assert.equal(h.media.saved[0]!.name, "cat .png");
    imagesAreImages(h);
  } finally {
    page.stop();
  }
});

test("a hash mismatch on download shows the error and no image; a non-image under an image type never reaches an <img>", async () => {
  let x1 = "", x2 = "";
  const { h, page } = await open({
    before: ({ h, alice }) => {
      x1 = h.blossom.put(stored(1), "image/png");
      const other = stored(1);
      other[other.length - 20] = other[other.length - 20]! ^ 0xff;
      h.blossom.tamper.set(x1, other);
      // Bytes that hash right but are a PDF, under m image/png.
      x2 = h.blossom.put(PDF, "image/png");
      h.relay.events.push(fileMsg(alice, TEAM, "tampered", [imeta(x1, "image/png", stored(1).length, "png")], T - 20));
      h.relay.events.push(fileMsg(alice, TEAM, "not a picture", [imeta(x2, "image/png", PDF.length, "png")], T - 10));
    },
  });
  try {
    await h.until(() => h.qa(".image-status.error").length === 2, "both refused");
    const why = h.qa(".image-status.error").map((s) => s.textContent!);
    assert.ok(why.some((t) => /This file does not match the message\./.test(t)), "hash mismatch");
    assert.ok(why.some((t) => /This file is not what the message says\./.test(t)), "a PDF under image/png");
    assert.equal(h.qa(".files img").length, 0, "no image");
    assert.ok([...h.media.urls.values()].every((b) => IMAGE_MIMES.includes(b.type)), "no blob: URL for bytes that did not check out");
    assert.deepEqual(h.blossom.gets.sort(), [MEDIA + x1 + ".png", MEDIA + x2 + ".png"].sort());
  } finally {
    page.stop();
  }
});

test("an imeta with a foreign URL is invalid and makes no request; a type the team has off is a row, never fetched", async () => {
  const x = hex(PDF);
  const { h, page } = await open({
    attachments: ["image"],
    before: ({ h, alice }) => {
      h.relay.events.push(fileMsg(alice, TEAM, "elsewhere", [["imeta", "url https://evil.example/media/" + x + ".png", "m image/png", "x " + x, "size 10"]], T - 30));
      h.relay.events.push(fileMsg(alice, TEAM, "off", [imeta(x, "application/pdf", PDF.length, "pdf"), imeta(x, "video/mp4", 100, "mp4")], T - 20));
    },
  });
  try {
    await h.until(() => h.text().includes("[attachment, invalid]"), "invalid row");
    assert.match(h.text(), /\[file, turned off in this team\]/);
    assert.match(h.text(), /\[video, turned off in this team\]/);
    await tick();
    assert.deepEqual(h.blossom.gets, []);
    assert.ok(!h.fetched.some((u) => u.includes("evil.example")));
    assert.equal(h.qa(".files button").length, 0, "no Download for a turned-off type");
  } finally {
    page.stop();
  }
});

test("a file row downloads as octet-stream under the name with the extension of the relay's type", async () => {
  let x = "";
  const { h, page } = await open({
    before: ({ h, alice }) => {
      x = h.blossom.put(PDF, "application/pdf");
      h.relay.events.push(fileMsg(alice, TEAM, "", [imeta(x, "application/pdf", PDF.length, "pdf", "filename ../photo.png")], T - 10));
    },
  });
  try {
    await h.until(() => h.qa(".file-row").length === 1, "row");
    assert.match(h.q(".file-row").textContent!, /PDF/);
    assert.equal(h.blossom.gets.length, 0, "a file is fetched only when asked for");
    h.button("Download").click();
    await h.until(() => h.media.saved.length === 1, "saved");
    assert.equal(h.media.saved[0]!.name, ".._photo.pdf");
    assert.equal(h.media.saved[0]!.blob.type, "application/octet-stream");
    assert.equal(new Uint8Array(await h.media.saved[0]!.blob.arrayBuffer()).length, PDF.length);
    assert.equal(h.qa("img").length, 0, "a PDF is never put in an <img>");
  } finally {
    page.stop();
  }
});

test("extension users get Show image and nothing loads until they ask; big images wait for everyone", async () => {
  let x = "";
  const big = 23 * 1024 * 1024;
  const { h, page } = await open({
    extension: true,
    before: ({ h, alice }) => {
      x = h.blossom.put(stored(), "image/png");
      h.relay.events.push(fileMsg(alice, TEAM, "small", [imeta(x, "image/png", stored().length, "png")], T - 10));
    },
  });
  try {
    await h.until(() => h.qa(".files .show").length === 1, "Show image");
    assert.equal(h.q(".files .show").textContent, "Show image");
    await tick();
    assert.deepEqual(h.blossom.gets, [], "no signature asked, no download");
    h.q<HTMLButtonElement>(".files .show").click();
    await h.until(() => h.qa(".files img.preview").length === 1, "shown after the click");
    imagesAreImages(h);
  } finally {
    page.stop();
  }
  const local = await open({
    before: ({ h, alice }) => {
      const y = hex(stored(2));
      h.relay.events.push(fileMsg(alice, TEAM, "big", [imeta(y, "image/png", big, "png")], T - 10));
    },
  });
  try {
    await local.h.until(() => local.h.qa(".files .show").length === 1, "Show image (23.0 MB)");
    assert.equal(local.h.q(".files .show").textContent, "Show image (23.0 MB)");
    await tick();
    assert.deepEqual(local.h.blossom.gets, []);
  } finally {
    local.page.stop();
  }
});

test("previews: at most three downloads at a time, and switching teams revokes every preview URL", async () => {
  const xs: string[] = [];
  const { h, page } = await open({
    before: ({ h, alice }) => {
      for (let i = 1; i <= 5; i++) {
        const x = h.blossom.put(stored(i), "image/png");
        xs.push(x);
        h.relay.events.push(fileMsg(alice, TEAM, "pic " + i, [imeta(x, "image/png", stored(i).length, "png")], T - 50 + i));
      }
      h.blossom.holdGets = true;
    },
  });
  try {
    await h.until(() => h.blossom.activeGets === 3, "three downloads");
    await tick();
    assert.equal(h.blossom.maxActiveGets, 3);
    h.blossom.holdGets = false;
    h.blossom.releaseGets();
    await h.until(() => h.qa(".files img.preview").length === 5, "all five");
    assert.equal(h.blossom.maxActiveGets, 3, "never more than three at once");
    const shown = h.qa(".files img.preview").map((i) => i.getAttribute("src")!);
    page.open(TEAM2);
    for (const u of shown) assert.ok(h.media.revoked.includes(u), "revoked on team switch: " + u);
    imagesAreImages(h);
  } finally {
    page.stop();
  }
});

test("chips: four files at most, a refused kind and an executable are red before any upload", async () => {
  const { h, page } = await open();
  try {
    const mz = new Uint8Array(64);
    mz.set([0x4d, 0x5a]);
    const heic = new Uint8Array([0, 0, 0, 24, ...new TextEncoder().encode("ftypheic"), 0, 0, 0, 0, ...new TextEncoder().encode("mif1heic"), ...new Uint8Array(32)]);
    paste(h, [new File([mz as BlobPart], "setup.exe"), new File([heic as BlobPart], "IMG_0001.HEIC"), new File([PDF as BlobPart], "a.pdf"), new File([PDF as BlobPart], "b.pdf"), new File([PDF as BlobPart], "c.pdf")]);
    await h.until(() => ready(h, 4), "four chips");
    assert.match(h.text(), /Up to 4 files per message\./);
    assert.equal(h.qa(".chip.bad").length, 2);
    assert.equal((h.text().match(/This kind of file is not accepted\./g) ?? []).length, 2);
    submit(h.q("form.send"));
    await tick();
    assert.equal(h.blossom.uploads.length, 0);
    h.q<HTMLButtonElement>('.chip-remove[aria-label="Remove setup.exe"]').click();
    h.q<HTMLButtonElement>('.chip-remove[aria-label="Remove IMG_0001.HEIC"]').click();
    submit(h.q("form.send"));
    await h.until(() => h.relay.published.some((e) => e.kind === 9), "posted");
    assert.equal(h.blossom.uploads.length, 1, "the same PDF twice is one blob");
    assert.equal(h.relay.published.find((e) => e.kind === 9)!.tags.filter((t) => t[0] === "imeta").length, 2);
  } finally {
    page.stop();
  }
});

test("new team: text only until the owner saves permissions under More → Files", async () => {
  const { h, page, me } = await open({
    before: ({ h, me, relaySk }) => {
      h.relay.refuse = (e) => {
        const id = e.tags[0]![1]!;
        if (e.kind === 9007) {
          h.relay.inject(relayEvent(relaySk, 39000, [["d", id], ["name", e.tags[1]![1]!], ["private"], ["attachments"]]));
          h.relay.inject(relayEvent(relaySk, 39002, [["d", id], ["p", me, "", "owner"]]));
        }
        return null;
      };
    },
  });
  try {
    await h.until(() => !!h.qa(".team-plus:not([disabled])").length, "plus enabled");
    h.q(".team-plus").click();
    assert.equal(h.qa("dialog fieldset, dialog input[type=checkbox]").length, 0);
    h.q<HTMLInputElement>("#team-name").value = "Photos";
    submit(h.q("dialog form"));
    await h.until(() => h.qa(".room-title h2").some(el => el.textContent === "Photos"), "new room");
    assert.equal(h.relay.published.some(e => e.kind === 9002), false);
    assert.equal(h.qa(".attachments-setting").length, 0);
    h.button("More options").click();
    h.button("Files").click();
    const boxes = h.qa("#files-panel input[type=checkbox]") as HTMLInputElement[];
    assert.deepEqual(boxes.map(b => [b.value, b.checked]), [["image", false], ["video", false], ["file", false]]);
    boxes[0]!.checked = true;
    submit(h.q("#files-panel form"));
    await h.until(() => h.relay.published.some((e) => e.kind === 9002), "9002");
    const create = h.relay.published.find((e) => e.kind === 9007)!;
    const setting = h.relay.published.find((e) => e.kind === 9002)!;
    assert.ok(h.relay.published.indexOf(create) < h.relay.published.indexOf(setting));
    assert.deepEqual(setting.tags, [["h", create.tags[0]![1]!], ["attachments", "image"]]);
    assert.equal(setting.pubkey, me);
  } finally {
    page.stop();
  }
});

// ---------------------------------------------------------------- spec review r1: strip, names, ceiling, redirects

test("a sideways phone photo is redrawn under 16 MP and stripped; an upright one is only stripped; types and names stay", async () => {
  const { h, page } = await open();
  try {
    // What the canvas gives back: a new JPEG (an Adobe header here), which is stripped too.
    h.media.rotateTo = new Uint8Array([0xff, 0xd8, ...ADOBE, ...cameraJpeg(1).subarray(2)]);
    paste(h, [new File([cameraJpeg(6) as BlobPart], "IMG_0001.jpg"), new File([cameraJpeg(1) as BlobPart], "IMG_0002.jpg")]);
    await h.until(() => ready(h, 2), "chips");
    assert.deepEqual(h.media.rotated, [16_000_000], "only the sideways one is redrawn, capped at 16 MP");
    assert.equal((h.text().match(/location and camera data removed/g) ?? []).length, 2);
    submit(h.q("form.send"));
    await h.until(() => h.relay.published.some((e) => e.kind === 9), "posted");
    assert.equal(h.blossom.uploads.length, 2);
    for (const u of h.blossom.uploads) {
      assert.equal(u.type, "image/jpeg");
      assert.equal(u.contentType, "image/jpeg");
      for (const s of ["Exif", "GPS", "xmpmeta", "ICC_PROFILE", "trailing"]) assert.ok(!includes(u.bytes, s), s + " gone");
    }
    assert.deepEqual(h.blossom.uploads[0]!.bytes, new Uint8Array([0xff, 0xd8, ...ADOBE, ...cleanJpeg().subarray(2)]), "the redrawn one, stripped");
    assert.deepEqual(h.blossom.uploads[1]!.bytes, cleanJpeg(), "the upright one is the camera's scans, untouched");
    const names = h.relay.published.find((e) => e.kind === 9)!.tags.filter((t) => t[0] === "imeta").map((t) => t.find((f) => f.startsWith("filename "))!);
    assert.deepEqual(names, ["filename IMG_0001.jpg", "filename IMG_0002.jpg"]);
  } finally {
    page.stop();
  }
});

test("a photo the canvas cannot redraw: This photo could not be prepared, and nothing is uploaded", async () => {
  const { h, page } = await open();
  try {
    h.media.cannotRotate = true;
    paste(h, [new File([cameraJpeg(6) as BlobPart], "IMG_0003.jpg")]);
    await h.until(() => h.text().includes("This photo could not be prepared."), "refused");
    assert.ok(h.q(".chip.bad"));
    submit(h.q("form.send"));
    await tick();
    assert.equal(h.blossom.uploads.length, 0);
    assert.equal(kind9(h).length, 0);
  } finally {
    page.stop();
  }
});

test("an animated WebP keeps its frames and loses its ICC profile, EXIF and XMP, without a canvas", async () => {
  const { h, page } = await open();
  try {
    paste(h, [new File([taggedWebp() as BlobPart], "loop.webp")]);
    await h.until(() => ready(h, 1), "chip");
    submit(h.q("form.send"));
    await h.until(() => h.relay.published.some((e) => e.kind === 9), "posted");
    assert.deepEqual(h.media.rotated, []);
    const [u] = h.blossom.uploads;
    assert.equal(u!.contentType, "image/webp");
    assert.deepEqual(u!.bytes, cleanWebp());
    assert.ok(h.relay.published.find((e) => e.kind === 9)!.tags[1]![1]!.endsWith(".webp"));
  } finally {
    page.stop();
  }
});

test("an upload answered from another address (XHR followed a redirect) is not used and nothing is posted", async () => {
  const { h, page } = await open();
  try {
    h.blossom.redirectUploadTo = "https://evil.example/upload";
    paste(h, [new File([PDF as BlobPart], "report.pdf")]);
    await h.until(() => ready(h, 1), "chip");
    submit(h.q("form.send"));
    await h.until(() => h.text().includes("The upload was answered from another address, so it was not used."), "refused");
    assert.equal(kind9(h).length, 0);
    h.blossom.redirectUploadTo = null;
    submit(h.q("form.send"));
    await h.until(() => h.relay.published.some((e) => e.kind === 9), "posted on the next Send");
  } finally {
    page.stop();
  }
});

test("video: the descriptor's duration goes into the imeta", async () => {
  const { h, page } = await open();
  try {
    h.blossom.descriptor = (d) => (d.type === "video/mp4" ? { ...d, duration: 12.5, thumb: "https://relay.maxplayer.ai/media/" + d.sha256 + ".thumb.jpg" } : d);
    paste(h, [new File([mp4() as BlobPart], "clip.mp4")]);
    await h.until(() => ready(h, 1), "chip");
    submit(h.q("form.send"));
    await h.until(() => h.relay.published.some((e) => e.kind === 9), "posted");
    const tag = h.relay.published.find((e) => e.kind === 9)!.tags[1]!;
    assert.equal(h.blossom.uploads[0]!.contentType, "video/mp4");
    assert.ok(tag.includes("duration 12.5"), JSON.stringify(tag));
    assert.ok(tag.includes("m video/mp4"));
  } finally {
    page.stop();
  }
});

test("a file over 200 MB is not downloaded in the browser: the row gives the maxplayer team fetch command", async () => {
  const big = 300 * 1024 * 1024;
  let id = "";
  const { h, page } = await open({
    before: ({ h, alice }) => {
      const x = hex(mp4(9));
      const ev = fileMsg(alice, TEAM, "the long take", [imeta(x, "video/mp4", big, "mp4", "filename take.mp4")], T - 10);
      id = ev.id;
      h.relay.events.push(ev);
    },
  });
  try {
    await h.until(() => h.qa(".file-row.too-large").length === 1, "row");
    const row = h.q(".file-row.too-large");
    assert.match(row.textContent!, /Too large for the browser: use maxplayer team fetch/);
    assert.equal(row.querySelector("code")!.textContent, "maxplayer team fetch " + TEAM + " " + id);
    assert.ok(![...row.querySelectorAll("button")].some((b) => b.textContent === "Download"));
    await tick();
    assert.deepEqual(h.blossom.gets, []);
  } finally {
    page.stop();
  }
});

test("a download whose bytes are another type than m is refused and nothing is saved", async () => {
  const { h, page } = await open({
    before: ({ h, alice }) => {
      const x = h.blossom.put(cleanPng(), "application/pdf");
      h.relay.events.push(fileMsg(alice, TEAM, "", [imeta(x, "application/pdf", cleanPng().length, "pdf", "filename report.pdf")], T - 10));
    },
  });
  try {
    await h.until(() => h.qa(".file-row").length === 1, "row");
    h.button("Download").click();
    await h.until(() => h.text().includes("This file is not what the message says."), "refused");
    assert.equal(h.media.saved.length, 0);
    assert.equal(h.blossom.gets.length, 1);
  } finally {
    page.stop();
  }
});

test("a script saves as .bin under its name without bidi or zero-width characters", async () => {
  const SH = new TextEncoder().encode("#!/bin/sh\necho hello\n");
  const { h, page } = await open({
    before: ({ h, alice }) => {
      const x = h.blossom.put(SH, "application/octet-stream");
      h.relay.events.push(fileMsg(alice, TEAM, "", [imeta(x, "application/octet-stream", SH.length, "bin", "filename run\u200b\u202e.sh")], T - 10));
    },
  });
  try {
    await h.until(() => h.qa(".file-row").length === 1, "row");
    assert.equal(h.q(".file-row .file-name").textContent, "run.sh");
    h.button("Download").click();
    await h.until(() => h.media.saved.length === 1, "saved");
    assert.equal(h.media.saved[0]!.name, "run.sh.bin");
    assert.equal(h.media.saved[0]!.blob.type, "application/octet-stream");
  } finally {
    page.stop();
  }
});

test("a relative /media/ URL is fetched from the relay, and a dim that is not two numbers gets the 4:3 box", async () => {
  const { h, page } = await open({
    before: ({ h, alice }) => {
      const x = h.blossom.put(stored(3), "image/png");
      h.relay.events.push(fileMsg(alice, TEAM, "", [["imeta", "url /media/" + x + ".png", "m image/png", "x " + x, "size " + stored(3).length, "dim 800x600;position:fixed"]], T - 10));
    },
  });
  try {
    await h.until(() => h.qa(".files img.preview").length === 1, "preview");
    assert.ok(h.blossom.gets.every((u) => u.startsWith("https://relay.maxplayer.ai/media/")));
    assert.ok(!h.fetched.some((u) => u.startsWith("https://app.maxplayer.ai")), "never against the page's origin");
    const frame = h.q<HTMLElement>(".image-frame");
    assert.equal(frame.style.width, "320px");
    assert.equal(frame.style.height, "240px");
    assert.ok(!frame.getAttribute("style")!.includes("fixed"));
  } finally {
    page.stop();
  }
});

test("an owner turning images off: rows become turned off and their previews are revoked at once", async () => {
  const { h, page, relaySk } = await open({
    before: ({ h, alice }) => {
      const x = h.blossom.put(stored(4), "image/png");
      h.relay.events.push(fileMsg(alice, TEAM, "pic", [imeta(x, "image/png", stored(4).length, "png")], T - 10));
    },
  });
  try {
    await h.until(() => h.qa(".files img.preview").length === 1, "preview");
    const src = h.q(".files img.preview").getAttribute("src")!;
    h.relay.inject(relayEvent(relaySk, 39000, [["d", TEAM], ["name", "Crew aa"], ["private"], ["closed"], ["attachments", "file"]], T + 10));
    await h.until(() => h.text().includes("[image, turned off in this team]"), "turned off");
    assert.ok(h.media.revoked.includes(src), "the preview's blob: URL is revoked");
    assert.equal(h.qa(".files img").length, 0);
  } finally {
    page.stop();
  }
});

// ---------------------------------------------------------------- code review r1

test("a big image's thumbnail replaces the blurhash and sits under Show image, not behind the placeholder", async () => {
  const big = 12 * 1024 * 1024;
  const x = hex(stored(7));
  const { h, page } = await open({
    before: ({ h, alice }) => {
      h.blossom.blobs.set(x + ".thumb", { bytes: plainWebp(), type: "image/webp" });
      h.relay.events.push(fileMsg(alice, TEAM, "", [imeta(x, "image/png", big, "png", "blurhash LEHV6nWB2yk8pyo0adR*.7kCMdnj", "thumb " + MEDIA + x + ".thumb.webp")], T - 10));
    },
  });
  try {
    await h.until(() => h.qa(".image-frame img.thumb").length === 1, "thumbnail");
    const frame = h.q(".image-frame");
    assert.equal(frame.querySelector("canvas.blur"), null, "the placeholder is gone, so nothing paints over the thumbnail");
    const kids = [...frame.children].map((c) => c.tagName.toLowerCase() + "." + c.className.split(" ").join("."));
    assert.deepEqual(kids, ["img.thumb", "button.btn.sm.show"], "thumbnail first, Show image on top of it");
    assert.equal(h.media.urls.get(frame.querySelector("img.thumb")!.getAttribute("src")!)!.type, "image/webp");
    assert.deepEqual(h.blossom.gets, [MEDIA + x + ".thumb.webp"], "only the thumbnail, not the 12 MB image");
  } finally {
    page.stop();
  }
});

test("while a chip uploads, files cannot be added or removed; what was there when Send was pressed is what is posted", async () => {
  const { h, page } = await open();
  try {
    h.blossom.holdUploads = true;
    const pdf2 = new TextEncoder().encode("%PDF-1.7\nsecond\n%%EOF\n");
    paste(h, [new File([PDF as BlobPart], "a.pdf"), new File([pdf2 as BlobPart], "b.pdf")]);
    await h.until(() => ready(h, 2), "chips");
    submit(h.q("form.send"));
    await h.until(() => h.qa("progress.chip-progress").length === 1, "first uploading");
    paste(h, [new File([png() as BlobPart], "late.png")]);
    await h.until(() => h.text().includes("Wait for the upload to finish before adding files."), "add refused");
    assert.equal(h.qa(".chip").length, 2);
    assert.ok((h.qa(".chip-remove") as HTMLButtonElement[]).every((b) => b.disabled), "no chip can be removed mid-upload");
    h.blossom.holdUploads = false;
    h.blossom.releaseUploads();
    await h.until(() => h.relay.published.some((e) => e.kind === 9), "posted");
    const tags = h.relay.published.find((e) => e.kind === 9)!.tags.filter((t) => t[0] === "imeta");
    assert.deepEqual(tags.map((t) => t.at(-1)), ["filename a.pdf", "filename b.pdf"]);
  } finally {
    page.stop();
  }
});

test("an image whose preview the cache dropped opens with a fresh copy, never a revoked URL", async () => {
  const { h, page } = await open({
    previewBytes: 100,
    before: ({ h, alice }) => {
      for (const seed of [5, 6]) {
        const x = h.blossom.put(stored(seed), "image/png");
        h.relay.events.push(fileMsg(alice, TEAM, "pic " + seed, [imeta(x, "image/png", stored(seed).length, "png")], T - 20 + seed));
      }
    },
  });
  try {
    await h.until(() => h.qa(".files img.preview").length === 2, "both previews");
    // Two 63-byte previews in a 100-byte budget: the first one stored was dropped and revoked.
    const evicted = h.qa(".files figure").find((f) => h.media.revoked.includes(f.querySelector("img.preview")!.getAttribute("src")!));
    assert.ok(evicted, "one preview was revoked");
    const gets = h.blossom.gets.length;
    evicted!.querySelector<HTMLButtonElement>(".image-open")!.click();
    await h.until(() => !!h.root.querySelector("dialog.lightbox"), "lightbox");
    const src = h.q("dialog.lightbox img.full").getAttribute("src")!;
    assert.ok(!h.media.revoked.includes(src), "the lightbox shows a live URL");
    assert.equal(h.media.urls.get(src)!.type, "image/png");
    assert.ok(h.blossom.gets.length > gets, "loaded again, checked again");
  } finally {
    page.stop();
  }
});

test("visibility watches of rows thrown away (redraw, team switch) are cancelled", async () => {
  const { h, page } = await open({
    before: ({ h, alice }) => {
      h.media.lazy = true;
      for (const seed of [8, 9, 10]) {
        const x = h.blossom.put(stored(seed), "image/png");
        h.relay.events.push(fileMsg(alice, TEAM, "pic " + seed, [imeta(x, "image/png", stored(seed).length, "png")], T - 20 + seed));
      }
    },
  });
  try {
    await h.until(() => h.qa(".files figure").length === 3, "rows");
    assert.equal(h.media.watching, 3, "one watch per row on screen, none left over from earlier draws");
    const before = h.media.cancelled;
    page.open(TEAM2);
    await h.until(() => h.media.watching === 0, "all cancelled");
    assert.ok(h.media.cancelled >= before + 3);
    assert.deepEqual(h.blossom.gets, [], "nothing was downloaded for rows never seen");
  } finally {
    page.stop();
  }
});

test("descriptor checks: other bytes, another size, a foreign URL, or a type the team has off: nothing is posted", async () => {
  const { h, page } = await open();
  try {
    const cases: Array<[(d: Record<string, unknown>) => Record<string, unknown>, RegExp]> = [
      [(d) => ({ ...d, sha256: "0".repeat(64) }), /the relay stored different bytes \(hash or size differ\)/],
      [(d) => ({ ...d, size: (d.size as number) + 1 }), /the relay stored different bytes \(hash or size differ\)/],
      [(d) => ({ ...d, url: "https://evil.example/media/" + d.sha256 + ".pdf" }), /the relay returned a media URL outside this relay/],
      [(d) => ({ ...d, url: undefined }), /The relay's answer is not a blob descriptor\./],
    ];
    for (const [change, why] of cases) {
      h.blossom.descriptor = change;
      paste(h, [new File([PDF as BlobPart], "report.pdf")]);
      await h.until(() => ready(h, 1), "chip");
      submit(h.q("form.send"));
      await h.until(() => why.test(h.q(".chip").textContent ?? ""), String(why));
      assert.ok(h.q(".chip.bad"));
      assert.equal(kind9(h).length, 0);
      h.q<HTMLButtonElement>(".chip-remove").click();
      await h.until(() => !h.qa(".chip").length, "removed");
    }
  } finally {
    page.stop();
  }
  // The relay calls the bytes a video, and this team allows files only.
  const off = await open({ attachments: ["file"] });
  try {
    off.h.blossom.descriptor = (d) => ({ ...d, type: "video/mp4" });
    paste(off.h, [new File([PDF as BlobPart], "report.pdf")]);
    await off.h.until(() => ready(off.h, 1), "chip");
    submit(off.h.q("form.send"));
    await off.h.until(() => off.h.text().includes("Videos are turned off in this team."), "held back");
    assert.equal(off.h.blossom.uploads.length, 1);
    assert.equal(kind9(off.h).length, 0);
  } finally {
    off.page.stop();
  }
});

test("a video row shows the relay's thumbnail as a still; a thumbnail that is not an image keeps the icon", async () => {
  const good = hex(mp4(2)), bad = hex(mp4(3));
  const { h, page } = await open({
    before: ({ h, alice }) => {
      h.blossom.blobs.set(good + ".thumb", { bytes: cleanJpeg(), type: "image/jpeg" });
      h.blossom.blobs.set(bad + ".thumb", { bytes: PDF, type: "image/jpeg" });
      h.relay.events.push(fileMsg(alice, TEAM, "clip", [imeta(good, "video/mp4", 1000, "mp4", "thumb " + MEDIA + good + ".thumb.jpg", "filename clip.mp4")], T - 20));
      h.relay.events.push(fileMsg(alice, TEAM, "odd", [imeta(bad, "video/mp4", 1000, "mp4", "thumb " + MEDIA + bad + ".thumb.jpg", "filename odd.mp4")], T - 10));
    },
  });
  try {
    await h.until(() => h.qa(".video-still img.thumb").length === 1, "still");
    await h.until(() => new Set(h.blossom.gets).size === 2, "both thumbnails asked for");
    await tick();
    const [first, second] = h.qa(".file-row.video");
    assert.equal(h.media.urls.get(first!.querySelector("img.thumb")!.getAttribute("src")!)!.type, "image/jpeg");
    assert.ok(first!.querySelector(".play"));
    assert.equal(second!.querySelector("img"), null, "no image for bytes that are not one");
    assert.ok(second!.querySelector(".file-icon"));
    assert.equal(h.blossom.gets.filter((u) => !u.includes(".thumb.")).length, 0, "the videos themselves are not fetched");
  } finally {
    page.stop();
  }
});

test("the upload lock lasts for the whole Send (between chips too) and is released when it ends, even on failure", async () => {
  const { h, page } = await open();
  try {
    h.blossom.holdUploads = true;
    const pdf2 = new TextEncoder().encode("%PDF-1.7\nother\n%%EOF\n");
    paste(h, [new File([PDF as BlobPart], "a.pdf"), new File([pdf2 as BlobPart], "b.pdf")]);
    await h.until(() => ready(h, 2), "chips");
    h.blossom.refuseUpload = (x) => (x === hex(pdf2) ? { status: 413, body: JSON.stringify({ error: "too big" }) } : null);
    submit(h.q("form.send"));
    // Half reported means the fake is holding the first upload.
    await h.until(() => Number(h.q("progress.chip-progress").getAttribute("value")) > 0, "first uploading");
    // Let the first finish; the second starts and is held.
    h.blossom.releaseUploads();
    await h.until(() => h.text().includes("Uploaded") && h.qa("progress.chip-progress").length === 1, "second uploading");
    paste(h, [new File([png() as BlobPart], "late.png")]);
    await h.until(() => h.text().includes("Wait for the upload to finish before adding files."), "still locked");
    assert.ok((h.qa(".chip-remove") as HTMLButtonElement[]).every((b) => b.disabled));
    h.blossom.holdUploads = false;
    h.blossom.releaseUploads();
    await h.until(() => h.text().includes("The relay refused it: HTTP 413: too big"), "second refused");
    assert.equal(kind9(h).length, 0);
    assert.ok((h.qa(".chip-remove") as HTMLButtonElement[]).every((b) => !b.disabled), "the lock is released after a failed Send");
    h.q<HTMLButtonElement>('.chip-remove[aria-label="Remove b.pdf"]').click();
    await h.until(() => h.qa(".chip").length === 1, "removed");
  } finally {
    page.stop();
  }
});

// ---------------------------------------------------------------- spec round 2

test("plain-data extensions compare case-insensitively: README.TXT keeps its name, shown and saved without U+202E", async () => {
  const TXT = new TextEncoder().encode("read me first\n");
  const { h, page } = await open({
    before: ({ h, alice }) => {
      const x = h.blossom.put(TXT, "application/octet-stream");
      h.relay.events.push(fileMsg(alice, TEAM, "", [imeta(x, "application/octet-stream", TXT.length, "bin", "filename READ\u202eME.TXT")], T - 10));
    },
  });
  try {
    await h.until(() => h.qa(".file-row").length === 1, "row");
    assert.equal(h.q(".file-row .file-name").textContent, "README.TXT");
    assert.ok(!h.text().includes("\u202e"));
    h.button("Download").click();
    await h.until(() => h.media.saved.length === 1, "saved");
    assert.equal(h.media.saved[0]!.name, "README.TXT");
  } finally {
    page.stop();
  }
});

test("only one large download at a time, and the preview cache is emptied before it starts", async () => {
  const A = new Uint8Array(100).fill(0x41), B = new Uint8Array(100).fill(0x42);
  const { h, page } = await open({
    largeDownloadBytes: 80,
    before: ({ h, alice }) => {
      const xi = h.blossom.put(stored(11), "image/png");
      h.relay.events.push(fileMsg(alice, TEAM, "pic", [imeta(xi, "image/png", stored(11).length, "png")], T - 30));
      for (const [bytes, name, at] of [[A, "a.dat", T - 20], [B, "b.dat", T - 10]] as const) {
        const x = h.blossom.put(bytes, "application/octet-stream");
        h.relay.events.push(fileMsg(alice, TEAM, "", [imeta(x, "application/octet-stream", bytes.length, "bin", "filename " + name)], at));
      }
    },
  });
  try {
    await h.until(() => h.qa(".files img.preview").length === 1, "preview");
    await h.until(() => !h.blossom.activeGets, "settled");
    const preview = h.q(".files img.preview").getAttribute("src")!;
    const big = () => h.blossom.gets.filter((u) => u.endsWith(".bin")).length;
    h.blossom.holdGets = true;
    for (const b of (h.qa(".file-row button") as HTMLButtonElement[]).filter((b) => b.textContent === "Download")) b.click();
    await h.until(() => big() === 1, "first large download");
    await tick();
    assert.equal(big(), 1, "the second waits for the first");
    assert.ok(h.media.revoked.includes(preview), "previews given back before it started");
    // Release the first (and any preview reload); the second starts only once the first is saved.
    h.blossom.releaseGets();
    await h.until(() => h.media.saved.length === 1, "first saved");
    await h.until(() => big() === 2, "second started");
    h.blossom.holdGets = false;
    h.blossom.releaseGets();
    await h.until(() => h.media.saved.length === 2, "both saved");
    assert.deepEqual(h.media.saved.map((s) => s.name).sort(), ["a.dat.bin", "b.dat.bin"]);
  } finally {
    page.stop();
  }
});

test("shared images follow team choice, wait for Attach here and never auto-send", async () => {
  const { h, page } = await open();
  try {
    page.offerShare([new File([png() as BlobPart], "cat.png", { type: "image/png" })]);
    assert.equal(h.qa(".chip").length, 0);
    page.open(TEAM2);
    h.button("Attach here").click();
    await h.until(() => ready(h, 1), "shared image checked");
    assert.equal(h.qa(".share-offer").length, 0);
    assert.equal(h.blossom.uploads.length, 0);
    assert.equal(kind9(h).length, 0);
    page.open(TEAM);
    assert.equal(h.qa(".chip").length, 0);
    page.offerShare([]);
    assert.match(h.text(), /Could not open the share/);
    h.button("Dismiss").click();
    assert.equal(h.qa(".share-offer").length, 0);
  } finally { page.stop(); }
});

test("mobile attach offers media and unrestricted files, desktop opens files directly", async () => {
  const { h, page } = await open();
  try {
    const clicks: string[] = [];
    for (const el of h.qa("input[type=file]")) el.addEventListener("click", () => clicks.push(el.id));
    assert.equal(h.q("#attach-media").getAttribute("accept"), "image/*,video/*");
    assert.equal(h.q("#attach-input").hasAttribute("accept"), false);
    const win = h.window as any;
    win.matchMedia = () => ({ matches: false });
    h.q(".attach").click();
    win.matchMedia = () => ({ matches: true });
    for (const label of ["Photos and videos", "Browse files", "Cancel"]) {
      h.q(".attach").click();
      h.button(label).click();
      await h.until(() => !h.qa(".attach-options").length, "dialog closed");
    }
    assert.deepEqual(clicks, ["attach-input", "attach-media", "attach-input"]);
  } finally { page.stop(); }
});
