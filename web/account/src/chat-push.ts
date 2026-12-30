import { h } from "./dom.ts";
import { authorizationHeader, payloadHash } from "./nip98.ts";
import type { Signer } from "./signer.ts";
import { announceChange, capability, drainPush, PUSH_CHANNEL, PUSH_PATH, pushLock, pendingProof, pushState, retire, type Binding } from "./store.ts";

type Mode = "mentions" | "all" | "muted";
interface Settings {
  revision: number;
  previews?: boolean;
  default_mode?: Mode; // Absent on older relays.
  modes: Record<string, Mode>;
}
interface PublicKey {
  previews?: boolean;
  enabled: boolean;
  key: string;
  key_id: string;
}
export interface PushContext {
  signer: Signer;
  relay: string;
  epoch: number;
  standalone: boolean;
  teams(): string[];
  current(): string | undefined;
  atLatest(): boolean;
  /** The dialog is about to open: close the menu it opens from. */
  opening(): void;
  /** The dialog closed: put the focus back. */
  closed(): void;
  navigate(team: string, generation: string): void;
  signedOut(): void;
}

class SetupError extends Error {}

class HttpError extends Error {
  constructor(readonly status: number, readonly path: string) { super(); }
}

async function request<T>(path: string, signer?: Signer, relay?: string, data?: object): Promise<T> {
  const url = PUSH_PATH + path;
  const body = data && JSON.stringify(data);
  const headers = new Headers();
  if (signer) {
    headers.set("Content-Type", "application/json");
    headers.set("Authorization", await authorizationHeader(signer, relay + url, "POST", new TextEncoder().encode(body)));
  }
  const res = await fetch(url, {
    method: signer ? "POST" : "GET", headers, body, credentials: "omit", cache: "no-store",
    redirect: "error", signal: AbortSignal.timeout(15000),
  });
  if (!res.ok) throw new HttpError(res.status, path);
  return res.json();
}

function applicationKey(key: string): Uint8Array<ArrayBuffer> {
  const bytes = Uint8Array.from(atob(key.replace(/-/g, "+").replace(/_/g, "/")), c => c.charCodeAt(0));
  if (bytes.length !== 65 || bytes[0] !== 4) throw new Error();
  return bytes;
}

// A changed endpoint, encryption key or VAPID key needs a fresh challenge.
// Never copy a subscription URL or encryption secret into our database.
function fingerprint(sub: PushSubscription, key: PublicKey): string {
  const { endpoint, keys } = sub.toJSON();
  return payloadHash(new TextEncoder().encode(JSON.stringify([endpoint, keys?.auth, keys?.p256dh, key.key])));
}

// A waiting worker may understand push while the active one does not. Ask
// the active worker for this tab's Client.id before enabling the button.
async function clientId(worker: ServiceWorker): Promise<string> {
  const { port1, port2 } = new MessageChannel();
  try {
    return await new Promise((resolve, reject) => {
      const timer = setTimeout(reject, 4000);
      port1.onmessage = e => {
        clearTimeout(timer);
        if (typeof e.data === "string" && e.data) resolve(e.data);
        else reject();
      };
      worker.postMessage("chat-push-client", [port2]);
    });
  } finally { port1.close(); }
}

function failureNote(error: unknown): string {
  if (error instanceof SetupError) return error.message;
  if (error instanceof HttpError) {
    if (error.status === 429) return "Too many attempts. Wait a minute before trying again.";
    if (error.status === 401 || error.status === 403) return "Authorization failed. Check your chat sign-in and retry.";
    if (error.path === "register" && error.status === 502) return "Could not send the setup notification. Try again in a minute.";
    if (error.path === "confirm") return "The relay could not verify the setup notification. Retry to start again.";
    return `Notification request failed (${error.path}, HTTP ${error.status}). Try again.`;
  }
  return "Could not complete notification setup. Check your connection and retry.";
}

