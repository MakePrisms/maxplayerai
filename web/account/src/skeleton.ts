/**
 * Placeholders while a page loads: grey shapes where the content will be, and no "Loading…" text
 * (bob, 2026-12-11). index.html and chat.html start with the same markup, so the first paint, the
 * script's first screen and every in-between step look the same (test/skeleton.test.ts checks).
 */
import { h } from "./dom.ts";

function bar(doc: Document, cls: string): HTMLDivElement {
  return h(doc, "div", { class: "sk " + cls });
}

/** For screen readers only: the shapes themselves are hidden from them. */
function status(doc: Document, what: string): HTMLParagraphElement {
  return h(doc, "p", { class: "sr-only", role: "status" }, what);
}

/** The account page while it loads: a card shaped like the account panel. */
export function accountSkeleton(doc: Document): HTMLElement {
  return h(doc, "section", { class: "card skel", "aria-busy": "true" },
    status(doc, "Loading your account"),
    h(doc, "div", { class: "sk-group", "aria-hidden": "true" },
      bar(doc, "sk-h"), bar(doc, "sk-p"), bar(doc, "sk-p sk-w70"), bar(doc, "sk-btn"), bar(doc, "sk-p sk-w50"), bar(doc, "sk-btn")));
}

/** Team rows in the sidebar before the teams are known. */
export function teamRowsSkeleton(doc: Document): HTMLElement {
  return h(doc, "div", { class: "sk-list", "aria-hidden": "true" }, bar(doc, "sk-row"));
}

/** Same five slots as the finished invite. Never show a partially usable card. */
export function inviteSkeleton(doc: Document): HTMLElement {
  return h(doc, "div", { class: "connect-frame sk-invite", "aria-hidden": "true" },
    bar(doc, "sk-invite-title"), bar(doc, "sk-invite-hint"), bar(doc, "invite-box"),
    bar(doc, "sk-btn"), h(doc, "div", { class: "sk-invite-note" }, bar(doc, "sk-w90"), bar(doc, "sk-w60")));
}

export const EXPERT_OFFER_COPY = "Work with a frontier expert to plan a trip, build an app, or get a second opinion on your code or research.";

/** Reserve exactly the lines the expert description will wrap onto, even with larger text. */
export function starterSkeleton(doc: Document, showExpert = true): HTMLElement[] {
  const invite = inviteSkeleton(doc);
  if (!showExpert) return [invite];
  return [invite, h(doc, "div", { class: "connect-frame sk-expert", "aria-hidden": "true" },
    bar(doc, "sk-invite-title"),
    h(doc, "p", { class: "sk-expert-copy" }, h(doc, "span", { class: "sk" }, EXPERT_OFFER_COPY)),
    bar(doc, "sk-btn"))];
}

/** Messages in the room before they are loaded. */
export function messagesSkeleton(doc: Document): HTMLElement {
  const msg = (w: string) => h(doc, "div", { class: "sk-msg" }, bar(doc, "sk-who"), bar(doc, "sk-p " + w));
  return h(doc, "div", { class: "sk-msgs", "aria-hidden": "true" }, msg("sk-w70"), msg("sk-w90"), msg("sk-w50"), msg("sk-w80"));
}

/**
 * Match the room title, actions pill and composer sizes before the room loads.
 */
export function roomHeadSkeleton(doc: Document): HTMLElement[] {
  return [bar(doc, "sk-title"), bar(doc, "sk-leave")];
}
export function composerSkeleton(doc: Document): HTMLElement {
  return bar(doc, "sk-compose");
}

/** The chat page while it loads: the sidebar and room it will have, empty. Goes in main.chat-root. */
export function chatSkeleton(doc: Document): HTMLElement {
  return h(doc, "div", { class: "chat skel", "aria-busy": "true" },
    status(doc, "Loading your teams"),
    h(doc, "aside", { class: "side", "aria-hidden": "true" }, h(doc, "div", { class: "side-title" }, "Teams"), teamRowsSkeleton(doc)),
    h(doc, "section", { class: "room", "aria-hidden": "true" },
      h(doc, "header", { class: "room-head" }, ...roomHeadSkeleton(doc)),
      h(doc, "div", { class: "messages" }, ...starterSkeleton(doc)),
      h(doc, "div", { class: "composer" }, composerSkeleton(doc))));
}
