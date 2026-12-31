/**
 * The account page (spec §2–§5.5, PR 2a): key, saving it, signup, invite links and the Open panel.
 * Everything is injected through Env so tests can run the real flow against fakes.
 */
import { encode } from "uqr";
import type { WindowNostr } from "nostr-tools/nip07";
import { ApiError, Registration, errorText, type FetchLike, type RelayMember } from "./api.ts";
import { ACCOUNT_PATH, CHAT_PATH, RETURN_KEY, SUPPORT_EMAIL } from "./config.ts";
import { h, clear, type Child } from "./dom.ts";
import { SKIP_STARTER_KEY, PENDING_JOIN_KEY, type HistoryLike, type JoinFragment, type LocationLike } from "./invite.ts";
import { createKey, keyFileName, keyFileText, npubOf, nsecOf, parseKeyFile, parseNsec } from "./keys.ts";
import { looksLikeEmail, normalizeCode, normalizeLabel, normalizeTeamName } from "./label.ts";
import { fetchVersions, privacyUrl, termsUrl, type LegalVersions } from "./legal.ts";
import { newest, profileWithName, relaySelf, signIn, type RelaySession, type SocketFactory } from "./relay.ts";
import { ExtensionError, extensionPubkey, extensionSigner, localSigner, type Signer } from "./signer.ts";
import { accountSkeleton, chatSkeleton } from "./skeleton.ts";
import { hintChat } from "./menu.ts";
import { KeyStore, type StoredKey } from "./store.ts";
import { waitForMembership } from "./wait.ts";

export interface Env {
  doc: Document;
  root: HTMLElement;
  location: LocationLike & { origin: string };
  history: HistoryLike;
  session: Storage;
  local: Storage;
  idb: IDBFactory;
  fetch: FetchLike;
  socket: SocketFactory;
  nostr(): WindowNostr | undefined;
  copy(text: string): Promise<boolean>;
  download(name: string, text: string): void;
  storeCredential(id: string, password: string): Promise<void>;
  sleep(ms: number): Promise<void>;
  confirm(question: string): boolean;
  /** Go to another page on this origin (location.assign). */
  navigate(path: string): void;
  now(): number;
  relayUrl: string;
  registrationUrl: string;
  versionsUrl: string;
}

export const SAVED_THIS_SESSION = "maxplayer-account.saved-this-session";
/** localStorage: the public key whose "Back up your account" banner was dismissed. */
export const BACKUP_DISMISSED = "maxplayer-account.backup-dismissed";
export { relaySelf };
export const KEY_STAYS = "Your key stays in this browser. It is never sent to Maxplayer or anyone else; only signatures made with it are.";
export const NSEC_WARNING = "Anyone who has this secret key can post as you. Never share the text or QR code in a chat or send it to anyone.";

interface SignupDraft { label: string; email: string; versions: LegalVersions }

const LEGACY_ORIGIN = "https://account.maxplayer.ai";

export class App {
  private readonly store: KeyStore;
  private key: StoredKey | null = null;
  private signer: Signer | null = null;
  private api: Registration | null = null;
  private label: string | null = null;
  private relayMember: RelayMember | null = null;
  private joined: { channel: string; name: string | null } | null = null;
  private joinError: string | null = null;
  private inviteBroken = false;
  private screen = 0;
  private draft: SignupDraft | null = null;
  private fromHomepage = false;
  /** Set by Create account and Sign in: once the account is ready, go straight to the chat. */
  private toChat = false;

  constructor(private readonly env: Env, join: JoinFragment) {
    this.store = new KeyStore(env.idb);
    if (join && "token" in join) env.session.setItem(PENDING_JOIN_KEY, join.token);
    if (join && "invalid" in join) this.inviteBroken = true;
  }

  // ---------------------------------------------------------------- rendering

  private el = <K extends keyof HTMLElementTagNameMap>(tag: K, attrs: Parameters<typeof h>[2] = {}, ...c: Child[]) => h(this.env.doc, tag, attrs, ...c);

  /** Replaces the whole screen. Anything shown before (a revealed nsec included) is gone. */
  private show(title: string, ...body: Child[]): number {
    const id = ++this.screen;
    clear(this.env.root);
    this.env.root.className = "";
    this.env.root.appendChild(this.el("section", { class: "card", "aria-labelledby": "screen-title" }, this.el("h1", { id: "screen-title" }, title), ...body));
    this.env.doc.title = title + " · Maxplayer account";
    return id;
  }

  /**
   * A step with nothing to say (loading, checking the account, finishing up): the page's skeleton,
   * the same as index.html's first paint. On the way to /chat (on /, with a key, the chat is where
   * this ends), the chat page's skeleton instead, so the switch shows one placeholder and no text.
   */
  private skeleton(next: "account" | "chat" = this.key && !this.onAccountPage() ? "chat" : "account"): number {
    const id = ++this.screen;
    clear(this.env.root);
    this.env.root.className = next === "chat" ? "chat-root" : "";
    this.env.root.appendChild(next === "chat" ? chatSkeleton(this.env.doc) : accountSkeleton(this.env.doc));
    this.env.doc.title = next === "chat" ? "Chat · Maxplayer" : "Maxplayer account";
    return id;
  }