export async function registerPush(ctx: PushContext, reg: ServiceWorkerRegistration, key: PublicKey, client: string, previews = true): Promise<Binding & Settings> {
  const installation = crypto.randomUUID();
  const pending = { installation, client, expires: Date.now() + 300000 };
  const owns = () => pushState(indexedDB, s => s.pending?.installation === installation && s.epoch === ctx.epoch);
  let challenge!: (data: { generation: string; challenge: string }) => void;
  const received = new Promise<{ generation: string; challenge: string }>(resolve => { challenge = resolve; });
  const listen = (e: MessageEvent) => {
    if (e.source === reg.active && e.data?.type === "chat-confirm" && e.data.installation === installation) challenge(e.data);
  };
  navigator.serviceWorker.addEventListener("message", listen);
  let timer: ReturnType<typeof setTimeout> | undefined;
  let poll: ReturnType<typeof setTimeout> | undefined;
  let stopped = false;
  try {
    await drainPush(indexedDB);
    const sub = await pushLock("subscription", async () => {
      const claimed = await pushState(indexedDB, s => {
        if (s.epoch !== ctx.epoch || s.active || s.cleanup || (s.pending && s.pending.expires > Date.now())) return false;
        s.pending = pending;
        return true;
      });
      if (!claimed) throw new Error();
      const old = await reg.pushManager.getSubscription();
      if (old) {
        await old.unsubscribe();
        if (await reg.pushManager.getSubscription()) throw new Error();
      }
      return reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: applicationKey(key.key) });
    });
    if (!await owns()) throw new Error();
    const { endpoint, keys } = sub.toJSON();
    if (!endpoint || !keys?.p256dh || !keys.auth) throw new Error();
    const { generation } = await request<{ generation: string }>("register", ctx.signer, ctx.relay, {
      installation, endpoint, p256dh: keys.p256dh, auth: keys.auth, key_id: key.key_id, all_messages: true, previews: key.previews === true && previews, teams: ctx.teams().slice(0, 256),
    });
    // A push can arrive before /register returns or while the app is
    // suspended. Only poll during this attempt; never poll the network.
    const fallback = new Promise<{ generation: string; challenge: string }>((resolve, reject) => {
      const check = async () => {
        try {
          const saved = await pendingProof(indexedDB, installation, client, ctx.epoch);
          if (saved) resolve(saved);
          else if (!stopped) poll = setTimeout(check, 1000);
        } catch { reject(new SetupError("Notification setup expired. Retry to start again.")); }
      };
      void check();
    });
    const proof = await Promise.race([received, fallback, new Promise<never>((_, reject) => {
      timer = setTimeout(() => reject(new SetupError("Setup notification timed out. Keep chat open and retry.")), 60000);
    })]);
    stopped = true;
    clearTimeout(poll);
    clearTimeout(timer);
    if (!generation || proof.generation !== generation || !proof.challenge || !await owns() ||
        pending.expires <= Date.now()) throw new SetupError("Setup notification did not match. Retry to start again.");
    const result = await request<Settings & Pick<Binding, "generation" | "token" | "focus_token">>("confirm", ctx.signer, ctx.relay, { generation, challenge: proof.challenge });
    if (result.generation !== generation || !result.token || !result.focus_token) throw new Error();
    const binding: Binding = {
      generation, owner: ctx.signer.pubkey, token: result.token, focus_token: result.focus_token,
      fingerprint: fingerprint(sub, key), key_id: key.key_id,
      previewSetting: { revision: result.revision, enabled: result.previews === true },
    };
    const accepted = await pushState(indexedDB, s => {
      if (s.pending?.installation !== installation || s.epoch !== ctx.epoch || Notification.permission !== "granted") {
        s.revoke.push({ generation, token: binding.token });
        return false;
      }
      delete s.pending;
      s.active = binding;
      return true;
    });
    if (!accepted) throw new Error();
    announceChange();
    return { ...binding, revision: result.revision, previews: result.previews, default_mode: result.default_mode, modes: result.modes };
  } catch (error) {
    await pushState(indexedDB, s => { if (s.pending?.installation === installation) retire(s); });
    void drainPush(indexedDB).catch(() => {});
    throw error;
  } finally {
    stopped = true;
    clearTimeout(poll);
    clearTimeout(timer);
    navigator.serviceWorker.removeEventListener("message", listen);
  }
}

// A slow blur from tab A must not erase tab B's newer lease.
export async function reportFocus(tab: string, generation: string, team: string | null): Promise<void> {
  await pushLock("focus", async () => {
    const token = await pushState(indexedDB, s => {
      if (s.active?.generation !== generation || (!team && s.focus !== tab)) return;
      s.focus = team ? tab : undefined;
      return s.active.focus_token;
    });
    if (token) await capability("focus", { generation, token, team });
  });
}

