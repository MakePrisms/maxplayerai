import { finalizeEvent, generateSecretKey, verifyEvent, type EventTemplate, type Event as NostrEvent } from "nostr-tools/pure";
import { createSeal, createRumor } from "nostr-tools/nip59";
import { v2 } from "nostr-tools/nip44";

const key = /^[a-f0-9]{64}$/;
const hosted = /^https:\/\/([a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)\.communities\.buzz\.xyz\/invite\/v2\.[a-zA-Z0-9_-]{43}$/;

// Only the selected expert's existing marketplace identity may receive
// invites. The reviewed list grants eligibility, never a recipient override.
export function seatFor(list: readonly string[], seller: string): string | null {
  return typeof seller === "string" && key.test(seller)
    && list.filter(entry => entry === seller).length === 1 ? seller : null;
}
export function community(input: string): string | null {
  return hosted.exec(input)?.[1] ?? null;
}

export function sealInvite(seller: string, link: string, now = Math.floor(Date.now() / 1000)) {
  if (!community(link) || typeof seller !== "string" || !key.test(seller)) throw new Error("Invalid Buzz request");
  const sender = generateSecretKey();
  const ephemeral = generateSecretKey();
  try {
    const rumor = createRumor({
      kind: 14, created_at: now, tags: [["p", seller]],
      content: JSON.stringify({ type: "maxplayer.buzz.invite.v1", seller, link, expires: now + 900 }),
    }, sender);
    const seal = createSeal(rumor, sender, seller);
    // nostr-tools backdates outer wraps up to two days, past the daemon’s
    // live subscription cursor. Use Maxplayer's 180-second window instead.
    const key = v2.utils.getConversationKey(ephemeral, seller);
    try {
      const jitter = crypto.getRandomValues(new Uint32Array(1))[0]! % 180;
      return finalizeEvent({
        kind: 1059, created_at: now - jitter, tags: [["p", seller]],
        content: v2.encrypt(JSON.stringify(seal), key),
      }, ephemeral);
    } finally {
      key.fill(0);
    }
  } finally {
    ephemeral.fill(0);
    sender.fill(0);
  }
}

const relay = "wss://relay.maxplayer.ai";
type Signer = { signEvent(template: EventTemplate): Promise<NostrEvent> };
const browserSigner = () => (window as Window & { nostr?: Signer }).nostr;
class SignInError extends Error {}

// The production relay requires NIP-42 from a linked member. The extension
// signs only the relay challenge, not the invitation, link or seller key.
export function publishInvite(event: ReturnType<typeof sealInvite>, signal: AbortSignal,
  connect = () => new WebSocket(relay), provider = browserSigner): Promise<void> {
  return new Promise((resolve, reject) => {
    if (signal.aborted) return reject(new Error("Invite cancelled"));
    const signer = provider();
    if (!signer) return reject(new SignInError());
    const ws = connect();
    let ended = false, sent = false, challenged = false;
    let authId: string | undefined;
    const fail = () => finish(false);
    function finish(ok: boolean) {
      if (ended) return;
      ended = true;
      clearTimeout(timer);
      signal.removeEventListener("abort", fail);
      ws.close();
      if (ok) resolve();
      else reject(sent ? new Error("Relay acceptance unconfirmed") : new SignInError());
    }
    const timer = setTimeout(fail, 60000);
    signal.addEventListener("abort", fail, {once: true});
    async function authenticate(challenge: string) {
      const tags = [["relay", relay], ["challenge", challenge]];
      const created_at = Math.floor(Date.now()/1000);
      const signed = await signer!.signEvent({kind:22242, created_at, content:"", tags:structuredClone(tags)});
      if (ended) return;
      if (signed.kind !== 22242 || signed.created_at !== created_at || signed.content !== ""
          || JSON.stringify(signed.tags) !== JSON.stringify(tags) || !verifyEvent(signed)) return fail();
      authId = signed.id;
      ws.send(JSON.stringify(["AUTH",signed]));
    }
    ws.onmessage = ({ data }) => {
      if (ended) return;
      if (typeof data !== "string" || data.length > 8192) return fail();
      try {
        const ack: unknown = JSON.parse(data);
        if (!Array.isArray(ack)) return;
        if (ack[0] === "AUTH") {
          if (challenged || typeof ack[1] !== "string" || !ack[1] || ack[1].length > 4096) return fail();
          challenged = true;
          void authenticate(ack[1]).catch(fail);
        } else if (ack[0] === "OK" && !sent && authId && ack[1] === authId) {
          if (ack[2] !== true) return fail();
          ws.send(JSON.stringify(["EVENT",event]));
          sent = true;
        } else if (sent && ack[0] === "OK" && ack[1] === event.id) finish(ack[2] === true);
      } catch { fail(); }
    };
    ws.onerror = ws.onclose = fail;
  });
}

export function invitePanel(root: HTMLElement, seats: readonly string[]) {
  const show = root.querySelector<HTMLButtonElement>(".buzz-add")!;
  const box = root.querySelector<HTMLElement>(".buzz-box")!;
  const input = root.querySelector<HTMLInputElement>("input")!;
  const send = root.querySelector<HTMLButtonElement>(".buzz-send")!;
  const status = root.querySelector<HTMLElement>("[role=status]")!;
  const cancel = root.querySelector<HTMLButtonElement>(".buzz-cancel")!;
  let selected: string | null = null;
  let pending: AbortController | null = null;

  function clear() {
    pending?.abort(); pending = null;
    input.value = ""; input.disabled = false; send.disabled = true;
    box.hidden = true; show.hidden = false; status.textContent = "";
  }
  show.onclick = () => {
    if (!selected) return;
    clear(); box.hidden = false; show.hidden = true; input.focus();
  };
  cancel.onclick = () => { clear(); show.focus(); };
  input.oninput = () => {
    const slug = community(input.value.trim());
    send.disabled = !slug;
    status.textContent = slug ? "Community: " + slug + ".communities.buzz.xyz"
      : input.value ? "Use a hosted Buzz v2 invite link, without extra parameters." : "";
  };
  send.onclick = async () => {
    if (pending || !selected || !community(input.value.trim())) return;
    const controller = new AbortController();
    pending = controller;
    send.disabled = true; input.disabled = true;
    status.textContent = "Approve relay sign-in in your Nostr extension…";
    try {
      const wrapped = sealInvite(selected, input.value.trim());
      input.value = "";
      await publishInvite(wrapped, controller.signal);
      if (pending !== controller) return;
      clear();
      status.textContent = "Invite accepted by the relay. Check Buzz for the expert’s arrival.";
    } catch (error) {
      if (pending !== controller) return;
      clear();
      status.textContent = error instanceof SignInError ? "Not sent. Sign in with a Nostr extension linked to Maxplayer." : "Delivery unconfirmed. Check Buzz before sending a new link.";
    }
  };
  window.addEventListener("pagehide", clear);
  return (seller: string | null) => {
    const next = seller ? seatFor(seats, seller) : null;
    if (selected !== next) clear();
    selected = next;
    root.hidden = !selected;
  };
}
