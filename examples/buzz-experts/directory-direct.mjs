// Only public reads, signed with disposable keys unrelated to the Buzz account.
import { finalizeEvent, generateSecretKey, verifyEvent } from "nostr-tools/pure";
import { sha256 } from "@noble/hashes/sha2.js";
import { bytesToHex } from "@noble/hashes/utils.js";
import { listing } from "./directory-listing.mjs";

export const relayOrigin = "https://relay.maxplayer.ai";
const url = relayOrigin + "/query";
const now = () => Math.floor(Date.now() / 1000);

function authorization(body) {
  if (typeof globalThis.crypto?.getRandomValues !== "function")
    throw Error("Secure randomness unavailable");
  const key = generateSecretKey();
  try {
    const auth = finalizeEvent({
      kind: 27235, created_at: now(), content: "",
      tags: [
        ["u", url], ["method", "POST"],
        ["payload", bytesToHex(sha256(new TextEncoder().encode(body)))],
      ],
    }, key);
    return "Nostr " + btoa(JSON.stringify(auth));
  } finally {
    key.fill(0);
  }
}

async function latest(host, filter, asOf) {
  const body = JSON.stringify([filter]);
  const response = await host.request({
    url, method: "POST", body, timeoutMs: 10000,
    headers: { "Content-Type": "application/json", Authorization: authorization(body) },
  });
  if (response.status !== 200 || typeof response.body !== "string" ||
      response.body.length > 2 ** 20) throw Error("Directory unavailable");
  const events = JSON.parse(response.body);
  if (!Array.isArray(events) || events.length > filter.limit)
    throw Error("Invalid relay response");
  const result = new Map();
  for (const [index, e] of events.entries()) {
    // Yield between batches of Schnorr verifications in the desktop webview.
    if (index && index % 8 === 0) await new Promise((done) => setTimeout(done, 0));
    if (e?.kind !== filter.kinds[0] || !Number.isSafeInteger(e.created_at) ||
        e.created_at > asOf + 60 || e.created_at < (filter.since ?? 0) ||
        (filter.authors && !filter.authors.includes(e.pubkey)) ||
        !verifyEvent(e) ||
        (filter["#d"] && e.tags.find(([k]) => k === "d")?.[1] !== filter["#d"][0]))
      continue;
    const old = result.get(e.pubkey);
    if (!old || e.created_at > old.created_at ||
        (e.created_at === old.created_at && e.id < old.id)) result.set(e.pubkey, e);
  }
  return result;
}

async function snapshot(host) {
  const asOf = now();
  const beats = await latest(host, {
    kinds: [30340], "#d": ["maxplayer-seller"], since: asOf - 86400, limit: 100,
  }, asOf);
  const authors = [...beats.keys()];
  const profiles = authors.length
    ? await latest(host, { kinds: [0], authors, limit: authors.length }, asOf)
    : new Map();
  return {
    asOf,
    sellers: [...beats.values()].sort((a, b) => b.created_at - a.created_at)
      .map((e) => listing(e, profiles.get(e.pubkey))),
  };
}

// One shared gate per plugin instance, including errors, remounts and double-clicks.
export function directoryReader(host) {
  let pending, retryAt = 0;
  return {
    get retryAt() { return retryAt; },
    read() {
      if (!pending && Date.now() >= retryAt) {
        retryAt = Date.now() + 30000;
        pending = snapshot(host).finally(() => { pending = undefined; });
      }
      return pending ?? Promise.reject(Error("Please wait before refreshing"));
    },
  };
}