  private current(id: number): boolean {
    return id === this.screen;
  }

  private p(text: string, cls?: string): HTMLParagraphElement {
    return this.el("p", cls ? { class: cls } : {}, text);
  }

  private errorLine(): HTMLParagraphElement {
    return this.el("p", { class: "error", role: "alert", hidden: true });
  }

  private setError(line: HTMLElement, text: string | null): void {
    line.textContent = text ?? "";
    line.hidden = !text;
  }

  private button(text: string, onclick: () => void, cls = "btn"): HTMLButtonElement {
    return this.el("button", { type: "button", class: cls, onclick }, text);
  }

  /**
   * www's copy box (web/app site.css .copy): the value, and a white Copy button that says Copied for a moment.
   * If the browser refuses, the button says so and the value is selected for a manual copy.
   */
  private copyBox(value: HTMLElement, text: () => string, onCopied: () => void = () => {}): HTMLDivElement {
    const btn = this.el("button", { type: "button", class: "copy-btn", "aria-live": "polite" }, "Copy");
    let clicks = 0;
    btn.onclick = async () => {
      const click = ++clicks;
      const ok = await this.env.copy(text());
      if (!ok) {
        try {
          if (value instanceof HTMLInputElement) value.select();
          else this.env.doc.getSelection()?.selectAllChildren(value);
        } catch {
          // selecting is a convenience; the button text already says what to do
        }
      }
      btn.textContent = ok ? "Copied" : "Select and copy";
      btn.classList.toggle("ok", ok);
      onCopied();
      void this.env.sleep(1800).then(() => {
        if (click !== clicks) return; // a later click owns the label now
        btn.textContent = "Copy";
        btn.classList.remove("ok");
      });
    };
    return this.el("div", { class: "copy" }, value, btn);
  }

  // ---------------------------------------------------------------- start

  async start(): Promise<void> {
    // The homepage sends only a prefill hint, never consent. Discard the
    // fragment before loading keys, fetching terms or making any requests.
    const { location, history } = this.env;
    const entry = location.hash;
    const signup = entry.startsWith("#signup=");
    if (signup || entry === "#signin") history.replaceState(null, "", location.pathname + location.search);
    this.skeleton();
    try {
      this.key = await this.store.load();
    } catch (e) {
      return this.storageRefused(e);
    }
    if (location.origin === LEGACY_ORIGIN && this.onAccountPage() && entry === "#backup") return this.recovery();
    if (!this.key) {
      hintChat(this.env.doc, false);
      if (entry === "#signin") return this.signInScreen();
      if (signup && !this.env.session.getItem(PENDING_JOIN_KEY)) {
        this.fromHomepage = true;
        const email = new URLSearchParams(entry.slice(1)).get("signup") ?? "";
        return this.signupScreen(email.length <= 254 && looksLikeEmail(email) ? email : "");
      }
      return this.welcome();
    }
    if (this.key.type === "local") {
      this.useSigner(localSigner(this.key.secretKey));
      return this.afterKey();
    }
    return this.extensionReturn(this.key.pubkey);
  }

  /** No account lookup, invite redemption or automatic export on a recovery link. */
  private recovery(): void {
    const key = this.key;
    const account = this.el("a", { href: ACCOUNT_PATH }, "Return to account");
    if (!key || key.type === "extension") {
      this.show("Sign in on app.maxplayer.ai",
        this.p(key ? "Use the same Nostr extension and account on app.maxplayer.ai. Your key stays in the extension."
          : "No key found here. Open this page in the browser and profile you used before, or use your existing backup or Nostr extension."),
        account);
      return;
    }
    const pk = localSigner(key.secretKey).pubkey;
    this.show("Back up your account",
      this.p("Check your public key before continuing:"),
      this.el("code", { id: "npub" }, npubOf(pk)),
      this.p("The file contains your secret key. Anyone with it can act as you. Keep it private.", "note warn"),
      this.button("Download backup file", () => this.env.download(keyFileName(pk), keyFileText(key.secretKey)), "btn primary"),
      this.p("Return to app.maxplayer.ai, choose Sign in and select the file. Check that your public key matches before clearing any site data."),
      this.p("Finish active expert sessions on the old site. Read markers and local preferences stay here.", "fine"),
      account);
  }

  private storageRefused(e: unknown): void {
    this.show("This browser cannot keep you signed in", this.p("Your account is kept in this browser's site storage, and the browser refused it (" + String(e) + "). Private windows and some privacy settings do that. Try a normal window."));
  }

  /**
   * Stores the chosen key. The "Saving" screen has no buttons, so nothing else can start until the
   * key is stored and the caller moves on.
   */
  private async commitKey(key: StoredKey): Promise<boolean> {
    this.key = key;
    this.show("Signing in…");
    try {
      await this.store.save(key);
      return true;
    } catch (e) {
      this.key = null;
      this.storageRefused(e);
      return false;
    }
  }

