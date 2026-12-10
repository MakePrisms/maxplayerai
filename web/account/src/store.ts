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
    await run(this.idb, "readwrite", (s) => s.put(key, CURRENT));
  }

  async markSaved(at = Date.now()): Promise<void> {
    const cur = await this.load();
    if (cur?.type === "local") await this.save({ ...cur, savedAt: at });
  }

  async clear(): Promise<void> {
    await run(this.idb, "readwrite", (s) => s.delete(CURRENT));
  }
}