function needsHomeScreen(nav: Navigator, standalone: boolean): boolean {
  const ios = /iPhone|iPad|iPod/.test(nav.userAgent) || (nav.platform === "MacIntel" && nav.maxTouchPoints > 1);
  return ios && !standalone;
}

export function supportHint(nav: Navigator, standalone: boolean): string {
  if (needsHomeScreen(nav, standalone)) return "On iOS or iPadOS 16.4+, choose Share → Add to Home Screen. Open Maxplayer from the Home Screen, then choose More options (…) → Notifications → Enable notifications and tap Allow.";
  if (!nav.serviceWorker || typeof Notification === "undefined" || !Notification.requestPermission ||
      typeof PushManager === "undefined" || typeof ServiceWorkerRegistration === "undefined" ||
      !ServiceWorkerRegistration.prototype.showNotification) return "This browser does not support notifications. You can still use chat.";
  return "";
}

export class ChatPush {
  private reg?: ServiceWorkerRegistration;
  private key?: PublicKey;
  private client = "";
  private initialPreviews = true;
  private binding?: Binding;
  private settings?: Settings;
  private unsaved?: { team: string; mode: Mode; initial: boolean };
  private teamsReady?: boolean;
  private busy = false;
  private reload = false;
  private note = "";
  private retry?: () => Promise<void>;
  private channel?: BroadcastChannel;
  private tab = crypto.randomUUID();
  private last: string | null = null;
  private interval?: ReturnType<typeof setInterval>;
  private stopped = false;
  private dialog = h(document, "dialog", { class: "install-guide push-guide", "aria-labelledby": "push-title", onclose: () => this.ctx.closed() });
  readonly button = h(document, "button", { type: "button", id: "push-toggle", class: "push-button", hidden: true, onclick: () => this.show() }, "Notifications");

  readonly guide = h(document, "aside", { class: "push-nudge", hidden: true, "aria-label": "Notification setup" });
  private readonly dismissalKey: string;
  private dismissed = false;

  constructor(private ctx: PushContext) {
    this.dismissalKey = "maxplayer-chat.push-dismissed." + ctx.signer.pubkey;
    const install = needsHomeScreen(navigator, ctx.standalone);
    this.guide.append(
      h(document, "span", {}, install ? "Get team notifications from the Home Screen." : "Get notified about new team messages."),
      h(document, "button", { type: "button", class: "btn sm", onclick: () => this.show() }, "Set up notifications"),
      h(document, "button", { type: "button", class: "push-close", "aria-label": "Dismiss notification guide",
        onclick: () => this.dismissGuide() }, "×"));
    window.addEventListener("storage", this.onStorage);
    document.body.appendChild(this.dialog);
    navigator.serviceWorker?.addEventListener("message", this.message);
    window.addEventListener("pageshow", this.changed);
    window.addEventListener("focus", this.focus);
    window.addEventListener("blur", this.blur);
    window.addEventListener("pagehide", this.blur);
    document.addEventListener("visibilitychange", this.focus);
    if (typeof BroadcastChannel !== "undefined") {
      this.channel = new BroadcastChannel(PUSH_CHANNEL);
      this.channel.onmessage = this.changed;
    }
    this.interval = setInterval(() => this.updateFocus(true), 15000);
    this.run(this.prepare);
  }

  private onStorage = (event: StorageEvent) => {
    if (event.key === this.dismissalKey && event.newValue) this.guide.hidden = this.dismissed = true;
  };

  private dismissGuide(): void {
    this.guide.hidden = this.dismissed = true;
    try { window.localStorage.setItem(this.dismissalKey, "1"); } catch { /* Still hidden in this tab. */ }
  }

  private updateGuide(): void {
    this.guide.hidden = true;
    if (this.dismissed || !this.teamsReady || !this.ctx.current() || this.busy || this.binding ||
        this.retry || this.button.hidden || (typeof Notification !== "undefined" && Notification.permission !== "default")) return;
    if (!this.key && !needsHomeScreen(navigator, this.ctx.standalone)) return;
    try { this.guide.hidden = !!window.localStorage.getItem(this.dismissalKey); } catch { this.guide.hidden = false; }
  }

  stop(): void {
    window.removeEventListener("storage", this.onStorage);
    this.guide.remove();
    this.stopped = true;
    this.blur();
    clearInterval(this.interval);
    this.channel?.close();
    navigator.serviceWorker?.removeEventListener("message", this.message);
    window.removeEventListener("pageshow", this.changed);
    window.removeEventListener("focus", this.focus);
    window.removeEventListener("blur", this.blur);
    window.removeEventListener("pagehide", this.blur);
    document.removeEventListener("visibilitychange", this.focus);
    this.dialog.remove();
  }

