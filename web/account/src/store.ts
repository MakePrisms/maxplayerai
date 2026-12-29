/**
 * Where the key lives (spec §3.3): IndexedDB on this origin, unencrypted, as raw bytes. WebCrypto
 * cannot hold a secp256k1 Schnorr key as non-extractable, so there is nothing better to wrap it in
 * without a passphrase (left out, §9). Clearing site data deletes it. An extension key stores only
 * its public key; the extension keeps the secret.
 */
export type StoredKey =
  | { type: "local"; secretKey: Uint8Array; savedAt: number | null }
  | { type: "extension"; pubkey: string };

const DB = "maxplayer-account";
const STORE = "keys";
const CURRENT = "current";

function open(idb: IDBFactory): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    const req = idb.open(DB, 1);
    req.onupgradeneeded = () => req.result.createObjectStore(STORE);
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error ?? new Error("IndexedDB open failed"));
    req.onblocked = () => reject(new Error("IndexedDB is blocked by another tab"));
  });
}

function run<T>(idb: IDBFactory, mode: IDBTransactionMode, f: (s: IDBObjectStore) => IDBRequest<T> | void): Promise<T | undefined> {
  return open(idb).then(
    (db) =>
      new Promise<T | undefined>((resolve, reject) => {
        const tx = db.transaction(STORE, mode);
        const req = f(tx.objectStore(STORE));
        tx.oncomplete = () => {
          db.close();
          resolve(req ? req.result : undefined);
        };
        tx.onerror = () => {
          db.close();
          reject(tx.error ?? new Error("IndexedDB write failed"));
        };
        tx.onabort = () => {
          db.close();
          reject(tx.error ?? new Error("IndexedDB write aborted"));
        };
      }),
  );
}

export class KeyStore {
  constructor(private readonly idb: IDBFactory = indexedDB) {}

  async load(): Promise<StoredKey | null> {
    const v = (await run<unknown>(this.idb, "readonly", (s) => s.get(CURRENT))) as Record<string, unknown> | undefined;
    if (!v || typeof v !== "object") return null;
    if (v.type === "local" && v.secretKey instanceof Uint8Array && v.secretKey.length === 32) {
      return { type: "local", secretKey: v.secretKey, savedAt: typeof v.savedAt === "number" ? v.savedAt : null };
    }
    // Some engines hand back an ArrayBuffer view of another realm; copy it.
    if (v.type === "local" && ArrayBuffer.isView(v.secretKey) && (v.secretKey as Uint8Array).byteLength === 32) {
      const view = v.secretKey as ArrayBufferView;
      return { type: "local", secretKey: new Uint8Array(view.buffer, view.byteOffset, view.byteLength).slice(), savedAt: typeof v.savedAt === "number" ? v.savedAt : null };
    }
    if (v.type === "extension" && typeof v.pubkey === "string" && /^[0-9a-f]{64}$/.test(v.pubkey)) {
      return { type: "extension", pubkey: v.pubkey };
    }
    return null;
  }

  async save(key: StoredKey): Promise<void> {
    await this.replace(key);
  }

  async markSaved(at = Date.now()): Promise<void> {
    await run(this.idb, "readwrite", s => {
      const req = s.get(CURRENT);
      req.onsuccess = () => {
        if (req.result?.type === "local") s.put({ ...req.result, savedAt: at }, CURRENT);
      };
    });
  }

  async clear(): Promise<void> {
    await this.replace(null);
  }

  // Invalidate push in the same transaction as sign-out/account replacement.
  // A confirmation in another tab can never resurrect the old generation.
  private async replace(key: StoredKey | null): Promise<void> {
    await pushState(this.idb, state => {
      retire(state);
      state.epoch++;
    }, key);
    if (typeof navigator !== "undefined" && navigator.serviceWorker) {
      announceChange();
      void drainPush(this.idb).catch(() => {});
    }
  }
}

export interface Binding {
  owner: string;
  generation: string;
  token: string;
  focus_token: string;
  key_id: string;
  fingerprint: string;
  previewSetting?: { revision: number; enabled: boolean };
}

