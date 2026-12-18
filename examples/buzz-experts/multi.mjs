// Operator-only, in-memory configuration. One supervisor owns all its grants;
// never also start a standalone listener against one of these journals.
import assert from "node:assert/strict";
import { realpathSync, statSync } from "node:fs";
import { isAbsolute, sep } from "node:path";
import { getPublicKey } from "nostr-tools/pure";
import { serveStanding } from "./standing.mjs";

const hex = (s) => typeof s === "string" && /^[0-9a-f]{64}$/.test(s);

function roster({ origin, authority, channel, viewer, experts, report }) {
  assert(
    Array.isArray(experts) && experts.length && typeof report === "function",
  );
  assert(hex(viewer) && hex(authority) && viewer !== authority);
  const identities = new Set([viewer, authority]);
  const handles = new Set(),
    grants = new Set(),
    clients = new Set();
  const paths = [],
    directories = new Set();
  function reserve(set, value, label) {
    assert(!set.has(value), "Duplicate " + label);
    set.add(value);
  }
  function directory(path) {
    assert(isAbsolute(path));
    const dir = realpathSync(path);
    const stat = statSync(dir, { bigint: true });
    assert(stat.isDirectory() && dir !== sep);
    reserve(directories, stat.dev + ":" + stat.ino, "directory");
    // Do not put the journal in another expert's results tree (or vice versa).
    const prefix = dir + sep;
    assert(
      !paths.some((p) => prefix.startsWith(p) || p.startsWith(prefix)),
      "Overlapping directories",
    );
    paths.push(prefix);
    return dir;
  }

  return experts.map(
    ({ seller, secret, handle, grant, start, root, market, open }) => {
      assert(
        typeof handle === "string" && /^[a-z][a-z0-9-]{1,30}$/.test(handle),
      );
      assert(hex(grant) && hex(seller) && hex(market.buyerKey));
      assert(secret instanceof Uint8Array && secret.length === 32);
      // Snapshot mutable key bytes before any async work or adapter callbacks.
      const key = new Uint8Array(secret);
      assert(getPublicKey(key) === seller, "Seller key mismatch");
      reserve(handles, handle, "handle");
      reserve(grants, grant, "grant");
      reserve(identities, seller, "identity");
      assert(hex(market.sellerKey));
      reserve(identities, market.sellerKey, "identity");
      reserve(identities, market.buyerKey, "identity");
      assert(
        typeof market.call === "function" &&
          typeof market.screen === "function",
      );
      reserve(clients, market.call, "buyer adapter");
      return {
        origin,
        authority,
        channel,
        viewer,
        handle,
        grant,
        start,
        open,
        secret: key,
        root: directory(root),
        market: { ...market, results: directory(market.results) },
        report: (event) => report({ ...event, handle, seller }),
      };
    },
  );
}

// Validate the entire roster before connecting. Each loop has its own backoff;
// a slow job, revoked grant or startup failure must not stop its peers.
export async function serveMulti(options, signal) {
  assert(signal instanceof AbortSignal);
  if (signal.aborted) return;
  const workers = roster(options);
  const outcomes = await Promise.allSettled(
    workers.map(async (worker) => {
      try {
        await serveStanding(worker, signal);
      } catch {
        worker.report({ result: "stopped: check configuration or connection" });
      }
    }),
  );
  // Even a throwing reporter must not release the caller while a peer still
  // owns its journal. Never expose raw exception data from a worker.
  if (outcomes.some((r) => r.status === "rejected"))
    throw Error("Worker report failed");
}