  private message = (e: MessageEvent) => {
    if (e.data?.type === "chat-navigate") this.ctx.navigate(e.data.team, e.data.generation);
  };

  private changed = () => {
    void this.checkAccount().catch(() => {});
  };

  private async checkAccount(): Promise<void> {
    const state = await pushState(indexedDB, s => s);
    if (state.epoch !== this.ctx.epoch) return this.ctx.signedOut();
    if (this.binding?.generation !== state.active?.generation) {
      if (this.busy) this.reload = true;
      else this.run(this.prepare);
    }
  }

  private blur = () => this.updateFocus(false, true);
  private focus = () => {
    this.updateGuide();
    this.updateFocus();
  };
  updateFocus(renew = false, clear = false): void {
    if (!this.binding) return;
    const team = !clear && !this.stopped && document.visibilityState === "visible" && document.hasFocus() &&
      this.ctx.atLatest() ? this.ctx.current() ?? null : null;
    if (this.last === team && (!renew || !team)) return;
    this.last = team;
    void reportFocus(this.tab, this.binding.generation, team).catch(() => {});
  }

  private prepare = async () => {
    const state = await pushState(indexedDB, s => s);
    if (state.epoch !== this.ctx.epoch) return this.ctx.signedOut();
    this.binding = state.active;
    this.key = undefined;
    this.unsaved = undefined;
    this.settings = undefined;
    if (this.binding) this.button.hidden = false;
    if (state.pending && state.pending.expires <= Date.now()) {
      await pushState(indexedDB, s => { if (s.pending && s.pending.expires <= Date.now()) retire(s); });
      await drainPush(indexedDB);
    }
    if (this.binding && (this.binding.owner !== this.ctx.signer.pubkey ||
        typeof Notification === "undefined" || Notification.permission !== "granted")) await this.disable();
    const key = await request<PublicKey>("key").catch(error => {
      if (!this.stopped) this.button.hidden = false; // The only way to the dialog's Retry.
      throw error;
    });
    this.button.hidden = !key.enabled && !this.binding;
    if (!key.enabled) {
      this.note = "Notifications are unavailable right now.";
      return;
    }
    const hint = supportHint(navigator, this.ctx.standalone);
    if (hint) { this.note = hint; return; }
    applicationKey(key.key);
    let timer: ReturnType<typeof setTimeout> | undefined;
    const reg = await Promise.race([
      navigator.serviceWorker.ready,
      new Promise<never>((_, reject) => { timer = setTimeout(reject, 10000); }),
    ]).finally(() => clearTimeout(timer));
    if (!reg.active || !reg.pushManager) throw new Error();
    this.client = await clientId(reg.active);
    this.reg = reg;
    this.key = key;
    if (!this.binding) return;
    const sub = await reg.pushManager.getSubscription();
    if (!sub || this.binding.key_id !== key.key_id || this.binding.fingerprint !== fingerprint(sub, key)) {
      await this.disable();
      this.note = "Subscription changed. Enable notifications again.";
      return;
    }
    try {
      this.settings = await this.updateSettings();
    } catch (error) {
      if (!(error instanceof HttpError) || ![404, 410].includes(error.status)) throw error;
      await this.disable();
      this.note = "Subscription expired. Enable notifications again.";
    }
  };

  private async updateSettings(data: object = {}): Promise<Settings> {
    const generation = this.binding!.generation;
    const result = await request<Settings>("settings", this.ctx.signer, this.ctx.relay, { generation, ...data });
    // A queued push can arrive after opt-out. Keep the worker's gate on the
    // binding, and ignore late settings responses from another tab.
    if (typeof result.previews === "boolean" && Number.isSafeInteger(result.revision)) {
      const { previews: enabled, revision } = result;
      await pushState(indexedDB, s => {
        if (s.active?.generation === generation && (s.active.previewSetting?.revision ?? -1) < revision) {
          s.active.previewSetting = { revision, enabled };
        }
      });
    }
    return result;
  }

  private disable = async () => {
    await pushState(indexedDB, s => {
      if (this.binding && s.active?.generation === this.binding.generation) retire(s);
    });
    this.settings = this.binding = this.unsaved = undefined;
    this.last = null;
    announceChange();
    await drainPush(indexedDB);
  };

