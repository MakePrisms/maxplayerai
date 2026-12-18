// Public Nostr reads only. Buzz Desktop permits HTTPS host requests, not an
// arbitrary WebSocket. Mount serveDirectory on the operator's HTTPS host.
import { Relay } from "nostr-tools/relay";
import { listing } from "./directory-listing.mjs";
export { listing };

const clock = () => Math.floor(Date.now() / 1000);

// Relay verifies signatures and applies the subscription filter. Never use
// nostr-tools' synthetic timeout EOSE as evidence of a complete snapshot.
async function latest(relay, filter, now) {
  const rows = new Map();
  let timer, sub;
  try {
    await new Promise((resolve, reject) => {
      const fail = () => reject(Error("Incomplete directory read"));
      timer = setTimeout(fail, 4000);
      sub = relay.subscribe([filter], {
        eoseTimeout: 5000,
        oneose: resolve,
        onclose: fail,
        onevent(e) {
          if (!Number.isSafeInteger(e.created_at) || e.created_at > now + 60) return;
          const old = rows.get(e.pubkey);
          if (!old || e.created_at > old.created_at ||
            (e.created_at === old.created_at && e.id < old.id)) rows.set(e.pubkey, e);
          if (rows.size > filter.limit) fail();
        },
      });
    });
    return rows;
  } finally {
    clearTimeout(timer);
    sub?.close();
  }
}

export async function readDirectory() {
  const relay = new Relay("wss://relay.maxplayer.ai");
  try {
    await relay.connect({ timeout: 4000 });
    const asOf = clock();
    const beats = await latest(relay, {
      kinds: [30340], "#d": ["maxplayer-seller"], since: asOf - 86400, limit: 100,
    }, asOf);
    const authors = [...beats.keys()];
    const profiles = authors.length
      ? await latest(relay, { kinds: [0], authors, limit: authors.length }, asOf)
      : new Map();
    return { asOf, sellers: [...beats.values()].map((e) => listing(e, profiles.get(e.pubkey))) };
  } finally {
    relay.close();
  }
}

// Coalesce repeated clicks across clients. No request data goes to Maxplayer.
let snapshot, expires = 0;
export async function serveDirectory(req, res) {
  if (req.method !== "GET" || req.url !== "/directory" || req.headers.authorization ||
      req.headers["transfer-encoding"] || Number(req.headers["content-length"] ?? 0) !== 0)
    return res.writeHead(403).end();
  if (Date.now() >= expires) {
    expires = Date.now() + 20000;
    snapshot = readDirectory();
  }
  try {
    const body = JSON.stringify(await snapshot);
    res.writeHead(200, { "Content-Type": "application/json", "Cache-Control": "no-store" }).end(body);
  } catch {
    res.writeHead(502).end();
  }
}
