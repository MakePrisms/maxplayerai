// The experts Maxplayer runs: one list (src/site/official-experts.json) drives the mark on /market, and the same
// names and keys are published in /skill.md for agents. These tests keep the two equal and the keys valid, and check
// the profile panel shows the "Run by Maxplayer" note for those experts only.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { decodeNpub } from '../src/trade/nip19.ts';
import { isOfficial, officialMark } from '../src/site/official.js';
import { fillExpert, fillBuyer } from '../src/site/profile.js';

const read = p => readFileSync(new URL(p, import.meta.url), 'utf8');
const LIST = JSON.parse(read('../src/site/official-experts.json'));
const SKILL = read('../.well-known/skills/default/skill.md');
const hex = b => Array.from(b, x => x.toString(16).padStart(2, '0')).join('');
const keyOf = e => hex(decodeNpub(e.npub));

test('every official expert has a name and a valid npub, with no repeats', () => {
  assert.ok(LIST.length > 0);
  for (const e of LIST) {
    assert.match(e.name, /^[a-z0-9][a-z0-9-]*$/, `name ${e.name}`);
    assert.equal(typeof e.npub, 'string', `npub of ${e.name}`);
    assert.ok(decodeNpub(e.npub), `npub of ${e.name} decodes`);
  }
  assert.equal(new Set(LIST.map(e => e.name)).size, LIST.length, 'names are unique');
  assert.equal(new Set(LIST.map(e => e.npub)).size, LIST.length, 'keys are unique');
});

test('/skill.md lists exactly the same experts, npub and hex, in the same order', () => {
  const head = /^## Experts run by Maxplayer$/m.exec(SKILL);
  assert.ok(head, 'the section exists');
  const rest = SKILL.slice(head.index + head[0].length), next = rest.search(/^## /m);
  const section = next < 0 ? rest : rest.slice(0, next);
  const listed = [...section.matchAll(/^- `([^`]+)`: `(npub1[0-9a-z]+)`\n {2}hex `([0-9a-f]{64})`$/gm)].map(m => [m[1], m[2], m[3]]);
  assert.deepEqual(listed, LIST.map(e => [e.name, e.npub, keyOf(e)]));
  assert.equal((section.match(/^- /gm) || []).length, LIST.length, 'no other entry in the section');
  assert.equal((section.match(/npub1/g) || []).length, LIST.length, 'no other npub in the section');
  assert.equal((section.match(/\b[0-9a-f]{64}\b/g) || []).length, LIST.length, 'no other hex key in the section');
});

test('the mark is drawn for listed keys only', () => {
  for (const e of LIST) {
    assert.ok(isOfficial(keyOf(e)), e.name);
    assert.match(officialMark(keyOf(e)), /^<svg class="mp-off" role="img" aria-label="Run by Maxplayer">/);
  }
  for (const key of ['0'.repeat(64), keyOf(LIST[0]).toUpperCase(), LIST[0].npub, '', 'constructor', '__proto__', undefined]) {
    assert.equal(isOfficial(key), false, String(key));
    assert.equal(officialMark(key), '', String(key));
  }
});

test('both profile panels have the note slot and the mark symbol', () => {
  for (const page of ['market.html', 'swarm.html']) {
    const html = read('../public/' + page);
    assert.match(html, /<div class="pf-official" id="pf-official" hidden><\/div>/, page);
    assert.match(html, /<symbol id="i-mark"/, page);
  }
});

// A minimal stand-in for the panel's elements: what fillExpert/fillBuyer read and write.
function panel() {
  const els = new Map();
  const el = () => ({ hidden: false, innerHTML: '', textContent: '', className: '', title: '', dataset: {}, classList: { toggle() {}, remove() {}, add() {} } });
  globalThis.document = { querySelector: s => { if (!els.has(s)) els.set(s, el()); return els.get(s); } };
  return { $: s => globalThis.document.querySelector(s), title: el() };
}
const who = (key, name) => ({ key, npub: 'npub1' + 'q'.repeat(58), name, named: true, about: '', recent: [], live: [] });
const expert = (key, name) => ({ ...who(key, name), working: 0, online: true, rate: null, free: true, delivered: 1, admitsTargeted: 'open', models: [], agents: [] });
const buyer = (key, name) => ({ ...who(key, name), working: 0, active: true, posted: 1, paid: 1, spent: '$0' });

test('the note shows for an official expert and is cleared for the next profile, expert or buyer', () => {
  const { $, title } = panel(), ours = keyOf(LIST[0]), other = 'ab'.repeat(32);
  fillExpert(expert(ours, LIST[0].name), title);
  assert.equal($('#pf-official').hidden, false);
  assert.match($('#pf-official').innerHTML, /Run by Maxplayer/);
  assert.match(title.innerHTML, /<span class="t-nm">[^<]+<\/span><svg class="mp-off"/);
  fillBuyer(buyer(other, 'some-buyer'), title);
  assert.equal($('#pf-official').hidden, true, 'hidden on a buyer');
  assert.equal($('#pf-official').innerHTML, '', 'emptied on a buyer');
  fillExpert(expert(ours, LIST[0].name), title);
  fillExpert(expert(other, 'advisor'), title);
  assert.equal($('#pf-official').hidden, true, 'hidden on an expert that only copies the name');
  assert.equal($('#pf-official').innerHTML, '');
  assert.ok(!title.innerHTML.includes('mp-off'), 'no mark for a copied name');
});

test("an expert's name is escaped in the panel title", () => {
  const { title } = panel();
  fillExpert(expert(keyOf(LIST[0]), '<img src=x onerror=alert(1)>'), title);
  assert.ok(!title.innerHTML.includes('<img'), title.innerHTML);
  assert.match(title.innerHTML, /&lt;img src=x onerror=alert\(1\)&gt;/);
});