  private useSigner(signer: Signer): void {
    this.signer = signer;
    this.api = new Registration(this.env.registrationUrl, signer, this.env.fetch);
  }

  /** NIP-07 extensions inject window.nostr a moment after load. */
  private async waitForExtension(ms = 1500): Promise<WindowNostr | undefined> {
    for (let waited = 0; ; waited += 100) {
      const n = this.env.nostr();
      if (n || waited >= ms) return n;
      await this.env.sleep(100);
    }
  }

  private async extensionReturn(pubkey: string): Promise<void> {
    const id = this.show("Connecting to your Nostr extension…");
    const nostr = await this.waitForExtension();
    if (!this.current(id)) return;
    if (!nostr) return this.extensionMissing(pubkey, "This page uses the key in your Nostr extension, and no extension answered. Unlock or turn it back on, then try again.");
    let pk: string;
    try {
      pk = await extensionPubkey(nostr);
    } catch (e) {
      if (!this.current(id)) return;
      return this.extensionMissing(pubkey, (e as Error).message);
    }
    if (!this.current(id)) return;
    if (pk !== pubkey) return this.extensionMissing(pubkey, "Your Nostr extension now holds a different key (" + npubOf(pk) + ") than the one this page signed up with. Switch it back, or sign out here to use the new one.");
    this.useSigner(extensionSigner(nostr, pubkey));
    return this.afterKey();
  }

  /** Never silently replaced by a new key (spec §8). */
  private extensionMissing(pubkey: string, why: string): void {
    this.show("Your Nostr extension is needed",
      this.p(why),
      this.p("Key: " + npubOf(pubkey), "mono"),
      this.el("div", { class: "row" },
        this.button("Try again", () => void this.extensionReturn(pubkey)),
        this.button("Sign out of this page", () => void this.forgetKey(), "btn ghost")));
  }

  // ---------------------------------------------------------------- first screen (§3.1)

  /** New or returning: the only question. Keys come up only on Sign in, the one place they are needed. */
  private welcome(): void {
    this.fromHomepage = false;
    this.show("Welcome to Maxplayer",
      this.inviteNote(),
      this.p("Chat with your team and your agents."),
      this.button("Create account", () => void this.signupScreen(), "btn primary"),
      this.button("Sign in", () => this.signInScreen(), "btn"));
  }

  private inviteNote(): Child {
    if (this.inviteBroken) return this.p("That invite link is not complete. Ask for the link again, or copy all of it.", "note warn");
    if (this.env.session.getItem(PENDING_JOIN_KEY)) return this.p("You're joining a team. Create an account or sign in first; it takes a minute.", "note");
    return null;
  }

  /** `id` is the welcome screen: if the person picked another option while the extension was asking, nothing is saved. */
  private async useExtension(err: HTMLElement, id: number): Promise<void> {
    const nostr = this.env.nostr();
    if (!nostr) return this.setError(err, "No Nostr extension found.");
    try {
      const pk = await extensionPubkey(nostr);
      if (!this.current(id) || this.key) return;
      if (!(await this.commitKey({ type: "extension", pubkey: pk }))) return;
      this.useSigner(extensionSigner(nostr, pk));
      this.toChat = true;
      await this.afterKey();
    } catch (e) {
      if (this.current(id)) this.setError(err, e instanceof ExtensionError ? e.message : String(e));
    }
  }

  /**
   * Sign in to an existing account: its secret key (nsec) pasted or from a backup file, or a Nostr
   * extension. The field is a password field, so password managers fill the backup they saved.
   */
  private signInScreen(): void {
    const err = this.errorLine();
    const field = this.el("input", { type: "password", id: "import-nsec", name: "password", autocomplete: "current-password", spellcheck: "false", autocapitalize: "off", placeholder: "nsec1…" });
    const file = this.el("input", { type: "file", id: "import-file", accept: ".txt,text/plain" });
    const use = (r: ReturnType<typeof parseNsec>) => {
      if (!r.ok) return this.setError(err, r.error);
      this.setError(err, null);
      void this.importKey(r.secretKey);
    };
    file.addEventListener("change", async () => {
      const f = file.files?.[0];
      if (!f) return;
      const bytes = new Uint8Array(await f.arrayBuffer());
      if (this.current(id)) use(parseKeyFile(bytes));
    });
    const form = this.el("form", { method: "post", class: "stack", autocomplete: "on" },
      this.el("label", { for: "import-nsec" }, "Secret key"),
      field,
      this.el("button", { type: "submit", class: "btn primary" }, "Sign in"));
    form.addEventListener("submit", (ev) => {
      ev.preventDefault();
      use(parseNsec(field.value));
    });
    const extSlot = this.el("div", { class: "stack", hidden: true });
    const id = this.show("Sign in",
      this.inviteNote(),
      this.p("Use the secret key you backed up: paste it, let your password manager fill it in, or choose your backup file."),
      form,
      this.el("label", { for: "import-file" }, "Or choose your backup file"),
      file,
      err,
      extSlot,
      this.button("Back", () => this.welcome()));
    this.importKey = async (sk: Uint8Array) => {
      if (!this.current(id) || this.key) return;
      field.value = "";
      // An imported key is already saved somewhere: the person just pasted it from there.
      if (!(await this.commitKey({ type: "local", secretKey: sk, savedAt: this.env.now() }))) return;
      this.useSigner(localSigner(sk));
      this.toChat = true;
      await this.afterKey();
    };
    const extButton = () => {
      extSlot.hidden = false;
      extSlot.append(this.el("button", { type: "button", class: "btn", "data-ext": true, onclick: () => void this.useExtension(err, id) }, "Use my Nostr extension"));
    };
    if (this.env.nostr()) extButton();
    else {
      // An extension that injects late still gets its button.
      void this.waitForExtension().then((n) => {
        if (n && this.current(id)) extButton();
      });
    }
  }

