import { finalizeEvent, generateSecretKey } from "nostr-tools/pure";
import { createSeal, createRumor } from "nostr-tools/nip59";
import { v2 } from "nostr-tools/nip44";

const key = /^[a-f0-9]{64}$/;
// Buzz's own hosting or a community on its own domain. No ports, IP addresses or names that only work on one network:
// the expert refuses those too, and also a name that turns out to lead to a private address.
const invite = /^https:\/\/((?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+(?!(?:local|localhost|internal)\/)(?:xn--[a-z0-9-]{0,58}[a-z0-9]|[a-z]{2,63}))\/invite\/v2\.[a-zA-Z0-9_-]{43}$/;

/** The address of the community an invite link leads to, or null if it is not one. */
export function community(input: string): string | null {
  const host = invite.exec(input)?.[1];
  return host && host.length <= 253 ? host : null;
}

export function sealInvite(seller: string, link: string, now = Math.floor(Date.now() / 1000)) {
  if (!community(link) || typeof seller !== "string" || !key.test(seller)) throw new Error("Invalid Buzz request");
  return wrapForSeller(seller, JSON.stringify({
    type: "maxplayer.buzz.invite.v1", seller, link, expires: now + 900,
  }), now);
}

export function wrapForSeller(seller: string, content: string, now: number) {
  const sender = generateSecretKey();
  const ephemeral = generateSecretKey();
  try {
    const rumor = createRumor({
      kind: 14, created_at: now, tags: [["p", seller]],
      content,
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

// The browser encrypts locally. Only the server authenticates to the relay.
export async function publishInvite(event: ReturnType<typeof sealInvite>, signal: AbortSignal,
  post: typeof fetch = fetch): Promise<void> {
  if (signal.aborted) throw new Error("Invite cancelled");
  const response = await post("/api/buzz-invite", {
    method: "POST", mode: "same-origin", redirect: "error", credentials: "omit",
    cache: "no-store", headers: {"Content-Type":"application/json"},
    signal: AbortSignal.any([signal, AbortSignal.timeout(20000)]),
    body: JSON.stringify(event),
  });
  if (response.status !== 202 || (await response.json())?.id !== event.id)
    throw new Error("Delivery unconfirmed");
}

export function invitePanel(root: HTMLElement) {
  const input = root.querySelector<HTMLInputElement>("input")!;
  const send = root.querySelector<HTMLButtonElement>(".buzz-send")!;
  const status = root.querySelector<HTMLElement>("[role=status]")!;
  let selected: string | null = null;
  let pending: AbortController | null = null;

  function say(text: string, tone = "") { status.textContent = text; status.dataset.tone = tone; }
  function clear() {
    pending?.abort(); pending = null;
    input.value = ""; input.disabled = false; send.disabled = true;
    say("");
  }
  input.oninput = () => {
    const host = community(input.value.trim());
    send.disabled = !host;
    say(host ? "Joins " + host
      : input.value ? "That is not a Buzz invite link. It looks like https://name.communities.buzz.xyz/invite/v2.…" : "");
  };
  send.onclick = async () => {
    if (pending || !selected || !community(input.value.trim())) return;
    const host = community(input.value.trim());
    const controller = new AbortController();
    pending = controller;
    send.disabled = true; input.disabled = true;
    say("Sending…");
    try {
      const wrapped = sealInvite(selected, input.value.trim());
      input.value = "";
      await publishInvite(wrapped, controller.signal);
      if (pending !== controller) return;
      clear();
      say("Sent. It should appear in " + host + " within a minute. If not, try again with a new link.", "ok");
    } catch {
      if (pending !== controller) return;
      clear();
      say("That may not have arrived. Check your community, and if the expert is not there, try again with a new link.");
    }
  };
  window.addEventListener("pagehide", clear);
  // known: whether the page can say right now if this expert takes invites. While it cannot, the panel is left as it
  // is for the same expert and hidden for any other.
  return (seller: string | null, known = true) => {
    if (!known && selected && seller === selected) return;
    const next = known && seller && key.test(seller) ? seller : null;
    if (selected !== next) clear();
    selected = next;
    root.hidden = !selected;
  };
}
