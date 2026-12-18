// Dedicated, bounded, private-channel pilot; a pair request is not a question.
import { randomUUID, createHash } from "node:crypto";
import { createServer } from "node:http";
import { setTimeout as sleep } from "node:timers/promises";
import { finalizeEvent, getPublicKey, verifyEvent } from "nostr-tools/pure";
import { deliver } from "./delivery.mjs";
import { valid } from "./plugin.js";

const now = () => Math.floor(Date.now() / 1000);
const hex = /^[0-9a-f]{64}$/;
const hosted =
  /^https:\/\/[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.communities\.buzz\.xyz$/;
function requireOK(ok, status = 422) {
  if (!ok) throw Object.assign(new Error("Pilot check failed"), { status });
}
const values = (e, key) => e.tags.filter((t) => t[0] === key).map((t) => t[1]);
const one = (e, key) => {
  const v = values(e, key);
  return v.length === 1 ? v[0] : undefined;
};
const exact = (e, expected) =>
  JSON.stringify(e.tags) === JSON.stringify(expected);
const fresh = (e, start) =>
  Number.isSafeInteger(e.created_at) &&
  e.created_at >= start &&
  e.created_at <= now() + 15;

// NIP-98 requests never follow redirects or accept a caller-selected path.
async function json(url, options) {
  const r = await fetch(url, {
    ...options,
    redirect: "error",
    signal: AbortSignal.timeout(7000),
  });
  const rejected = r.status === 400 && url.endsWith("/events");
  requireOK(r.ok || rejected, r.status === 403 || r.status === 401 ? 409 : 502);
  let data = "",
    size = 0;
  const decoder = new TextDecoder();
  for await (const chunk of r.body) {
    size += chunk.length;
    requireOK(size <= 2 ** 20);
    data += decoder.decode(chunk, { stream: true });
  }
  const result = JSON.parse(data + decoder.decode());
  if (rejected) {
    requireOK(result?.error === "invalid: root tag does not match thread ancestry", 502);
    return { accepted: false, ancestryMismatch: true };
  }
  requireOK(!result?.ancestryMismatch);
  return result;
}
export async function connect(origin, secret) {
  requireOK(typeof origin === "string" && hosted.test(origin));
  const info = await json(origin + "/", {
    headers: { Accept: "application/nostr+json" },
  });
  requireOK(
    typeof info.self === "string" &&
      hex.test(info.self) &&
      info.requires_nip_fi === false,
    409,
  );
  async function post(path, body) {
    const url = origin + path;
    // Same-second reads and retries need distinct NIP-98 event IDs.
    const auth = finalizeEvent(
      {
        created_at: now(),
        kind: 27235,
        content: "",
        tags: [
          ["u", url],
          ["method", "POST"],
          ["request", randomUUID()],
          ["payload", createHash("sha256").update(body).digest("hex")],
        ],
      },
      secret,
    );
    return json(url, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization:
          "Nostr " + Buffer.from(JSON.stringify(auth)).toString("base64"),
      },
      body,
    });
  }
  return {
    signer: info.self,
    query: (f) => post("/query", JSON.stringify([f])),
    publish: (body) => post("/events", body),
  };
}