  private importKey: (sk: Uint8Array) => Promise<void> = async () => {};

  // ---------------------------------------------------------------- saving (§3.2)

  /**
   * The three ways to back up a local key. Any one of them counts: the backup banner goes away
   * and sign out is allowed for this session.
   */
  private backupScreen(back: () => void): void {
    if (this.key?.type !== "local") return back();
    const sk = this.key.secretKey;
    const pk = this.signer!.pubkey;
    const onSaved = () => this.markBackedUp();
    this.show("Back up your account",
      this.p("Your account lives in this browser. Keep a backup so you can sign in on another device, or again here if this browser's data is cleared. Any one of these works:"),
      this.passwordManagerForm(pk, sk, onSaved),
      this.el("div", { class: "opt" },
        this.el("h2", {}, "Download a backup file"),
        this.button("Download " + keyFileName(pk), () => {
          this.env.download(keyFileName(pk), keyFileText(sk));
          onSaved();
        })),
      this.el("div", { class: "opt" }, this.el("h2", {}, "Copy or scan your secret key"), this.showNsec(sk, onSaved)),
      this.button("Done", back));
  }

  /**
   * Any backup action (password manager, file, revealing the nsec): sign out is allowed this
   * session, the key is marked saved so the banner stays away after a reload, and the banner on
   * this screen goes now.
   */
  private markBackedUp(): void {
    this.env.session.setItem(SAVED_THIS_SESSION, "1");
    if (this.key?.type === "local" && this.key.savedAt === null) {
      const at = this.env.now();
      this.key = { ...this.key, savedAt: at };
      void this.store.markSaved(at).catch(() => {});
    }
    this.env.root.querySelector("#backup-banner")?.remove();
  }

  /** On the account page and Settings while a local key has no backup, until dismissed. */
  private backupBanner(here: () => void): Child {
    if (this.key?.type !== "local" || this.key.savedAt !== null) return null;
    const pk = this.signer!.pubkey;
    if (this.env.local.getItem(BACKUP_DISMISSED) === pk) return null;
    const box: HTMLElement = this.el("div", { class: "note warn backup", id: "backup-banner" },
      this.el("p", {}, this.el("b", {}, "Back up your account."), " It lives only in this browser: if the browser's data is cleared without a backup, the account is gone."),
      this.el("div", { class: "row" },
        this.button("Back up now", () => this.backupScreen(here), "btn primary"),
        this.button("Dismiss", () => {
          this.env.local.setItem(BACKUP_DISMISSED, pk);
          box.remove();
        })));
    return box;
  }

  /**
   * A real form so browser and third-party password managers offer to save the npub/nsec pair.
   * It has no action and its submit handler always calls preventDefault, so it never navigates and
   * the nsec never lands in a URL, the history or a server log. It is removed after the submit,
   * which some managers wait for before they offer to save.
   */
  private passwordManagerForm(pk: string, sk: Uint8Array, onSaved: () => void): HTMLElement {
    const box = this.el("div", { class: "opt" }, this.el("h2", {}, "Save to password manager"));
    const npub = npubOf(pk);
    const form = this.el("form", { method: "post", id: "pm-form", class: "stack", autocomplete: "on" },
      this.el("label", { for: "pm-user" }, "Account (your public key)"),
      this.el("input", { type: "text", id: "pm-user", name: "username", autocomplete: "username", readonly: true, value: npub }),
      this.el("label", { for: "pm-pass" }, "Key (your nsec)"),
      this.el("input", { type: "password", id: "pm-pass", name: "password", autocomplete: "new-password", readonly: true, value: nsecOf(sk) }),
      this.el("button", { type: "submit", class: "btn" }, "Save to password manager"));
    form.addEventListener("submit", (ev) => {
      ev.preventDefault();
      void this.env.storeCredential(npub, nsecOf(sk)).catch(() => {});
      form.remove();
      box.append(this.p("If your browser or password manager offered to save it, accept. If nothing appeared, use one of the other ways too: this page cannot see whether it was saved.", "note"));
      onSaved();
    });
    box.append(form, this.p("A password manager that syncs to the cloud keeps the key there too.", "fine"));
    return box;
  }