  teamsDiscovered(complete: boolean): void {
    this.teamsReady = complete;
    this.updateGuide();
    this.render();
  }

  private enable = async () => {
    if (!this.teamsReady) return;
    this.dismissGuide();
    // Synchronous path from the click to requestPermission (Safari user activation).
    if (Notification.permission === "default" && await Notification.requestPermission() !== "granted") return;
    if (Notification.permission !== "granted") return;
    const result = await registerPush(this.ctx, this.reg!, this.key!, this.client, this.initialPreviews);
    this.binding = this.settings = result;
    // Include overflow beyond the relay's 256-team limit and teams opened
    // during confirmation. Never overwrite an existing mode.
    for (const team of this.ctx.teams()) {
      if (this.settings.modes[team]) continue;
      this.unsaved = { team, mode: this.settings.default_mode ?? "all", initial: true };
      await this.save();
    }
    this.note = "Notifications now enabled!";
  };

  opened(): void {
    this.updateGuide();
    this.updateFocus();
    const team = this.ctx.current();
    if (team && this.settings && !this.settings.modes[team] && !this.busy && !this.unsaved && !this.retry) {
      this.change(team, this.settings.default_mode ?? "all", true);
    }
  }

  private change(team: string, mode: Mode, initial = false): void {
    this.unsaved = { team, mode, initial };
    this.run(this.save);
  }

  private save = async () => {
    const { team, mode, initial } = this.unsaved!;
    if (!this.ctx.teams().includes(team)) {
      this.unsaved = undefined;
      this.note = "This team is no longer available.";
      return;
    }
    try {
      // A join on another device may have seeded this team since our last read.
      if (initial && this.settings!.default_mode) {
        this.settings = await this.updateSettings();
        if (this.settings.modes[team]) {
          this.unsaved = undefined;
          return;
        }
      }
      const revision = this.settings!.revision;
      if (!Number.isSafeInteger(revision)) throw new Error();
      this.settings = await this.updateSettings({ team, mode: initial ? this.settings!.default_mode ?? mode : mode, revision });
    } catch (error) {
      if (!(error instanceof HttpError) || error.status !== 409) throw error;
      this.settings = await this.updateSettings();
      // Never overwrite another tab's mute with an automatic default.
      if (!this.settings.modes[team] || (!initial && this.settings.modes[team] !== mode)) throw error;
    }
    if (!this.settings.modes[team]) throw new Error();
    this.unsaved = undefined;
  };

  private refreshDefaults = async () => {
    this.settings = await this.updateSettings();
    this.note = "Settings refreshed. Check them before applying again.";
  };

  private async savePreference(change: { default_mode: Mode } | { apply_all: true } | { previews: boolean }): Promise<void> {
    const revision = this.settings!.revision;
    try {
      const saved = await this.updateSettings({ ...change, revision });
      if (!saved.default_mode || saved.revision !== revision + 1) throw new Error();
      if ("previews" in change && saved.previews !== change.previews) throw new Error();
      this.settings = saved;
      this.note = "previews" in change ? (saved.previews ? "Message previews on." : "Message previews off.") :
        "apply_all" in change ? "Default applied to all teams on this device." : "Default saved for new teams.";
    } catch (error) {
      // A lost response may mean the change already committed. Never replay
      // a bulk overwrite against a newer revision, even on an explicit retry.
      if (error instanceof HttpError && error.status === 409) {
        try { return await this.refreshDefaults(); } catch { /* retry only the read */ }
      }
      this.note = "Could not verify the change. Retry to reload settings.";
      this.retry = this.refreshDefaults;
    }
  }

  private previewPicker(enabled: boolean, change: (enabled: boolean) => void): void {
    const select = h(document, "select", { disabled: this.busy || !!this.unsaved },
      h(document, "option", { value: "off" }, "Off"),
      h(document, "option", { value: "on" }, "On"));
    select.value = enabled ? "on" : "off";
    select.onchange = () => change(select.value === "on");
    this.dialog.append(h(document, "label", { class: "push-team" }, "Message previews", select),
      h(document, "p", {}, "When previews are on, the team, sender and message can appear on your lock screen."));
  }