export interface PushState {
  epoch: number;
  pending?: {
    installation: string;
    client: string;
    expires: number;
    proof?: { generation: string; challenge: string };
  };
  active?: Binding;
  focus?: string;
  target?: { generation: string; team: string; event: string; expires: number };
  cleanup?: boolean;
  revoke: { generation: string; token: string }[];
}

export function retire(state: PushState): void {
  if (state.active) {
    const { generation, token } = state.active;
    state.revoke.push({ generation, token });
  }
  if (state.active || state.pending) state.cleanup = true;
  delete state.active;
  delete state.pending;
  delete state.focus;
  // Keep the short-lived click marker so a cold launch can reject a stale hash.
}

export async function readPushState(idb: IDBFactory) {
  return run<PushState>(idb, "readonly", store => store.get("push"));
}

// The worker and page share this record even if WebKit drops the Client
// message. The enabling page holds the installation ID in memory. Never
// resume another page's attempt or carry a proof across account changes.
export async function pendingProof(idb: IDBFactory, installation: string, client: string, epoch: number) {
  const state = await readPushState(idb);
  const p = state?.pending;
  if (state?.epoch !== epoch || !p || p.installation !== installation ||
      p.client !== client || p.expires <= Date.now()) throw new Error("Registration expired");
  return p.proof;
}

export async function pushState<T>(idb: IDBFactory, update: (state: PushState) => T, key?: StoredKey | null): Promise<T> {
  let result!: T;
  await run(idb, "readwrite", s => {
    const req = s.get("push");
    req.onsuccess = () => {
      const state: PushState = req.result ?? { epoch: 0, revoke: [] };
      result = update(state);
      s.put(state, "push");
      if (key === null) s.delete(CURRENT);
      else if (key) s.put(key, CURRENT);
    };
  });
  return result;
}

export const PUSH_PATH = "/v1/chat/push/";
export const PUSH_CHANNEL = "maxplayer-chat-push";

export function announceChange(): void {
  if (typeof BroadcastChannel === "undefined") return;
  const channel = new BroadcastChannel(PUSH_CHANNEL);
  channel.postMessage("changed");
  channel.close();
}

// Serialize browser subscription changes across tabs, never across the
// confirmation round trip (an extension prompt can stay open indefinitely).
export async function pushLock<T>(name: string, task: () => Promise<T>): Promise<T> {
  return navigator.locks ? await navigator.locks.request(PUSH_CHANNEL + name, task) : await task();
}

export async function capability(action: "focus" | "revoke", data: object): Promise<boolean> {
  const res = await fetch(PUSH_PATH + action, {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(data),
    cache: "no-store", credentials: "omit", redirect: "error", keepalive: true, signal: AbortSignal.timeout(8000),
  });
  return res.ok;
}

export async function drainPush(idb: IDBFactory): Promise<void> {
  const { revoke, cleanup } = await pushState(idb, state => state);
  // Never wait for network revocation to unsubscribe or complete sign-out.
  for (const entry of revoke) {
    void capability("revoke", entry).then(ok => {
      if (ok) return pushState(idb, s => { s.revoke = s.revoke.filter(r => r.generation !== entry.generation); });
    }).catch(() => {});
  }
  if (!cleanup) return;
  await pushLock("subscription", async () => {
    if (!await pushState(idb, s => s.cleanup)) return;
    const reg = await navigator.serviceWorker.getRegistration("/chat");
    if (reg) {
      for (const n of await reg.getNotifications?.().catch(() => []) ?? []) n.close();
      const sub = await reg.pushManager.getSubscription();
      if (sub) await sub.unsubscribe();
    }
    await pushState(idb, s => { delete s.cleanup; });
  });
}

export function retryPushCleanup(): void {
  if (!navigator.serviceWorker) return;
  const retry = () => void drainPush(indexedDB).catch(() => {});
  window.addEventListener("online", retry);
  retry();
}