  /** Reveal-on-click. Leaving the screen removes it with everything else (show() clears the root). */
  private showNsec(sk: Uint8Array, onShown: () => void = () => this.env.session.setItem(SAVED_THIS_SESSION, "1")): HTMLElement {
    const box = this.el("div", { class: "nsec" });
    const reveal = (content: HTMLElement) => {
      box.replaceChildren(
        this.p(NSEC_WARNING, "warn"),
        content,
        this.button("Hide", () => box.replaceChildren(actions), "btn ghost"));
      onShown();
    };
    const actions = this.el("div", { class: "row" },
      this.button("Show nsec", () => {
        const field = this.el("input", { type: "text", id: "nsec-field", readonly: true, value: nsecOf(sk), spellcheck: "false", "aria-label": "Your nsec" });
        reveal(this.copyBox(field, () => field.value, onShown));
      }),
      this.button("Show as QR code", () => {
        const canvas = this.el("canvas", { role: "img", "aria-label": "Your nsec as a QR code" });
        const ctx = canvas.getContext("2d");
        if (!ctx) {
          box.replaceChildren(actions, this.p("Cannot display the QR code. Use Show nsec instead.", "warn"));
          return;
        }
        // Four clear modules on each side and whole pixels per module for phone cameras.
        const { size, data } = encode(nsecOf(sk), { ecc: "M", border: 4 });
        const scale = 6;
        canvas.width = canvas.height = size * scale;
        ctx.fillStyle = "white";
        ctx.fillRect(0, 0, canvas.width, canvas.height);
        ctx.fillStyle = "black";
        data.forEach((row, y) => row.forEach((dark, x) => {
          if (dark) ctx.fillRect(x * scale, y * scale, scale, scale);
        }));
        reveal(canvas);
      }));
    box.append(actions);
    return box;
  }

  // ---------------------------------------------------------------- signup (§4)

  private async afterKey(): Promise<void> {
    const id = this.skeleton();
    let status;
    try {
      status = await this.api!.status();
    } catch (e) {
      if (!this.current(id)) return;
      return this.retryScreen("Could not check your account", errorText(e), () => void this.afterKey());
    }
    if (!this.current(id)) return;
    if (!status.registered) {
      hintChat(this.env.doc, false);
      return this.signupScreen();
    }
    this.label = status.label;
    this.relayMember = status.relay_member;
    if (status.relay_member === "added") return this.finish(false);
    return this.finishing();
  }

  private async signupScreen(prefill = ""): Promise<void> {
    const id = this.skeleton("account");
    let versions: LegalVersions;
    try {
      versions = await fetchVersions(this.env.versionsUrl, this.env.fetch);
    } catch (e) {
      if (!this.current(id)) return;
      return this.retryScreen("Could not load the Terms", errorText(e), () => void this.signupScreen(prefill));
    }
    if (!this.current(id)) return;
    const err = this.errorLine();
    const name = this.el("input", { type: "text", id: "su-name", name: "nickname", autocomplete: "nickname", maxlength: 64, required: true, value: this.draft?.label ?? "" });
    // Only the initial homepage handoff supplies a destination. Blank signup and
    // “Change email or name” from verification still need an editable address.
    const destination = prefill.trim();
    const email = destination ? null : this.el("input", { type: "email", id: "su-email", name: "email", autocomplete: "email", required: true, value: this.draft?.email ?? "" });
    const agree = this.el("input", { type: "checkbox", id: "su-terms", required: true });
    const submit = this.el("button", { type: "submit", class: "btn primary" }, this.fromHomepage ? "Send code" : "Create account");
    // No key yet on Create account: it is made when the form is sent. A key that is here already
    // (signed in, or a reload during signup) had no account when this form opened, so Back forgets
    // it, after asking once more: a code confirmed meanwhile (another tab, a late answer) made it one.
    const back = this.button("Back", async () => {
      if (!this.key) return this.welcome();
      // Both buttons wait for the answer: a Create account sent meanwhile would lose its key to Back.
      back.disabled = true;
      submit.disabled = true;
      let registered: boolean;
      try {
        registered = (await this.api!.status()).registered;
      } catch (e) {
        back.disabled = false;
        submit.disabled = false;
        if (this.current(formId)) this.setError(err, errorText(e));
        return;
      }
      if (!this.current(formId)) return;
      if (registered) return void this.afterKey();
      return void this.forgetKey();
    });
    const note = destination ? this.el("p", { id: "su-destination", class: "fine" },
      "We’ll send a 6-digit code to ", this.el("bdi", { dir: "ltr" }, destination), ".") : null;
    if (note) submit.setAttribute("aria-describedby", note.id);
    const form = this.el("form", { method: "post", class: "stack", novalidate: true },
      this.el("label", { for: "su-name" }, "Your display name"),
      name,
      this.p("Your teams see this name.", "hint"),
      email && this.el("label", { for: "su-email" }, "Email"),
      email,
      email && this.p("We'll send you a 6-digit code. Your teams never see your email.", "hint"),
      // The text is one span: label.check is a flex row, and loose text nodes would each get its gap.
      this.el("label", { for: "su-terms", class: "check" }, agree, this.el("span", {}, "I agree to the ",
        this.el("a", { href: termsUrl(versions), target: "_blank", rel: "noopener noreferrer" }, "Terms of Service"), " and ",
        this.el("a", { href: privacyUrl(versions), target: "_blank", rel: "noopener noreferrer" }, "Privacy Policy"), ".")),
      submit, note, err);
    form.addEventListener("submit", async (ev) => {
      ev.preventDefault();
      if (submit.disabled) return;
      const label = normalizeLabel(name.value);
      if (!label) return this.setError(err, "Use 1–64 letters, digits, spaces, dots, underscores or dashes for your name.");
      const address = email ? email.value.trim() : destination;
      if (!looksLikeEmail(address)) return this.setError(err, "That email address does not look right.");
      if (!agree.checked) return this.setError(err, "Agree to the Terms of Service and Privacy Policy to continue.");
      this.setError(err, null);
      submit.disabled = true;
      back.disabled = true;
      const draft = { label, email: address, versions };
      if (!this.key) {
        const sk = createKey();
        const key: StoredKey = { type: "local", secretKey: sk, savedAt: null };
        try {
          await this.store.save(key);
        } catch (e) {
          return this.storageRefused(e);
        }
        this.key = key;
        this.useSigner(localSigner(sk));
        this.toChat = true;
      }
      try {
        await this.api!.linkRequest({ email: draft.email, label, terms_version: versions.terms, privacy_version: versions.privacy });
      } catch (e) {
        submit.disabled = false;
        back.disabled = false;
        if (this.current(formId)) this.setError(err, errorText(e));
        return;
      }
      // The person may have opened Settings (or signed out) while the request was out.
      if (!this.current(formId)) return;
      this.draft = draft;
      this.codeScreen();
    });
    const formId = this.show("Create your account",
      this.inviteNote(),
      form,
      back);
  }

