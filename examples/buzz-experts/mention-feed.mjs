// Pure verification code shared by Buzz Desktop and the buyer worker.
import { verifyEvent } from "nostr-tools/pure";

function assert(condition, message = "Invalid Buzz mention or access proof") {
  if (!condition) throw new Error(message);
}

export { tags, single, authentic, streamCheck, mentionFilter, addressed };

const hex = /^[a-f0-9]{64}$/;
const now = () => Math.floor(Date.now() / 1000);
const tags = (e, name) => e.tags.filter((t) => t[0] === name);
function single(e, name, value) {
  const list = tags(e, name);
  return list.length === 1 && list[0][1] === value;
}
function authentic(row, signer, kind) {
  const e = structuredClone(row);
  assert(e.pubkey === signer && e.kind === kind && verifyEvent(e));
  return e;
}

function streamCheck(
  { query, authority, channel, viewer, seller, sellerKey },
  restricted,
) {
  async function latest(kind, filter) {
    const rows = await query({
      authors: [authority],
      kinds: [kind],
      ...filter,
      limit: 1,
      consistency: "strong",
    });
    assert(Array.isArray(rows) && rows.length === 1);
    return authentic(rows[0], authority, kind);
  }
  return async function check() {
    const meta = await latest(39000, { "#d": [channel] });
    assert(
      single(meta, "d", channel) &&
        tags(meta, "t")[0]?.[1] === "stream" &&
        tags(meta, restricted ? "private" : "public").some(
          (t) => t.length === 1,
        ) &&
        !tags(meta, restricted ? "public" : "private").length,
    );
    const roster = await latest(39002, { "#d": [channel] });
    assert(
      single(roster, "d", channel) && tags(roster, "t")[0]?.[1] === "stream",
    );
    // A separate account name alone is not access isolation.
    assert(!tags(roster, "p").some((t) => t[1] === sellerKey),
      "Remove the marketplace seller from the Buzz channel");
    const role = (key) => {
      const rows = tags(roster, "p").filter((t) => t[1] === key);
      assert(rows.length === 1 && rows[0].length === 4 && rows[0][2] === "");
      return rows[0][3];
    };
    assert(
      ["owner", "admin"].includes(role(viewer)) &&
        (restricted ? role(seller) === "writer" : ["member", "bot"].includes(role(seller))),
    );

    return true;
  };
}

// Run inside the already-authorized reader's trust boundary. Never give
// the seller a reader key, generic query function, channel roster or admin API.
// Both calls are zero-argument: the consumer cannot widen the filter.
export function privateMentions({
  sellerKey,
  origin,
  authority,
  channel,
  viewer,
  seller,
  handle,
  start,
  query,
}) {
  const scope = Object.freeze({
    sellerKey,
    origin,
    authority,
    channel,
    viewer,
    seller,
    handle,
    start,
  });
  assert(
    hex.test(sellerKey) && sellerKey !== seller && sellerKey !== viewer &&
    hex.test(viewer) &&
      hex.test(seller) &&
      viewer !== seller &&
      /^[a-z][a-z0-9-]{1,30}$/.test(handle),
  );
  const check = streamCheck(
    { query, authority, channel, viewer, seller, sellerKey },
    true,
  );
  return Object.freeze({
    scope,
    check,
    async mentions() {
      await check();
      const rows = await query(mentionFilter(scope));
      assert(Array.isArray(rows) && rows.length < 50);
      return rows
        .map((e) => authentic(e, viewer, 9))
        .filter((post) => addressed(post, scope));
    },
  });
}
function mentionFilter({ viewer, channel, seller, start }) {
  return {
    kinds: [9],
    authors: [viewer],
    "#h": [channel],
    "#p": [seller],
    since: Math.max(start + 1, now() - 300),
    limit: 50,
  };
}
function addressed(post, { viewer, channel, seller, handle, start }) {
  const prefix = "@" + handle + " ";
  return (
    post.pubkey === viewer &&
    single(post, "h", channel) &&
    single(post, "p", seller) &&
    post.content.startsWith(prefix) &&
    !!post.content.slice(prefix.length).trim() &&
    new TextEncoder().encode(post.content).length <= 400 &&
    Number.isSafeInteger(post.created_at) &&
    post.created_at > start &&
    post.created_at >= now() - 300 &&
    post.created_at <= now()
  );
}

// Bind to the existing local admin session, never its private key. No relay
// object, raw read method or mutable caller-provided filter escapes this closure.
export function desktopMentions(relay, route) {
  const scope = Object.freeze({ ...route });
  assert(/^https:\/\/[a-z0-9-]+\.communities\.buzz\.xyz$/.test(scope.origin) &&
    hex.test(scope.authority) && Number.isSafeInteger(scope.start) && scope.start > 0);
  const session = relay.snapshot().session;
  function current() {
    const s = relay.snapshot();
    assert(session && s.session === session && s.status === "ready" && !s.cached && !s.denied &&
      s.viewer === scope.viewer && session.relayAuthor === scope.authority);
    const identity = scope.origin + ":" + scope.viewer;
    assert((s.origin === scope.origin || (!s.origin && s.scope === identity)) &&
      (s.scope === undefined || s.scope === identity));
    const list = session.channels.list();
    const c = list.channels.find(c => c.id === scope.channel);
    assert(list.status === "ready" && c?.visibility === "private" &&
      c.channelType === "stream" && ["owner", "admin"].includes(c.viewerRole) &&
      !c.archived && !c.cached && !c.metadataCached && !c.metadataPending &&
      !c.readOnly && !c.pending && !c.huddle);
  }
  current();
  return privateMentions({
    ...scope,
    async query(filter) {
      current();
      const { events, relayCount } = await session.readPage(
        [{ ...filter, consistency: "strong" }],
        { fresh: true, signal: AbortSignal.timeout(7000) },
      );
      current();
      assert(Number.isSafeInteger(relayCount) && relayCount >= 0 &&
        relayCount <= filter.limit && (filter.limit === 1 ? relayCount === 1 : relayCount < filter.limit));
      return events.filter(e => !e.delivery && typeof e.sig === "string");
    },
  });
}
