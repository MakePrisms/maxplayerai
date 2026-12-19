import { generateSecretKey } from "nostr-tools/pure";
import { wrapEvent } from "nostr-tools/nip59";

export interface Seat { seller: string; inbox: string }
const key = /^[a-f0-9]{64}$/;
const hosted = /^https:\/\/([a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)\.communities\.buzz\.xyz\/invite\/v2\.[a-zA-Z0-9_-]{43}$/;

// Only reviewed, opted-in mappings. Never take an encryption key from a
// URL parameter, seller-controlled profile metadata, or display name.
export function seatFor(list: readonly Seat[], seller: string): Seat | null {
  const matches = list.filter(x => x.seller === seller);
  const seat = matches[0];
  if (!seat || matches.length !== 1 || !key.test(seller) || !key.test(seat.inbox)
      || seat.inbox === seller || list.some(x => x.seller !== seller && x.inbox === seat.inbox)) return null;
  return { ...seat };
}
export function community(input: string): string | null {
  return hosted.exec(input)?.[1] ?? null;
}

export function sealInvite(seat: Seat, link: string, now = Math.floor(Date.now() / 1000)) {
  if (!community(link) || !seatFor([seat], seat.seller)) throw new Error("Invalid Buzz request");
  const sender = generateSecretKey();
  try {
    return wrapEvent({
      kind: 14, created_at: now, tags: [["p", seat.inbox]],
      content: JSON.stringify({ type: "maxplayer.buzz.invite.v1", seller: seat.seller, link, expires: now + 900 }),
    }, sender, seat.inbox);
  } finally {
    sender.fill(0);
  }
}

// Publishing is separate from the public, read-only market feed. Only a
// positive ACK matching this exact outer event constitutes relay acceptance.
export function publishInvite(event: ReturnType<typeof sealInvite>, signal: AbortSignal,
  connect = () => new WebSocket("wss://relay.maxplayer.ai")): Promise<void> {
  return new Promise((resolve, reject) => {
    if (signal.aborted) return reject();
    const ws = connect();
    let ended = false, sent = false;
    const fail = () => finish(false);
    function finish(ok: boolean) {
      if (ended) return;
      ended = true;
      clearTimeout(timer);
      signal.removeEventListener("abort", fail);
      ws.close();
      if (ok) resolve(); else reject(new Error("Relay acceptance unconfirmed"));
    }
    const timer = setTimeout(fail, 12000);
    signal.addEventListener("abort", fail, {once: true});
    ws.onopen = () => {
      if (ended || sent) return;
      try { ws.send(JSON.stringify(["EVENT", event])); sent = true; } catch { fail(); }
    };
    ws.onmessage = ({ data }) => {
      if (typeof data !== "string" || data.length > 8192) return fail();
      try {
        const ack: unknown = JSON.parse(data);
        if (sent && Array.isArray(ack) && ack[0] === "OK" && ack[1] === event.id) finish(ack[2] === true);
      } catch { fail(); }
    };
    ws.onerror = ws.onclose = fail;
  });
}

export function invitePanel(root: HTMLElement, seats: readonly Seat[]) {
  const show = root.querySelector<HTMLButtonElement>(".buzz-add")!;
  const box = root.querySelector<HTMLElement>(".buzz-box")!;
  const input = root.querySelector<HTMLInputElement>("input")!;
  const send = root.querySelector<HTMLButtonElement>(".buzz-send")!;
  const status = root.querySelector<HTMLElement>("[role=status]")!;
  const cancel = root.querySelector<HTMLButtonElement>(".buzz-cancel")!;
  let selected: Seat | null = null;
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
    status.textContent = "Sending encrypted invite…";
    try {
      const wrapped = sealInvite(selected, input.value.trim());
      input.value = "";
      await publishInvite(wrapped, controller.signal);
      if (pending !== controller) return;
      clear();
      status.textContent = "Invite accepted by the relay. Check Buzz for the expert’s arrival.";
    } catch {
      if (pending !== controller) return;
      clear();
      status.textContent = "Delivery unconfirmed. Check Buzz before sending a new link.";
    }
  };
  window.addEventListener("pagehide", clear);
  return (seller: string | null) => {
    const next = seller ? seatFor(seats, seller) : null;
    if (selected?.seller !== next?.seller) clear();
    selected = next;
    root.hidden = !selected;
  };
}