  /** Same controls and submit path; group the field and action like the homepage. */
  private styleEntry(form: HTMLFormElement, field: HTMLInputElement, action: HTMLButtonElement, placeholder: string): void {
    form.classList.add("home-entry");
    const label = form.querySelector('label[for="' + field.id + '"]')!;
    label.classList.add("sr-only");
    field.placeholder = placeholder;
    const line = this.el("div", { class: "entry-line" }, field, action);
    label.after(line);
  }

  private codeScreen(): void {
    const d = this.draft!;
    const err = this.errorLine();
    const code = this.el("input", { type: "text", id: "su-code", name: "one-time-code", inputmode: "numeric", autocomplete: "one-time-code", maxlength: 7, required: true });
    const submit = this.el("button", { type: "submit", class: "btn primary" }, "Confirm");
    const form = this.el("form", { method: "post", class: "stack", novalidate: true },
      this.el("label", { for: "su-code" }, "6-digit code"), code, submit, err);
    form.addEventListener("submit", async (ev) => {
      ev.preventDefault();
      const c = normalizeCode(code.value);
      if (!c) return this.setError(err, "The code is 6 digits.");
      submit.disabled = true;
      let linked;
      try {
        linked = await this.api!.linkConfirm(c);
      } catch (e) {
        submit.disabled = false;
        if (!this.current(codeId)) return;
        if (e instanceof ApiError && (e.code === "code_expired" || e.code === "too_many_attempts" || e.code === "no_pending_code")) {
          this.setError(err, errorText(e) + " Send a new code.");
        } else this.setError(err, errorText(e));
        return;
      }
      this.label = linked.label;
      this.relayMember = linked.relay_member;
      // Linked either way; if the person left this screen, their next screen picks it up from /account/status.
      if (!this.current(codeId)) return;
      if (this.relayMember === "added") await this.finish(false);
      else await this.finishing();
    });
    const resendErr = this.errorLine();
    if (this.fromHomepage) {
      submit.textContent = "Verify email";
      this.styleEntry(form, code, submit, "6-digit code");
    }
    const codeId = this.show("Check your email",
      this.p("We sent a 6-digit code to " + d.email + ". Enter it here."),
      form,
      this.el("div", { class: "row" },
        this.el("button", { type: "button", class: "btn", id: "resend", onclick: async (ev: Event) => {
          const btn = ev.currentTarget as HTMLButtonElement;
          if (btn.disabled) return;
          btn.disabled = true;
          try {
            await this.api!.linkRequest({ email: d.email, label: d.label, terms_version: d.versions.terms, privacy_version: d.versions.privacy });
            if (this.current(codeId)) this.setError(resendErr, "A new code is on its way.");
          } catch (e) {
            if (this.current(codeId)) this.setError(resendErr, errorText(e));
          } finally {
            btn.disabled = false;
          }
        } }, "Send a new code"),
        this.button("Change email or name", () => void this.signupScreen())),
      resendErr);
  }

