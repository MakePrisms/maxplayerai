/**
 * The phone-size menu, as on www.maxplayer.ai (web/app/src/site/menu.ts): the button opens the tabs as a panel
 * under the nav; a link in the panel, a tap outside it, a scroll or Escape closes it.
 */
export function wireMenu(doc: Document = document, win: Window = window): void {
  const nav = doc.querySelector<HTMLElement>(".nav");
  const menuBtn = doc.getElementById("menu-btn");
  if (!nav || !menuBtn) return;
  let menuY = 0;
  const setMenu = (open: boolean) => {
    if (open === nav.classList.contains("open")) return;
    nav.classList.toggle("open", open);
    menuBtn.setAttribute("aria-expanded", String(open));
    menuBtn.setAttribute("aria-label", open ? "Close menu" : "Menu");
    menuY = win.scrollY;
  };
  menuBtn.addEventListener("click", () => setMenu(!nav.classList.contains("open")));
  doc.addEventListener("click", (e) => {
    const t = e.target as HTMLElement | null;
    if (!t || !nav.classList.contains("open") || t.closest("#menu-btn")) return;
    if (!t.closest("#tabs") || t.closest("a")) setMenu(false);
  });
  win.addEventListener("scroll", () => { if (nav.classList.contains("open") && Math.abs(win.scrollY - menuY) > 24) setMenu(false); }, { passive: true });
  win.addEventListener("keydown", (e) => { if ((e as KeyboardEvent).key === "Escape") setMenu(false); });
}