export function pilot({
  secret,
  allowedViewer,
  handle,
  until,
  root,
  execute,
  report,
  open = connect,
  publicThreads = false,
  attempts = 2,
}) {
  const key = getPublicKey(secret),
    started = now(),
    routes = new Map(),
    pending = new Set();
  requireOK(
    Number.isSafeInteger(until) && until > started && until <= started + 3600,
  );
  requireOK(typeof allowedViewer === "string" && hex.test(allowedViewer) && allowedViewer !== key);
  requireOK(attempts === 2 || (publicThreads === true && attempts === 3));
  let budget = attempts;
  function active() {
    requireOK(now() < until, 410);
  }
  async function read(r, kinds, filters) {
    active();
    const { signer, query } = r.client;
    const rows = await query({
      authors: [signer],
      kinds,
      limit: 100,
      ...filters,
    });
    active();
    requireOK(
      Array.isArray(rows) && rows.length < (filters.limit === 1 ? 2 : 100),
    );
    return rows.map((row) => {
      // Do not accept a cached verification flag from an injected transport.
      const e = structuredClone(row);
      requireOK(
        e.pubkey === signer && kinds.includes(e.kind) && verifyEvent(e),
      );
      return e;
    });
  }
  async function admitted(r) {
    const [e] = await read(r, [13534], { limit: 1 });
    requireOK(
      e &&
        [key, r.viewer].every((p) =>
          e.tags.some(
            (t) =>
              t[0] === "member" &&
              t[1] === p &&
              ["member", "owner", "admin"].includes(t[2]),
          ),
        ),
      409,
    );
  }
  async function publicStream(r) {
    const rows = await read(r, [39000], { "#d": [r.channel] });
    const [e] = rows;
    requireOK(
      rows.length === 1 && one(e, "d") === r.channel &&
        values(e, "t")[0] === "stream" &&
        e.tags.some(t => t.length === 1 && t[0] === "public") &&
        !values(e, "private").length,
      412,
    );
  }
  async function member(r) {
    if (r.threaded) await publicStream(r);
    const rows = await read(r, [44100, 44101], { "#p": [key], since: started });
    const ns = rows.filter(
      (e) =>
        one(e, "h") === r.channel &&
        one(e, "p") === key &&
        one(e, "t") === "stream",
    );
    const [n] = ns.sort((a, b) => b.created_at - a.created_at);
    requireOK(
      n &&
        n.kind === 44100 &&
        fresh(n, started) &&
        ns[1]?.created_at !== n.created_at &&
        JSON.parse(n.content).actor === r.viewer &&
        (!r.notice || n.id === r.notice),
      412,
    );
    return n;
  }
  async function inbox(r) {
    const rows = await read(r, [39002], { "#p": [key] });
    const matches = rows.filter(
      (e) =>
        one(e, "t") === "dm" &&
        values(e, "p").sort().join() === [r.viewer, key].sort().join(),
    );
    if (!matches.length) return;
    const id = one(matches[0], "d");
    requireOK(
      matches.length === 1 &&
        typeof id === "string" &&
        /^[0-9a-f-]{36}$/.test(id) &&
        id !== r.channel,
    );
    return id;
  }
  // The DM provides a pointer, never thread authority. Read only that
  // exact event, from a public stream, signed by the enrolled viewer.
  async function resolveThread(r, event, question) {
    const rows = await r.client.query({
      ids: [event], kinds: [9], authors: [r.viewer], "#h": [r.channel], limit: 1,
    });
    active();
    if (!Array.isArray(rows) || rows.length !== 1) return;
    const post = structuredClone(rows[0]);
    if (post?.id !== event || post.pubkey !== r.viewer || post.kind !== 9 ||
        post.content !== question || !verifyEvent(post) ||
        one(post, "h") !== r.channel ||
        !fresh(post, Math.max(r.since, now() - 420)) || post.created_at >= until)
      return;
    const links = post.tags.filter(t => t[0] === "e");
    if (!links.length) return event;
    // Only canonical direct and nested Buzz replies, never quotes or
    // malformed markers. A nested parent must be our confirmed answer.
    const [first, last] = links;
    const thread = first[1], answer = r.answers.get(thread);
    if (!answer || event === thread || answer.at > post.created_at ||
        links.some(t => t.length !== 4 || t[2] !== "")) return;
    if (links.length === 1 && first[3] === "reply") return thread;
    if (links.length === 2 && first[3] === "root" &&
        last[3] === "reply" && last[1] === answer.id) return thread;
  }
  async function pair(input) {
    active();
    requireOK(
      input &&
        Object.keys(input).sort().join() ===
          (input.threaded === true && publicThreads === true
            ? "channel,handle,key,origin,phase,threaded,until,viewer"
            : "channel,handle,key,origin,phase,until,viewer") &&
        ["check", "listen"].includes(input.phase) &&
        input.key === key &&
        input.handle === handle &&
        typeof input.origin === "string" &&
        hosted.test(input.origin) &&
        typeof input.channel === "string" &&
        typeof input.viewer === "string" &&
        input.until === until &&
        valid({ ...input, sats: 0 }),
    );
    // The HTTP caller is untrusted. Only Buzz can attest to a channel
    // grant and workflow for the tester selected by the operator.
    requireOK(input.viewer === allowedViewer, 403);
    const { origin, viewer, channel, phase } = input,
      id = [origin, viewer, channel].join("/");
    requireOK(!pending.has(id) && pending.size < 2, 429);
    pending.add(id);
    try {
      let r = routes.get(id);
      if (!r) {
        requireOK(routes.size + pending.size <= 4, 429);
        r = {
          origin,
          viewer,
          channel,
          client: await open(origin, secret),
          seen: new Set(),
          threaded: input.threaded === true,
          answers: new Map(),
        };
      }
      requireOK(r.threaded === (input.threaded === true), 409);
      await admitted(r);
      if (r.threaded && phase === "check") await publicStream(r);
      if (phase === "listen") {
        const n = await member(r);
        r.notice = n.id;
        r.since ??= now();
        routes.set(id, r);
      }
    } finally {
      pending.delete(id);
    }
  }
  async function poll(r) {
    await admitted(r);
    await member(r);
    const dm = await inbox(r);
    if (!dm) return;
    const rows = await read(r, [9], {
      "#h": [dm],
      since: Math.max(r.since, now() - 420),
    });
    for (const e of rows.sort((a, b) => a.created_at - b.created_at)) {
      if (
        !budget ||
        !fresh(e, Math.max(r.since, now() - 420)) ||
        e.created_at >= until ||
        one(e, "h") !== dm ||
        one(e, "buzz:workflow") !== "true" ||
        one(e, "buzz:workflow-owner") !== r.viewer ||
        !e.tags.some(
          (t) => t[0] === "p" && t[1] === r.viewer && t[3] === "owner",
        )
      )
        continue;
      const [version, channel, event, ...rest] = e.content.split(" ");
      const question = rest.join(" "),
        prefix = "@" + handle + " ";
      const sharedReply = !r.threaded && version === "vps-channel-v1";
      if (
        (!sharedReply && version !== (r.threaded ? "vps-thread-v1" : "vps-ai-v1")) ||
        channel !== r.channel ||
        !hex.test(event ?? "") ||
        r.seen.has(event) ||
        !question.startsWith(prefix) ||
        Buffer.byteLength(question) > 400 ||
        !question.slice(prefix.length).trim()
      )
        continue;
      const prompt = question.slice(prefix.length).trim();
      const source = { relay: r.origin, channel, event, seller: key };
      if (r.threaded) {
        await publicStream(r);
        source.thread = await resolveThread(r, event, question);
        if (!source.thread) continue;
      }
      const nested = r.threaded && source.thread !== event;
      // A private workflow lacks ancestry. Try the single confirmed root
      // with the real parent; Buzz checks the pair before storing anything.
      const candidate = sharedReply && r.answers.size === 1
        ? r.answers.keys().next().value : undefined;
      const thread = nested ? source.thread : candidate;
      const channelTags = [["h", channel], ["p", r.viewer]];
      const tags = sharedReply && !candidate ? channelTags : [
        ["h", channel],
        ...(thread ? [["e", thread, "", "root"]] : []),
        ["e", event, "", "reply"],
        ["p", r.viewer],
      ];
      r.seen.add(event);
      budget--;
      let signed;
      const result = await deliver({
        root,
        source,
        report,
        execute: async () => {
          await member(r);
          const answer = await execute({ source, viewer: r.viewer, prompt });
          // A settled second turn consumes this two-turn session, even
          // if the subsequent Buzz publish needs reconciliation.
          if (nested) r.answers.delete(source.thread);
          requireOK(
            typeof answer === "string" &&
              answer.trim() &&
              Buffer.byteLength(answer) <= 1400 &&
              !answer.includes("<think>"),
          );
          return JSON.stringify(
            finalizeEvent(
              { created_at: now(), kind: 9, tags, content: answer },
              secret,
            ),
          );
        },
        verify: (body) => {
          const reply = JSON.parse(body);
          requireOK(
            reply.kind === 9 &&
              reply.pubkey === key &&
              (exact(reply, tags) || (candidate && exact(reply, channelTags))) &&
              verifyEvent(reply),
          );
          signed = reply;
          return reply.id;
        },
        fallback: candidate ? () => JSON.stringify(finalizeEvent({
          created_at: now(), kind: 9, tags: channelTags, content: signed.content,
        }, secret)) : undefined,
        publish: async (body) => {
          await admitted(r);
          await member(r);
          active();
          return r.client.publish(body);
        },
      });
      if (!sharedReply && !nested && result === "confirmed")
        r.answers.set(event, { id: signed.id, at: signed.created_at });
      report({ result });
    }
  }
  let busy = false;
  async function tick() {
    if (busy || !budget || now() >= until) return;
    busy = true;
    try {
      for (const r of routes.values()) {
        if (!r.notice || !budget) continue;
        try {
          await poll(r);
        } catch (err) {
          if ([409, 412].includes(err.status))
            routes.delete([r.origin, r.viewer, r.channel].join("/"));
          report({
            result: "not confirmed",
            status: err.status ?? "transport or job",
          });
        }
      }
    } finally {
      busy = false;
    }
  }
  return { pair, tick };
}