  /** §4 step 4: wait until the relay accepts the key. */
  private async finishing(): Promise<void> {
    const id = this.show("Setting up your account…", this.p("This usually takes a few seconds."), this.el("div", { class: "spinner", "aria-hidden": "true" }));
    let session: RelaySession | null = null;
    const outcome = await waitForMembership({
      status: async () => {
        const s = await this.api!.status();
        return s.registered ? s.relay_member : "unknown";
      },
      trySignIn: async () => {
        const r = await signIn(this.env.relayUrl, this.signer!, this.env.socket);
        if (r.ok) session = r.session;
        return r.ok;
      },
      sleep: (ms) => this.env.sleep(ms),
      now: () => this.env.now(),
    });
    if (!this.current(id)) {
      (session as RelaySession | null)?.close();
      return;
    }
    if (outcome.state === "added") {
      // The relay took the key (it accepted the sign-in, or the service has the add on record).
      this.relayMember = "added";
      return this.finish(true, session);
    }
    if (outcome.state === "pending") {
      const again = this.show("Setting up your account…",
        this.p("This is taking longer than usual. This page keeps trying; you can leave it open."),
        this.el("div", { class: "spinner", "aria-hidden": "true" }));
      await this.env.sleep(15_000);
      if (this.current(again)) return this.finishing();
      return;
    }
    this.show("Setup did not finish",
      this.p("Your account was created, but the chat server has no record of it, so waiting will not fix it. Write to " + SUPPORT_EMAIL + " with your account ID:"),
      this.p(npubOf(this.signer!.pubkey), "mono"),
      this.button("Try again", () => void this.finishing()));
  }

  /** Name (kind 0), then the pending invite, then the Open panel. */
  private async finish(waited: boolean, session: RelaySession | null = null): Promise<void> {
    const id = this.skeleton();
    if (!session && (waited || this.label)) {
      const r = await signIn(this.env.relayUrl, this.signer!, this.env.socket);
      if (r.ok) session = r.session;
    }
    // Carry only the public label through the redirect, even if kind 0 is not yet visible.
    if (this.label && this.current(id)) this.env.session.setItem("maxplayer-label:" + this.signer!.pubkey, this.label);
    if (session && this.label) {
      try {
        const mine = await session.query([{ kinds: [0], authors: [this.signer!.pubkey], limit: 1 }], 5000);
        const tmpl = profileWithName(newest(mine.filter((e) => e.pubkey === this.signer!.pubkey)), this.label);
        if (tmpl) await session.publish(this.signer!, tmpl, 5000);
      } catch {
        /* best effort, like the CLI: the name can be set later */
      }
    }
    const token = this.env.session.getItem(PENDING_JOIN_KEY);
    if (token || this.inviteBroken) this.env.session.setItem(SKIP_STARTER_KEY, this.signer!.pubkey);
    if (token && this.current(id)) {
      try {
        const joined = await this.api!.teamJoin(token);
        this.env.session.removeItem(PENDING_JOIN_KEY);
        this.joined = { channel: joined.channel, name: null };
        this.joinError = null;
        // The name is for the panel; the chat shows its own.
        if (session && !this.toChat) this.joined.name = await teamName(session, joined.channel, this.env).catch(() => null);
      } catch (e) {
        if (e instanceof ApiError && ["invite_expired", "invite_revoked", "invalid_invite"].includes(e.code)) this.env.session.removeItem(PENDING_JOIN_KEY);
        this.joinError = errorText(e);
      }
    }
    session?.close();
    if (!this.current(id)) return;
    // Straight to the chat: the default on /, and always just after Create account or Sign in.
    // Not when joining a team failed (the panel says why), nor while the relay is still adding the
    // key (the chat would send the person straight back). /account stays on the account page.
    const relayReady = this.relayMember === null || this.relayMember === "added";
    hintChat(this.env.doc, relayReady);
    if ((this.toChat || !this.onAccountPage()) && !this.joinError && relayReady) {
      this.toChat = false;
      this.env.session.removeItem(RETURN_KEY);
      this.skeleton("chat");
      return this.env.navigate(this.joined ? CHAT_PATH + "#" + this.joined.channel : CHAT_PATH);
    }
    this.openPanel();
  }

  // ---------------------------------------------------------------- Open panel (§2, §5.4)

  private openPanel(): void {
    // Sent here by /chat (no key, or not linked yet): go back now that the key is linked. Not
    // while the relay is still adding it, or /chat would send the person straight back.
    if (this.env.session.getItem(RETURN_KEY) === CHAT_PATH && (this.relayMember === null || this.relayMember === "added")) {
      this.env.session.removeItem(RETURN_KEY);
      this.skeleton("chat");
      return this.env.navigate(CHAT_PATH);
    }
    const npub = npubOf(this.signer!.pubkey);
    const retryJoin = this.env.session.getItem(PENDING_JOIN_KEY);
    this.show(this.label || "Account",
      this.joined ? this.el("div", { class: "note ok" }, "You joined ", this.el("b", {}, this.joined.name ?? "the team"), ". Open it below.") : null,
      this.joinError ? this.el("div", { class: "note warn", role: "alert" }, "Joining the team did not work: " + this.joinError,
        retryJoin ? this.button("Try again", () => void this.finish(false), "btn ghost") : null) : null,
      this.relayMember && this.relayMember !== "added" ? this.p("Your account is still being set up. The chat opens once it is ready.", "note") : null,
      this.el("div", { class: "opt" },
        this.el("h2", {}, "Open web chat"),
        this.p("Chat with your teams here in the browser. Nothing to install."),
        this.el("a", { class: "btn primary", href: this.joined ? CHAT_PATH + "#" + this.joined.channel : CHAT_PATH, id: "open-chat" }, "Open web chat")),
      this.el("div", { class: "opt" },
        this.el("h2", {}, "Your public key"),
        this.p("Someone can add you to a team with: maxplayer team invite <team> " + npub, "fine"),
        this.copyBox(this.el("code", { id: "npub" }, npub), () => npub)),
      this.button("Settings", () => this.settings()),
      this.backupBanner(() => this.openPanel()));
  }