  private picker(label: string, saved: Mode | undefined, change: (mode: Mode) => void): void {
    const select = h(document, "select", { disabled: this.busy || !!this.unsaved },
      !saved && h(document, "option", { value: "", disabled: true }, "Not enabled for this team"),
      h(document, "option", { value: "all" }, "All messages"),
      h(document, "option", { value: "mentions" }, "Mentions & replies"),
      h(document, "option", { value: "muted" }, "Muted"));
    select.value = saved ?? "";
    select.onchange = () => change(select.value as Mode);
    this.dialog.append(h(document, "label", { class: "push-team" }, label, select));
  }

  private run(task: () => Promise<void>): void {
    if (this.busy || this.stopped) return;
    this.busy = true;
    this.guide.hidden = true;
    this.retry = undefined;
    this.note = "";
    this.render();
    void task().catch(error => {
      this.note = this.unsaved ? "Change not saved. Retry to apply it." :
        failureNote(error);
      this.retry = this.unsaved ? this.save : task;
    }).finally(() => {
      this.busy = false;
      if (this.stopped) return;
      if (this.reload) {
        this.reload = false;
        return this.run(this.prepare);
      }
      this.button.textContent = this.unsaved ? "Notifications · Not saved" : "Notifications";
      this.render();
      this.opened();
    });
  }

  show(): void {
    this.render();
    this.ctx.opening();
    this.dialog.showModal();
  }

  private render(): void {
    const action = (label: string, task: () => Promise<void>, style = "primary") =>
      h(document, "button", { class: "btn " + style, type: "button", disabled: this.busy, onclick: () => this.run(task) }, label);
    const denied = typeof Notification !== "undefined" && Notification.permission === "denied";
    const team = this.ctx.current();
    const setup = this.key && !this.binding && !this.retry && !denied && this.teamsReady &&
      Notification.permission === "default";
    this.dialog.replaceChildren(
      // Start on static text rather than opening with a focused native picker.
      h(document, "div", { class: "push-head" },
        h(document, "h2", { id: "push-title", tabindex: "-1", autofocus: true }, "Notifications"),
        h(document, "button", { class: "push-close", type: "button", "aria-label": "Close", onclick: () => this.dialog.close() }, "×")),
      h(document, "div", { class: "push-device" }, "This device",
        h(document, "strong", { class: this.settings ? "push-on" : "" }, this.settings ? "On" : this.binding ? "Not verified" : "Off")),
      this.binding ? "" : h(document, "p", {}, "Get notified about all messages. You can change this per team."),
      ...(setup ? [h(document, "p", {}, "Choose Enable notifications, then select Allow when your browser asks.")] : []),
      h(document, "p", { role: "status" }, this.busy ? "Please wait…" : denied ?
        "Blocked. Allow notifications in your browser’s site settings and device settings, then reload." : this.note));
    if (this.retry && !denied) this.dialog.append(action("Retry", this.retry));
    if (this.binding) {
      if (this.settings && team) {
        this.picker("This team", this.settings.modes[team], mode => this.change(team, mode));
      }
      if (this.settings?.default_mode) {
        this.picker("Default for new teams", this.settings.default_mode, mode =>
          this.run(() => this.savePreference({ default_mode: mode })));
        const apply = h(document, "button", {
          type: "button", class: "btn secondary", disabled: this.busy || !!this.unsaved,
          onclick: () => {
            const mode = this.settings?.default_mode;
            if (!mode) return;
            const label = { all: "All messages", mentions: "Mentions & replies", muted: "Muted" }[mode];
            if (window.confirm('Replace all team settings on this device with "' + label + '", including individual exceptions?')) {
              this.run(() => this.savePreference({ apply_all: true }));
            }
          },
        }, "Apply default to all teams");
        this.dialog.append(apply);
      }
      if (typeof this.settings?.previews === "boolean") {
        this.previewPicker(this.settings.previews, previews => this.run(() => this.savePreference({ previews })));
      }
      this.dialog.append(action("Disable notifications", this.disable, "push-disable"));
    } else if (this.key && !this.retry && !denied) {
      if (this.key.previews) this.previewPicker(this.initialPreviews, enabled => { this.initialPreviews = enabled; });
      if (this.teamsReady) this.dialog.append(action("Enable notifications", this.enable));
      else this.dialog.append(h(document, "p", {}, this.teamsReady === false ?
        "Could not load all your teams. Reload chat before enabling notifications." : "Loading your teams…"));
    }
  }
}