// Unauthenticated hints only. Never reserve a route on a preflight.
export function pairingServer(service) {
  let next = 0,
    count = 0;
  const server = createServer(
    { requestTimeout: 10000, headersTimeout: 5000 },
    async (req, res) => {
      try {
        requireOK(
          req.method === "POST" && req.url === "/pair" &&
          !req.headers.authorization &&
          req.headers["content-type"] === "application/json",
          403,
        );
        if (Date.now() >= next) {
          count = 0;
          next = Date.now() + 60000;
        }
        requireOK(++count <= 24, 429);
        let body = "";
        for await (const chunk of req) {
          body += chunk.toString();
          requireOK(body.length <= 1024, 413);
        }
        await service.pair(JSON.parse(body));
        res
          .writeHead(200, {
            "Content-Type": "application/json",
            "Cache-Control": "no-store",
          })
          .end(body);
      } catch (err) {
        res
          .writeHead(
            [403, 409, 410, 412, 413, 429, 502].includes(err.status)
              ? err.status
              : 400,
          )
          .end();
      }
    },
  );
  server.maxConnections = 8;
  return server;
}
export async function serve(options, port) {
  const service = pilot(options),
    server = pairingServer(service);
  await new Promise((resolve, reject) =>
    server.once("error", reject).listen(port, "127.0.0.1", resolve),
  );
  try {
    while (now() < options.until) {
      await service.tick();
      await sleep(6000);
    }
  } finally {
    server.close();
  }
}