  // ---------------------------------------------------------------- settings

  private settings(): void {
    const err = this.errorLine();
    const savedNow = this.env.session.getItem(SAVED_THIS_SESSION) === "1";
    const local = this.key?.type === "local" ? this.key.secretKey : null;
    this.show("Settings",
      local
        ? this.el("div", { class: "opt" }, this.el("h2", {}, "Backup"), this.button("Back up your account", () => this.backupScreen(() => this.settings())),
            this.showNsec(local, () => {
              this.markBackedUp();
              const out = this.env.root.querySelector<HTMLButtonElement>("#sign-out");
              if (out) out.disabled = false;
              this.env.root.querySelector("#sign-out-hint")?.remove();
            }))
        : this.p("Your Nostr extension holds your key. There is nothing to save here.", "note"),
      this.el("div", { class: "opt" },
        this.el("h2", {}, "Sign out"),
        local && !savedNow ? this.el("p", { class: "fine", id: "sign-out-hint" }, "Back up your account first: signing out removes it from this browser.") : null,
        this.el("button", { type: "button", class: "btn danger", id: "sign-out", disabled: !!local && !savedNow, onclick: () => {
          if (!this.env.confirm("Sign out? This browser forgets the key.")) return;
          void this.signOut(err);
        } }, "Sign out")),
      err,
      this.button("Back", () => (this.label ? this.openPanel() : void this.afterKey())),
      this.backupBanner(() => this.settings()));
  }

  private async signOut(err: HTMLElement): Promise<void> {
    if (this.key?.type === "local" && this.env.session.getItem(SAVED_THIS_SESSION) !== "1") {
      return this.setError(err, "Back up your account first, then sign out.");
    }
    return this.forgetKey();
  }

  /** Like commitKey: no buttons while the key is deleted, so no screen can start over a half sign-out. */
  private async forgetKey(): Promise<void> {
    this.show("Signing out…");
    for (let i = this.env.session.length - 1; i >= 0; i--) {
      const key = this.env.session.key(i);
      if (key?.startsWith("maxplayer-connect:") || key?.startsWith("maxplayer-draft:")) this.env.session.removeItem(key);
    }
    // Experts added in the chat and their private session jobs (questions and answers included).
    for (let i = this.env.local.length - 1; i >= 0; i--) {
      const key = this.env.local.key(i);
      if (key?.startsWith("chat.last.") || key?.startsWith("maxplayer-expert:") || key?.startsWith("maxplayer-chat.experts:")) this.env.local.removeItem(key);
    }
    // Never seed the next account’s notification preferences from this one.
    this.env.local.removeItem("maxplayer-chat.opened");
    await this.store.clear();
    hintChat(this.env.doc, false);
    this.reset();
    this.welcome();
  }

  private onAccountPage(): boolean {
    return this.env.location.pathname.replace(/\/+$/, "") === ACCOUNT_PATH;
  }

  private reset(): void {
    this.key = null;
    this.signer = null;
    this.api = null;
    this.label = null;
    this.relayMember = null;
    this.joined = null;
    this.joinError = null;
    this.draft = null;
    this.toChat = false;
  }

  private retryScreen(title: string, why: string, retry: () => void): void {
    this.show(title, this.p(why), this.button("Try again", retry));
  }
}

/** The team's name from its kind 39000, trusted only when the relay's own key (NIP-11 self) signed it. */
export async function teamName(session: RelaySession, channel: string, env: Pick<Env, "fetch" | "relayUrl">): Promise<string | null> {
  const self = await relaySelf(env.relayUrl, env.fetch);
  if (!self) return null;
  const evs = await session.query([{ kinds: [39000], "#d": [channel], authors: [self] }], 5000);
  // A team is a private channel: `team join` refuses a 39000 without the `private` tag (spec §5.2).
  const ev = newest(evs.filter((e) => e.pubkey === self && e.tags.some((t) => t[0] === "d" && t[1] === channel)));
  if (!ev || !ev.tags.some((t) => t[0] === "private")) return null;
  const name = ev?.tags.find((t) => t[0] === "name")?.[1];
  // The same rule `maxplayer team` applies to a team name (team_name in maxplayer-team).
  return typeof name === "string" ? normalizeTeamName(name) : null;
}

