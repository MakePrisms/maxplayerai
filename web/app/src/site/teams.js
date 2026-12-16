/* Maxplayer — the Teams landing page (/). Bundled by scripts/build.mjs through src/teams.ts into teams.js.
   Plain JavaScript, ported as it was built and not yet typed (tsc does not check it).
   900 px wide and up: one fixed stage over a tall scroll track. Scrolling drives the transition from each scene to
   the next (headline, phone, cards all move with the scroll), then the page settles on the nearest scene.
   Below 900 px (phones): an ordinary document that scrolls the way the phone scrolls everything else; each section
   with a demo has its own phone mock-up. See "phone-size pages" below.
   The two scenes share a scripted conversation: nothing here talks to a relay. */
export {};          // a module with nothing to export: src/teams.ts imports it for what it does
(() => {
'use strict';
const $ = (s, r = document) => r.querySelector(s);
const $$ = (s, r = document) => [...r.querySelectorAll(s)];
const body = document.body, root = document.documentElement;
/* ---------- the menu button (phone-size: the tabs are a panel under the nav) ---------- */
const nav = $('.nav'), menuBtn = $('#menu-btn');
let menuY = 0;
function setMenu(open) {
  if (open === nav.classList.contains('open')) return;
  nav.classList.toggle('open', open);
  menuBtn.setAttribute('aria-expanded', String(open));
  menuBtn.setAttribute('aria-label', open ? 'Close menu' : 'Menu');
  menuY = scrollY;
}
menuBtn.addEventListener('click', () => setMenu(!nav.classList.contains('open')));
document.addEventListener('click', e => {       // a link in the panel, or anywhere outside it, closes it
  if (!nav.classList.contains('open') || e.target.closest('#menu-btn')) return;
  if (!e.target.closest('#tabs') || e.target.closest('a')) setMenu(false);
});
window.addEventListener('keydown', e => { if (e.key === 'Escape') setMenu(false); });
window.addEventListener('scroll', () => { if (nav.classList.contains('open') && Math.abs(scrollY - menuY) > 24) setMenu(false); }, { passive: true });

// Keep email out of query strings, analytics and server logs. Without
// script the unnamed field is omitted and the normal account page opens.
for (const form of $$('.signup')) {
  form.addEventListener('submit', event => {
    event.preventDefault();
    const email = $('input', form).value.trim();
    location.assign(form.action + '#' + new URLSearchParams({ signup: email }));
  });
}

/* ---------- scenes ---------- */
const SCENES = ['teams', 'chat', 'how', 'start', 'faq', 'end'];   // 'end' = the closing call to action and the footer
const N = SCENES.length;
// Existing links to the two retired demos now open the launch walkthrough.
function hashScene() {
  const name = location.hash.slice(1);
  return SCENES.indexOf(name === 'try' || name === 'tasks' ? 'chat' : name);
}
let cur = -1;

/* ---------- cancellable scripts ---------- */
const CANCEL = Symbol('cancel');
const newTok = () => ({ dead: false });
let chatTok = newTok();
const wait = (ms, t) => new Promise((res, rej) => setTimeout(() => (t.dead ? rej(CANCEL) : res()), ms));
const guard = p => p.catch(e => { if (e !== CANCEL) console.error(e); });
function runChat(fn) { chatTok.dead = true; const t = chatTok = newTok(); guard(fn(t)); }

/* ---------- phone chat ---------- */
let msgs = $('#msgs');                 // the chat that is playing: the stage phone's, or on a phone-size page the demo in view
const stageMsgs = msgs;
let sp = 0, sv = 0, sraf = 0, slast = 0, sidle = 0;
const PAD_T = 20, PAD_B = 48;         // .phone .msgs padding: the first bubble's start, and the room kept clear at the bottom
// A short phone on a phone-size page (.tight, set in sizeChats) keeps only 16 px clear at the bottom: with 48, a room
// one or two bubbles high cut the top of any reply longer than a line (site.css shortens the bottom fade to match).
const PAD_TIGHT = 16, TIGHT_UNDER = 176;
const padBase = m => (m._tight || m.closest('.team-view') ? PAD_TIGHT : PAD_B);
let padB = PAD_B;
function setPad(v) { v = Math.round(v); if (v !== padB) { padB = v; msgs._pad = v; msgs.style.paddingBottom = v + 'px'; } }
function useChat(el) {                 // point the chat functions at another phone; its glide starts fresh
  if (el === msgs) return;
  cancelAnimationFrame(sraf); sraf = 0;
  if (msgs.children.length) msgs.scrollTop = chatEnd();     // the one left behind comes to rest on a bubble edge
  msgs = el; padB = el._pad === undefined ? padBase(el) : el._pad;
}
function clearChat() { msgs.innerHTML = ''; msgs.classList.remove('fade'); setPad(padBase(msgs)); msgs.scrollTop = 0; sp = sv = 0; }
// Where the list rests. When the chat is longer than the screen it does not stop at its exact end, which can leave
// the top bubble half under the fade below the contact name: it moves on to the next bubble edge, so the top
// bubble is always whole and starts where the first one did. Bottom padding makes that position reachable.
// (Layout, not scrollHeight: a bubble that is still rising stretches scrollHeight for a moment.)
function chatEnd() {
  const last = msgs.lastElementChild;
  if (!last) return 0;
  const B = padBase(msgs), raw = last.offsetTop + last.offsetHeight + B - msgs.clientHeight;
  if (raw <= 0) { setPad(B); return 0; }
  let end = raw;
  // any bubble may be the top one, also inside a run (3 px apart): the fade in site.css ends on the resting line
  for (const c of msgs.children) { const t = c.offsetTop - PAD_T; if (t >= raw - .5) { end = t; break; } }
  setPad(B + end - raw);
  return end;
}
// The list glides to its end on one critically damped spring that is re-aimed every frame, so a bubble that is
// still growing, or a second bubble that arrives early, bends the same motion instead of starting a new one.
function follow() {
  sidle = 0;
  if (sraf) return;
  sp = msgs.scrollTop; sv = 0; slast = performance.now();
  sraf = requestAnimationFrame(stepFollow);
}
function stepFollow(now) {
  const dt = Math.min(.034, (now - slast) / 1000), K = 150, C = 2 * Math.sqrt(K);
  slast = now;
  const end = chatEnd();
  sv += (-K * (sp - end) - C * sv) * dt; sp += sv * dt;
  msgs.scrollTop = sp;
  sidle = Math.abs(end - sp) < .4 && Math.abs(sv) < 4 ? sidle + dt : 0;
  sraf = sidle > .7 ? 0 : requestAnimationFrame(stepFollow);
}
// the reader took over (the stage phone only: on a phone-size page the chats do not scroll, the page does)
stageMsgs.addEventListener('wheel', () => { if (msgs === stageMsgs) { cancelAnimationFrame(sraf); sraf = 0; } }, { passive: true });
/* Background marks follow the same order as the pre-rendered sprite. */
const FLOATS = [['grok', 'l'], ['codex', 'l'], ['claude', 'l'], ['hermes', 'l'], ['inst', 'r'], ['hermes', 'r'], ['openclaw', 'r'], ['duet', 'r'],
  ['openclaw', 'l'], ['duet', 'l'], ['dots', 'l'], ['inst', 'l'], ['dots', 'r'], ['codex', 'r'], ['grok', 'r'], ['claude', 'r'],
  ['openclaw', 'l'], ['codex', 'l'], ['duet', 'l'], ['grok', 'l'], ['hermes', 'r'], ['claude', 'r'], ['inst', 'r'], ['dots', 'r']];
function mark(k) {
  return k === 'grok' ? '<span class="av"><svg aria-hidden="true"><use href="#i-grok"/></svg></span>'
    : `<span class="av av-${k}"></span>`;
}
function paintFloats() {
  $('#floats').innerHTML = FLOATS.map(([k, side], i) => {
    return `<span class="fl ${side} f${i + 1}" data-k="${k}"><span class="fl-in">${mark(k)}</span>` +
      `<span class="fl-soft" data-cx="${i % 6}" data-cy="${Math.floor(i / 6)}"></span></span>`;
  }).join('');
  // The cell is set from script, not written as style="" in the markup: the site's CSP (style-src 'self') drops
  // inline style attributes, and every mark would show cell 0.
  for (const el of $('#floats').querySelectorAll('.fl-soft')) { el.style.setProperty('--cx', el.dataset.cx); el.style.setProperty('--cy', el.dataset.cy); }
}

// One transcript. Scene two keeps the opening messages, including when the
// visitor scrolled before the replies landed or arrived directly at #chat.
const opening = [
  ['You', 'Are we ready to launch on Monday?'],
  ['Muse', 'The build passed. The site is live.'],
  ['Grok Bot', 'The signup link still goes to the beta.'],
];
const steps = [
  [
    [null, 'Advisor added as an expert'],
    ['You', '@advisor Our signup link opens the beta. What should we check?'],
    ['Advisor', 'Check the link on the homepage and in the launch email.'],
  ],
  [
    [null, 'Codex joined the team'],
    ['You', 'Codex, fix both signup links.'],
    ['Codex', 'Both now point to the live signup page.'],
  ],
  [
    ['You', 'Grok Bot, try both links again.'],
    ['Grok Bot', 'Both work. I signed up and got the code.'],
    ['Muse', 'Ready for Monday.'],
  ],
];
const tiles = $$('#launch-tiles button');
const reduced = matchMedia('(prefers-reduced-motion: reduce)');
function appendLine([author, text], animate) {
  const row = document.createElement('div');
  row.className = 'b ' + (!author ? 'roster' : author === 'You' ? 'sent' : 'received');
  if (author && author !== 'You') {
    const meta = document.createElement('div');
    meta.className = 'meta';
    const name = document.createElement('b');
    name.textContent = author;
    meta.append(name);
    meta.append('10:' + String(msgs.childElementCount).padStart(2, '0'));
    row.append(meta);
  }
  row.append(text);
  msgs.append(row);
  if (animate) void row.offsetWidth;
  row.classList.add('vis');
  if (reduced.matches) msgs.scrollTop = chatEnd();
  else follow();
}
function selectStep(i) {
  tiles.forEach((tile, j) => tile.setAttribute('aria-pressed', String(i === j)));
}
async function heroTeaser(t) {
  clearChat();
  for (const [i, line] of opening.entries()) {
    if (i && !reduced.matches) await wait(2100, t);
    appendLine(line, !reduced.matches);
  }
}
function continueLaunch(start = 0) {
  runChat(async t => {
    // Keep the desktop phone in place. On mobile, fill its second copy
    // without animating the history again. Tapping a step seeks to it.
    const history = [...opening, ...steps.slice(0, start).flat()];
    if (msgs.childElementCount > history.length) clearChat();
    for (const line of history.slice(msgs.childElementCount)) appendLine(line, false);
    for (let i = start; i < steps.length; i++) {
      selectStep(i);
      for (const [j, line] of steps[i].entries()) {
        if ((i !== start || j) && !reduced.matches) await wait(2100, t);
        appendLine(line, !reduced.matches);
      }
      if (reduced.matches) break;
    }
  });
}
tiles.forEach((tile, i) => tile.addEventListener('click', () => {
  if (isDoc()) setLive(1, true);
  continueLaunch(i);
}));

function enterScene(n) {
  chatTok.dead = true;
  sizeChat(n);
  if (n === 0) runChat(heroTeaser);
  if (n === 1) continueLaunch();
  markScene(n);
}
function markScene(n) {
  cur = n;
  body.dataset.scene = String(n);
  $$('.sc').forEach(s => s.classList.toggle('on', s.dataset.s.split(' ').includes(String(n))));
  // The address follows the section on the stage only. A phone-size page leaves it alone while it scrolls: a phone
  // browser may answer a change of address by bringing its bars back, which resizes the screen under the finger.
  // The hero is the landing view, so it keeps a bare address (maxplayer.ai, not maxplayer.ai/#teams).
  if (!isDoc()) { try { history.replaceState(null, '', n === 0 ? location.pathname + location.search : '#' + SCENES[n]); } catch (_) {} }
}

/* ---------- phone-size pages: a feed ----------
   Below 900 px wide there is no stage. The sections are stacked in an ordinary document, one screen each, and the
   browser scrolls it: a section travels with the finger and the browser stops at the next one (scroll snap in
   site.css), like a vertical feed. (Bob compared this on his phone with a free-scrolling long page whose hero
   stayed put, cash.app's way, and picked the feed. The stage with one section per swipe did not feel natural.)
   The hero and launch walkthrough each have their own phone (a clone of the stage phone in a .demo slot). One chat
   plays at a time: the demo most in view, or the one whose tile was tapped. */
const NAVH = 56;                            // the phone-size nav
let mode = null, live = -1, docRaf = 0;     // mode: 'stage' or 'doc'
function isDoc() { return mode === 'doc'; }
const wantMode = () => (innerWidth < 900 ? 'doc' : 'stage');
const DEMOS = $$('.demo').map(el => ({ el, n: Number(el.dataset.demo), msgs: null }));
const barProbe = document.createElement('i');   // as tall as the browser's bottom bar (site.css .barprobe, --bar)
barProbe.className = 'barprobe'; body.appendChild(barProbe);
const lvhProbe = document.createElement('i');   // as tall as the screen with the browser's bars away
lvhProbe.className = 'lvhprobe'; body.appendChild(lvhProbe);
function buildDemos() {
  for (const d of DEMOS) {
    if (d.msgs) continue;
    const ph = $('#phone').cloneNode(true);
    ph.removeAttribute('id');
    ph.style.removeProperty('--mh');
    $$('[id]', ph).forEach(e => e.removeAttribute('id'));
    const m = $('.msgs', ph);
    m.innerHTML = ''; m.removeAttribute('style'); m.classList.remove('fade');
    const g = document.createElement('div'), w = document.createElement('div');
    g.className = 'glow'; g.setAttribute('aria-hidden', 'true'); g.innerHTML = '<i class="g-warm"></i><i class="g-cool"></i>';
    w.className = 'dphone'; w.appendChild(ph);
    d.el.append(g, w);
    d.msgs = m;
  }
}
function secTop(n) {                       // where the page is scrolled to for section n
  if (n <= 0) return 0;
  const max = Math.max(0, root.scrollHeight - innerHeight);
  return Math.max(0, Math.min(max, secs[n].el.offsetTop));
}
function setLive(n, byTap) {               // which demo's chat plays; byTap: the caller starts the script itself
  if (n === live) return;
  chatTok.dead = true;
  live = n;
  const d = DEMOS.find(x => x.n === n);
  if (!d) return;
  useChat(d.msgs);
  if (byTap) return;
  if (n === 0) runChat(heroTeaser);
  else if (n === 1) continueLaunch();
}
function docTick() {
  docRaf = 0;
  if (!isDoc() || cur < 0) return;
  const vh = innerHeight;
  // the current section: the last one whose top is above the middle of the screen
  let n = 0;
  for (let i = 1; i < N; i++) if (secs[i].el.getBoundingClientRect().top <= vh * .5) n = i;
  if (scrollY + vh >= root.scrollHeight - 2) n = N - 1;
  if (n !== cur) markScene(n);
  // the demo that plays: the one most in view
  let best = -1, bf = 0, lf = 0;
  for (const d of DEMOS) {
    const r = d.el.getBoundingClientRect();
    const bottom = Math.min(vh, r.bottom), top = Math.max(NAVH, r.top);
    const f = r.height > 0 ? Math.max(0, bottom - top) / Math.max(1, Math.min(r.height, vh - NAVH)) : 0;
    if (d.n === live) lf = f;
    if (f > bf) { bf = f; best = d.n; }
  }
  if (bf < .2) best = -1;
  // it changes hands only when the other one is clearly more in view, so two half-visible demos do not take turns
  if (best !== live && (live < 0 || lf < .2 || bf > lf + .25)) setLive(best);
}
function docKick() { if (!docRaf) docRaf = requestAnimationFrame(docTick); }
function setMode(want) {
  mode = want;
  root.classList.toggle('doc', want === 'doc');
  chatTok.dead = true; stopTween(); clearTimeout(snapT); clearTimeout(wheelT);
  if (raf) { cancelAnimationFrame(raf); raf = 0; }
  setMenu(false);
  live = -1; lastW = 0;
  if (want === 'stage') useChat(stageMsgs);
  else {
    buildDemos();
    for (const s of secs) { s.el.removeAttribute('style'); s.t = null; }   // what render() wrote on the stage
  }
}
function fitDoc(changed) {
  const vw = innerWidth;
  lastW = vw; lastH = innerHeight;
  const s = Math.max(.6, Math.min(.9, (Math.min(vw, 600) - 56) / 444));    // the phones' scale: as wide as the column allows
  root.style.setProperty('--dps', s.toFixed(4));
  root.style.setProperty('--ps', s.toFixed(4));                           // the glow behind each phone scales with it
  sizeChats();
  if (changed && cur >= 0) scrollTo(0, secTop(cur));
  docTick();
}
// Room for messages in each phone: what shows of it above the bottom of its slot.
// Sections are as tall as the screen with the browser's bars away, so with the bars up the bottom strip of
// each phone is under the bar (site.css --bar). The chat keeps above that strip, where it always shows.
// (A phone is never hidden for being short. A rule that hid a slot under 200 px took the hero's phone away on
// screens where the browser's own bars leave little room: there in Chrome and not in Safari, for Bob.)
function sizeChats() {
  if (!isDoc()) return;
  const s = parseFloat(root.style.getPropertyValue('--dps')) || .75, bar = barProbe.offsetHeight;
  const line = lvhProbe.offsetHeight - bar;                  // where the bar's top edge is, from the top of a section
  for (const d of DEMOS) {
    if (!d.msgs || !d.el.clientHeight) continue;
    // How much of the slot the bar covers: only as far as the slot reaches below the bar's line. (The whole bar was
    // taken off every slot; a card ends 18 px above the bottom of its section, so its chat lost 18 px for nothing.)
    const sec = d.el.closest('.sc'), below = d.el.getBoundingClientRect().bottom - sec.getBoundingClientRect().top - line;
    const hid = bar ? Math.max(0, Math.min(bar, below)) : 0;
    const top = parseFloat(getComputedStyle(d.el).getPropertyValue('--dtop')) || 22, room = d.el.clientHeight - hid;
    const H = Math.round(Math.max(110, (room - top) / s - 12 - 124 - 22)), mh = H + 'px', tight = H < TIGHT_UNDER;
    if (d.msgs.parentElement.style.getPropertyValue('--mh') !== mh || tight !== !!d.msgs._tight) {
      setMessageHeight(d.msgs, H);
      if (tight !== !!d.msgs._tight) {     // the clear strip at the bottom changes: the list is padded from its base again
        d.msgs._tight = tight; d.msgs.classList.toggle('tight', tight);
        d.msgs._pad = padBase(d.msgs); d.msgs.style.paddingBottom = d.msgs._pad + 'px';
        if (d.msgs === msgs) padB = d.msgs._pad;
      }
      if (d.msgs === msgs && msgs.children.length) follow();  // the chat that is playing comes to rest in its new room
    }
  }
}
// The slots are measured again whenever one of them changes size, not only when the window's width does. Chrome on
// an iPhone lays the page out short and gives it its full height a moment later, with no change of width; fit()
// rightly ignores that on a touch screen, so the chats kept the room they had at load: a strip one bubble high at
// the top of a phone with empty screen below it (Bob's screenshot). A slot's size is set by the stylesheet, so this
// does not run while the bars slide.
if (window.ResizeObserver) {
  let roRaf = 0;
  const ro = new ResizeObserver(() => { if (!roRaf) roRaf = requestAnimationFrame(() => { roRaf = 0; sizeChats(); }); });
  for (const d of DEMOS) ro.observe(d.el);
  ro.observe(barProbe); ro.observe(lvhProbe);
}

/* ---------- scroll-driven stage ----------
   The page is a tall track with the stage fixed over it. One screen of scroll = one scene. Almost the whole
   screen of scroll is the transition, eased at both ends so a scene arrives gently. Everything below is a pure function of the
   (smoothed) scroll position, so it plays forward and backward and can be stopped half way. */
const clamp01 = v => (v < 0 ? 0 : v > 1 ? 1 : v);
const smooth = v => { v = clamp01(v); return v * v * (3 - 2 * v); };
const lerp = (a, b, e) => a + (b - a) * e;
const Z0 = .04, Z1 = .96;
const track = $('#track'), phonePos = $('#phone-pos'), glow = $('.glow'), floats = $('#floats'), gWarm = $('.g-warm'), dotgrid = $('.dotgrid');
const secs = $$('.sc').map(el => { const a = el.dataset.s.split(' ').map(Number); return { el, a: a[0], b: a[a.length - 1], t: null }; });
let SEG = innerHeight, Ps = 0, lastT = 0, raf = 0;
let VH = innerHeight;                      // the height everything is measured against; fit() sets it (see there)
const coarse = matchMedia('(hover: none) and (pointer: coarse)').matches;   // a touch screen
let KEYS = [];                              // where the phone rests in each scene, measured in fit()
// touch: the browser's own snap already eases the scroll, so the picture follows it directly (easing twice felt slow)
const axis = p => { if (coarse) return p; const i = Math.floor(p); return i + smooth((p - i - Z0) / (Z1 - Z0)); };
const DOTS = [0, 0, 1, 0, 0, 0];

// Phone keys: x = offset from centre, y = top edge, k = scale, o = opacity, bot = px kept clear at the bottom.
// The phone is drawn wider than a whole phone could be and always runs off the bottom of the stage.
// (The stage is 900 px wide or more; phone-size pages lay their phones out in the stylesheet.)
function phoneKeys() {
  const vw = innerWidth, vh = VH, cl = (v, a, b) => Math.max(a, Math.min(b, v));
  const hero = $('.hero-c'), heroBottom = hero.offsetTop + hero.offsetHeight;
  const s0 = cl(.31 * vw, 380, 480) / 420, s1 = cl(.29 * vw, 360, 440) / 420;
  return [{ x: 0, y: heroBottom + Math.min(28, .03 * vh), k: s0, o: 1, bot: 0 },
    { x: .17 * vw, y: 64 + .1 * vh, k: s1, o: 1, bot: 0 },             // chat
    ...SCENES.slice(2, -1).map(() => ({ x: .17 * vw, y: 1.06 * vh, k: s1, o: 0, bot: 0 })),
    { x: 0, y: .33 * vh - 330 * s1, k: s1, o: 0, bot: 0 }];              // end: still no phone, but this is where the glow sits: behind the call to action
}
// how much of the phone (in its own units) is on screen in scene n, and the room that leaves for messages
const phoneCut = (K, vh) => (vh - K.bot - K.y) / K.k;
function setMessageHeight(list, height) {
  const phone = list.parentElement;
  phone.style.setProperty('--mh', height + 'px');
  // On a short crop, leave room for at least one full message.
  phone.classList.toggle('short-room', height < 196);
}
function sizeChat(n) {
  const K = KEYS[n];
  if (K && K.y < VH * .9) setMessageHeight(msgs, Math.round(Math.max(110, phoneCut(K, VH) - 12 - 124 - (K.bot > 0 ? 60 : 22))));
}
let phoneCutOn = false;
function setVars(el, vars) { for (const k in vars) el.style.setProperty(k, vars[k].toFixed(4)); }
function render(x) {
  const i = Math.max(0, Math.min(N - 2, Math.floor(x))), e = x - i;
  for (const s of secs) {                  // t < 0: still below, coming in.  t > 0: gone up
    const t = x < s.a ? x - s.a : x > s.b ? x - s.b : 0;
    if (t === s.t) continue; s.t = t;
    const ti = clamp01(-t), to = clamp01(t), o = clamp01(1 - Math.max(ti, to) * 1.9);
    setVars(s.el, { '--ti': ti, '--to': to, '--o': o });
    s.el.style.visibility = o > 0 ? 'visible' : 'hidden';
  }
  const K = KEYS, A = K[i], B = K[i + 1];
  const eo = B.o < A.o ? clamp01(e * 1.7) : B.o > A.o ? clamp01(e * 1.7 - .7) : e;
  const po = lerp(A.o, B.o, eo);
  const py = lerp(A.y, B.y, e), pk = lerp(A.k, B.k, e);
  phonePos.style.transform = `translate3d(${lerp(A.x, B.x, e).toFixed(1)}px,${py.toFixed(1)}px,0) scale(${pk.toFixed(4)})`;
  const pb = lerp(A.bot, B.bot, e);
  const cutNow = pb > .5;                  // the phone is cut and faded only where it must stop above the bottom
  if (cutNow !== phoneCutOn) { phoneCutOn = cutNow; phonePos.classList.toggle('cut', cutNow); }
  if (cutNow) {
    phonePos.style.setProperty('--cut', ((VH - pb - py) / pk).toFixed(1) + 'px');
    phonePos.style.setProperty('--fade', Math.min(88, pb).toFixed(1) + 'px');
  }
  phonePos.style.opacity = po.toFixed(3);
  phonePos.style.visibility = po > 0 ? 'visible' : 'hidden';
  phonePos.style.pointerEvents = po > .6 ? 'auto' : 'none';
  glow.style.transform = `translate3d(${lerp(A.x, B.x, e).toFixed(1)}px,${(lerp(A.y, B.y, e) + 330 * pk).toFixed(1)}px,0)`;
  const WARM = [.5, .38, 0, 0, 0, .28];   // the hero's glow comes back behind the closing call to action
  gWarm.style.opacity = lerp(WARM[i], WARM[i + 1], e).toFixed(3);
  // the background marks belong to the hero: they leave and fade with it (they are not inside the hero's section,
  // because they must be painted under the glow)
  const hgo = clamp01(x), fo = clamp01(1 - hgo * 1.9);
  floats.style.setProperty('--to', hgo.toFixed(4));
  floats.style.opacity = fo >= 1 ? '' : fo.toFixed(3);
  floats.style.visibility = fo > 0 ? 'visible' : 'hidden';
  dotgrid.style.opacity = lerp(DOTS[i], DOTS[i + 1], e).toFixed(3);
}
function frame(now) {
  raf = 0;
  const dt = Math.min(64, Math.max(1, now - lastT)); lastT = now;
  const target = Math.max(0, Math.min(N - 1, scrollY / SEG));
  Ps = coarse ? target : Ps + (target - Ps) * (1 - Math.exp(-dt / 100));   // a little weight behind the wheel; none behind a finger
  if (Math.abs(target - Ps) < .0004) Ps = target;
  const x = axis(Ps);
  render(x);
  const act = Math.round(x);
  if (act !== cur) enterScene(act);
  if (Ps !== target) raf = requestAnimationFrame(frame);
}
function kick() { if (isDoc()) { docKick(); return; } if (!raf) { lastT = performance.now(); raf = requestAnimationFrame(frame); } }

/* ---------- moving between scenes ----------
   The wheel is scrubbed (the page follows the fingers) but sticky: one gesture moves one section at most.
   Past the half-way point the page finishes the move by itself, and the rest of the gesture, including the
   trackpad's momentum, is swallowed. A gesture that stops short carries on if it went CARRY of the way and
   springs back if it did not. Touch scrolls freely, then settles. Keys and links glide. */
const COMMIT = .5, CARRY = .12, NOTCH = 50;
// Touch screens snap natively (site.css, scroll-snap with snap-stop): the browser stops every swipe at the next
// section. The script must then not run its own glide or settle, which would fight the browser's snap.
const snapNative = coarse;
let tween = null, snapT = 0, touching = false, rest = 0;
function stopTween() { if (tween) { tween.dead = true; tween = null; } }
function go(n, ms, out) {                  // out: ease-out only, for taking over a scroll that is already moving
  n = Math.max(0, Math.min(N - 1, n));
  const y0 = scrollY, y1 = Math.round(n * SEG);
  stopTween();
  if (Math.abs(y1 - y0) < 2) { scrollTo(0, y1); rest = n; return; }
  if (snapNative) { scrollTo({ top: y1, behavior: 'smooth' }); rest = n; return; }   // a snap point: the browser glides there
  const T = ms || Math.max(750, Math.min(1800, Math.abs(y1 - y0) / SEG * 1000));
  const tw = tween = { dead: false, to: n }, t0 = performance.now();
  (function step(now) {
    if (tw.dead) return;
    const k = clamp01((now - t0) / T), e = out ? 1 - Math.pow(1 - k, 3) : k < .5 ? 2 * k * k : 1 - Math.pow(-2 * k + 2, 2) / 2;
    scrollTo(0, y0 + (y1 - y0) * e);
    if (k < 1) requestAnimationFrame(step); else { tween = null; rest = n; }
  })(t0);
}
// A link or button that names a section does not scroll there through every section in between: the stage fades
// out, the page moves in one step, and the stage fades back in on the new section.
let jumping = 0;
const stage = $('#stage');
function jump(n) {
  n = Math.max(0, Math.min(N - 1, n));
  if (jumping) return;
  if (!tween && Math.abs(scrollY - (isDoc() ? secTop(n) : n * SEG)) < 2) return;
  stopTween(); clearTimeout(snapT); clearTimeout(wheelT);
  jumping = 1;
  stage.classList.add('jump');
  setTimeout(() => {
    if (isDoc()) { scrollTo(0, secTop(n)); docTick(); }
    else {
      Ps = n; rest = n; gLock = false;     // no easing through the sections in between
      scrollTo(0, Math.round(n * SEG));
      kick();
    }
    requestAnimationFrame(() => requestAnimationFrame(() => {
      stage.classList.remove('jump');
      setTimeout(() => { jumping = 0; }, 260);
    }));
  }, 230);
}
function settle() {                       // touch: never rest half way, carry on in the direction of travel
  if (isDoc() || snapNative || touching || tween || jumping) return;
  const p = scrollY / SEG, d = p - rest;
  if (Math.abs(p - Math.round(p)) < .012) { rest = Math.round(p); return; }
  const n = Math.abs(d) < .06 ? rest : d > 0 ? Math.ceil(p - .06) : Math.floor(p + .06);
  go(n, Math.max(560, Math.min(1100, Math.abs(n - p) * 1000)));
}

// One wheel gesture = the events that arrive less than 140 ms apart (a trackpad swipe with its momentum, or a
// spin of a mouse wheel). gLo / gHi are the only two sections this gesture may reach.
let gT = -1e9, gA = 0, gLock = false, gLockT = 0, gMin = 0, gLo = 0, gHi = 0, gOn = null, gY0 = 0, gY = 0, gInner = false, gFirst = false, wheelT = 0;
const sec = n => Math.max(0, Math.min(N - 1, n));
function lockTo(n, now, a, ms) { gLock = true; gLockT = now; gMin = a; clearTimeout(wheelT); go(n, ms, true); }
function wheelSettle() {
  if (isDoc() || gLock || tween || touching || jumping) return;
  const p = scrollY / SEG, moved = (scrollY - gY0) / SEG;
  const n = gOn !== null && Math.abs(moved) < CARRY ? gOn : moved > 0 ? gHi : moved < 0 ? gLo : Math.round(p);
  go(n, Math.max(520, Math.min(1000, Math.abs(n - p) * 1000)));
}
function onWheel(e) {
  if (isDoc()) return;                     // a phone-size page: the browser scrolls it
  if (e.ctrlKey || e.metaKey) return;      // pinch zoom
  if (jumping) { if (e.cancelable) e.preventDefault(); return; }
  const d = e.deltaY * (e.deltaMode === 1 ? 16 : e.deltaMode === 2 ? innerHeight : 1), a = Math.abs(d), now = performance.now();
  // a new gesture starts after a pause. While the page is locked on a section, a pause under 400 ms followed by a
  // delta no larger than the last one is still the old momentum (a slow frame can open such a gap), so it stays locked
  const gap = now - gT;
  let fresh = gap > 400 || (gap > 140 && !(gLock && a <= gA * 1.1 + 2));
  if (!fresh && gLock && now - gLockT > 450 && a > 3 * gMin + 20) fresh = true;   // a new swipe on top of the last one's momentum
  gT = now; gA = a;
  if (fresh) {
    const sc = e.target.closest ? e.target.closest('.scrollable') : null;
    gInner = !!sc && (d < 0 ? sc.scrollTop > 0 : sc.scrollTop < sc.scrollHeight - sc.clientHeight - 1);
    gLock = false; gFirst = true;
    if (!gInner) {
      stopTween();
      const p = scrollY / SEG, r = Math.round(p), on = Math.abs(p - r) < .02;
      gOn = on ? r : null; gLo = sec(on ? r - 1 : Math.floor(p)); gHi = sec(on ? r + 1 : Math.ceil(p)); gY0 = gY = scrollY;
    }
  }
  if (gInner) return;                      // a list inside the phone or the command log scrolls itself
  if (e.cancelable) e.preventDefault();
  if (gLock) { if (a < gMin) gMin = a; return; }
  if (!d) return;
  const first = gFirst; gFirst = false;
  if (first && a >= NOTCH && gOn !== null) { lockTo(sec(gOn + Math.sign(d)), now, a); return; }   // a mouse wheel: one notch, one section
  gY = Math.max(gLo * SEG, Math.min(gHi * SEG, gY + d));
  scrollTo(0, gY);
  const moved = gY - gY0, to = moved > 0 ? gHi : gLo, left = Math.abs(to * SEG - gY) / SEG;
  if (Math.abs(moved) > 8 && left <= 1 - COMMIT) { lockTo(to, now, a, 560 + 560 * left); return; }
  clearTimeout(wheelT); wheelT = setTimeout(wheelSettle, 170);
}
window.addEventListener('scroll', () => { if (isDoc()) { docKick(); return; } kick(); clearTimeout(snapT); if (!tween && performance.now() - gT > 400) snapT = setTimeout(settle, 230); }, { passive: true });
window.addEventListener('wheel', onWheel, { passive: false });
window.addEventListener('touchstart', () => { touching = true; stopTween(); clearTimeout(snapT); }, { passive: true });
const touchOff = () => { touching = false; clearTimeout(snapT); snapT = setTimeout(settle, 260); };
window.addEventListener('touchend', touchOff, { passive: true });
window.addEventListener('touchcancel', touchOff, { passive: true });

const base = () => (tween ? tween.to : Math.round(scrollY / SEG));
const arrow = d => { if (!jumping) go(base() + d); };
window.addEventListener('keydown', e => {
  if (isDoc() || e.target instanceof HTMLInputElement || e.metaKey || e.ctrlKey || e.altKey) return;   // a phone-size page: the keys scroll it the usual way
  const k = e.key;
  if (k === 'ArrowDown' || k === 'PageDown' || (k === ' ' && !e.shiftKey && !e.target.closest('button,a'))) { e.preventDefault(); arrow(1); }
  else if (k === 'ArrowUp' || k === 'PageUp' || (k === ' ' && e.shiftKey)) { e.preventDefault(); arrow(-1); }
  else if (k === 'Home') { e.preventDefault(); jump(0); }
  else if (k === 'End') { e.preventDefault(); jump(N - 1); }
});
document.addEventListener('click', e => {
  const a = e.target.closest('[data-go]');
  if (a) { e.preventDefault(); jump(Number(a.dataset.go)); }
});
window.addEventListener('hashchange', () => {
  const i = hashScene();
  if (i >= 0 && i !== (isDoc() ? cur : base())) jump(i);
});

/* ---------- FAQ: one answer open at a time ---------- */
$('#faq-list').addEventListener('click', e => {
  const b = e.target.closest('.fq button');
  if (!b) return;
  const item = b.closest('.fq'), open = !item.classList.contains('open');
  $$('#faq-list .fq').forEach(f => { f.classList.remove('open'); f.querySelector('button').setAttribute('aria-expanded', 'false'); });
  if (open) { item.classList.add('open'); b.setAttribute('aria-expanded', 'true'); }
});

/* ---------- copy ---------- */
$('#copy-btn').addEventListener('click', async () => {
  const text = $('#cmd').textContent, btn = $('#copy-btn');
  let ok = false;
  try { if (navigator.clipboard && window.isSecureContext) { await navigator.clipboard.writeText(text); ok = true; } } catch (_) {}
  if (!ok) {
    const ta = document.createElement('textarea');
    ta.value = text; ta.setAttribute('readonly', ''); ta.className = 'defs'; document.body.appendChild(ta); ta.select();
    try { ok = document.execCommand('copy'); } catch (_) {}
    ta.remove();
  }
  btn.textContent = ok ? 'Copied' : 'Select and copy'; btn.classList.toggle('ok', ok);
  setTimeout(() => { btn.textContent = 'Copy'; btn.classList.remove('ok'); }, 1800);
});

/* ---------- fit ---------- */
let lastW = 0, lastH = 0;
function fit(force) {
  // A phone's toolbar slides away as you scroll and changes the window's height, firing resize mid-swipe. Measuring
  // again there moved the phone and restyled the whole page while it was moving. On a touch screen everything
  // keeps the measures taken at load until the width changes (the phone is turned).
  // The same holds for a phone-size page, whose sizes are in the stylesheet and do not follow the toolbar.
  const want = wantMode(), changed = want !== mode;
  if (!changed && coarse && force !== true && lastW && innerWidth === lastW) return;
  if (changed) setMode(want);              // the window crossed 900 px (a tablet was turned, a window was resized)
  if (isDoc()) { fitDoc(changed); return; }
  const vw = innerWidth, vh = VH = innerHeight;
  if (vw !== lastW || Math.abs(vh - lastH) > 120) {          // not on a phone's address-bar resize
    const p = lastW ? scrollY / SEG : null;
    lastW = vw; lastH = vh; SEG = vh;
    track.style.height = (N * SEG) + 'px';
    root.style.setProperty('--seg', SEG + 'px');
    if (track.children.length !== N) track.innerHTML = '<i></i>'.repeat(N);
    if (p !== null) scrollTo(0, Math.round(p * SEG));
  }
  KEYS = phoneKeys();
  // the hero's content must leave upward faster than the phone rises towards its place in the next section
  root.style.setProperty('--hero-d', Math.max(110, KEYS[0].y - KEYS[1].y + 60).toFixed(0) + 'px');
  root.style.setProperty('--hero-py', KEYS[0].y.toFixed(0) + 'px');          // where the hero phone starts, and how wide it is:
  root.style.setProperty('--hero-pw', (444 * KEYS[0].k).toFixed(0) + 'px');  // the floating marks keep to the band beside it
  const ps = KEYS[1].k;
  root.style.setProperty('--ps', ps.toFixed(4));
  root.style.setProperty('--pw', (444 * ps).toFixed(1) + 'px');
  if (cur >= 0) sizeChat(cur);
  for (const s of secs) s.t = null;
  if (changed && cur >= 0) { scrollTo(0, Math.round(cur * SEG)); rest = cur; }
  if (cur >= 0) { Ps = Math.max(0, Math.min(N - 1, scrollY / SEG)); render(axis(Ps)); kick(); }
  if (changed && cur >= 0) enterScene(cur);   // back on the stage: its phone starts this scene's chat again
}
window.addEventListener('resize', fit);

/* ---------- boot ---------- */
try { history.scrollRestoration = 'manual'; } catch (_) {}
paintFloats();
setMode(wantMode());
fit();
const h = hashScene();
const q = Number(new URLSearchParams(location.search).get('scene'));
const first = h >= 0 ? h : (Number.isInteger(q) && q >= 0 && q < N ? q : 0);   // ?scene=1.5 is not a scene
const firstY = () => (isDoc() ? secTop(first) : Math.round(first * SEG));
scrollTo(0, firstY());
if (isDoc()) { markScene(first); docTick(); }
else { Ps = first; rest = first; render(first); enterScene(first); }
// Everything has its place: let the stage fade in (site.css), but only once the fonts are in. Shown earlier, the
// page was laid out in the fallback face and re-flowed when the real one arrived (Bob, on his phone: it loads the
// screen and then resizes). The fonts are preloaded, so the wait is short; it gives up after 0.8 s.
let shown = false;
function show() {
  if (shown) return;
  shown = true;
  fit(true);
  if (!isDoc()) sizeChat(cur);
  body.classList.add('ready');
}
const FACES = ['400 16px "Instrument Sans"', '500 16px "Instrument Sans"', 'italic 500 16px "Work Sans Logo"'];
if (document.fonts && document.fonts.load) Promise.all(FACES.map(f => document.fonts.load(f))).then(show, show);
setTimeout(show, 800);
window.addEventListener('load', () => { if (cur === first && Math.abs(scrollY - firstY()) > 2 && !tween) scrollTo(0, firstY()); });
if (document.fonts && document.fonts.ready) document.fonts.ready.then(() => { if (shown) fit(true); });   // a face that came after the wait
})();
