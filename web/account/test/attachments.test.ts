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

const T = 1_796_900_000;
const TEAM = "aaaaaaaa-1111-4000-8000-000000000001";
const TEAM2 = "cccccccc-3333-4000-8000-000000000003";
const MEDIA = "https://relay.maxplayer.ai/media/";

function relayEvent(relaySk: Uint8Array, kind: number, tags: string[][], at = T): Event {
  return finalizeEvent({ kind, created_at: at, tags, content: "" }, relaySk);
}

/** A team: 39000 with the attachments setting (null: a relay without it), 39002 with roles. */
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
  before?: (w: { h: Harness; alice: Uint8Array; me: string; relaySk: Uint8Array }) => void;
}

async function open(opts: Opts = {}) {
  const sk = generateSecretKey();
  const me = getPublicKey(sk);
  const idb = new IDBFactory();
  const nostr = opts.extension ? { getPublicKey: async () => me, signEvent: async (t: any) => finalizeEvent(t, sk) } : undefined;
  await new KeyStore(idb).save(opts.extension ? { type: "extension", pubkey: me } : { type: "local", secretKey: sk, savedAt: 1 });
  const h = harness({ idb, url: "https://account.maxplayer.ai/chat#" + TEAM, nostr: () => nostr });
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

test("upload: stripped image and a PDF, progress on the chip, then one kind 9 with an imeta per file and no text", async () => {
  const { h, page } = await open();
  try {
    h.blossom.holdUploads = true;
    paste(h, [new File([png() as BlobPart], "cat.png", { type: "image/png" })]);
    drop(h, [new File([PDF as BlobPart], "report.pdf", { type: "application/pdf" })]);
    await h.until(() => ready(h, 2), "two chips checked");
    assert.match(h.text(), /location and camera data removed/);
    assert.deepEqual(h.media.reencoded, ["image/png"], "the PNG went through the canvas");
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
    assert.deepEqual(ev.tags[0], ["h", TEAM]);
    const [img, pdf] = h.blossom.uploads;
    assert.ok(!new TextDecoder().decode(img!.bytes).includes("pHYs"), "the relay gets the image without its metadata chunk");
    assert.equal(img!.contentType, "image/png");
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

test("the setting: an owner can save it, a refused 9002 shows the relay's reason; a member sees it read-only", async () => {
  {
    const { h, page } = await open({ role: "admin", attachments: [] });
    try {
      h.button("Attachments").click();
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
      h.button("Attachments").click();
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
    assert.match(h.q(".files .file-name").textContent!, /cat \\u\{202e\}\.png/, "the sender's name shown escaped");
    assert.equal(h.q(".files .file-name").getAttribute("title")!.startsWith("Name chosen by the sender"), true);
    h.q<HTMLButtonElement>(".image-open").click();
    const box = h.q("dialog.lightbox");
    assert.match(box.textContent!, /Files come from team members/);
    (box.querySelector("button.primary") as HTMLButtonElement).click();
    await h.until(() => h.media.saved.length === 1, "saved");
    assert.equal(h.media.saved[0]!.blob.type, "application/octet-stream");
    assert.equal(h.media.saved[0]!.name, "cat _.png".replace("_", "\u202e"));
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
    for (const s of h.qa(".image-status.error")) assert.match(s.textContent!, /This file does not match the message\./);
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

test("new team: the attachment boxes start unticked; ticked ones go out as a 9002 right after the team exists", async () => {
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
    const boxes = h.qa("dialog input[type=checkbox]") as HTMLInputElement[];
    assert.deepEqual(boxes.map((b) => [b.value, b.checked]), [["image", false], ["video", false], ["file", false]]);
    boxes[0]!.checked = true;
    h.q<HTMLInputElement>("#team-name").value = "Photos";
    submit(h.q("dialog form"));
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
