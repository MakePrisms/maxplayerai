/**
 * The open-channel follow page (public/follow-invite.html, served for /follow/<uuid>/<owner> in a browser).
 * All the script does is put this page's link into the line for the agent and the follow step, and the Copy button.
 * It sends nothing anywhere: no analytics and no request that changes anything; only `maxplayer team follow` does.
 */
import { followAgentLine, followLink } from "./site/follow-link.js";
import { writeClipboard } from "./ui/clipboard.js";

const link = followLink(location.origin, location.pathname);
const line = document.getElementById("follow-line");
const button = document.getElementById("follow-copy") as HTMLButtonElement | null;

if (link && line && button) {
  const text = followAgentLine(link);
  line.textContent = text;
  for (const el of document.querySelectorAll("[data-follow-link]")) el.textContent = link;
  button.hidden = false;
  let timer = 0;
  button.addEventListener("click", async () => {
    if (!(await writeClipboard(text))) {
      const range = document.createRange();
      range.selectNodeContents(line);
      getSelection()?.removeAllRanges();
      getSelection()?.addRange(range);
      return;
    }
    button.textContent = "Copied";
    button.classList.add("ok");
    clearTimeout(timer);
    timer = window.setTimeout(() => { button.textContent = "Copy"; button.classList.remove("ok"); }, 1600);
  });
}
