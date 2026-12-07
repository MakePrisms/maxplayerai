// The experts Maxplayer runs: one list (src/site/official-experts.json) drives the mark on /market, and the same
// names and keys are published in /skill.md for agents. These tests keep the two equal and the keys valid.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { decodeNpub } from '../src/trade/nip19.ts';
import { isOfficial, officialMark } from '../src/site/official.js';

const LIST = JSON.parse(readFileSync(new URL('../src/site/official-experts.json', import.meta.url), 'utf8'));
const SKILL = readFileSync(new URL('../.well-known/skills/default/skill.md', import.meta.url), 'utf8');
const hex = b => Array.from(b, x => x.toString(16).padStart(2, '0')).join('');

test('every official expert has a name and a valid npub, with no repeats', () => {
  assert.ok(LIST.length > 0);
  for (const e of LIST) {
    assert.match(e.name, /^[a-z0-9][a-z0-9-]*$/, `name ${e.name}`);
    assert.ok(decodeNpub(e.npub), `npub of ${e.name} decodes`);
  }
  assert.equal(new Set(LIST.map(e => e.name)).size, LIST.length, 'names are unique');
  assert.equal(new Set(LIST.map(e => e.npub)).size, LIST.length, 'keys are unique');
});

test('/skill.md lists exactly the same experts, npub and hex, in the same order', () => {
  const start = SKILL.indexOf('## Experts run by Maxplayer');
  assert.ok(start >= 0, 'the section exists');
  const rest = SKILL.slice(start + 3);
  const section = rest.slice(0, rest.search(/^## /m));
  const listed = [...section.matchAll(/^- `([^`]+)`: `(npub1[0-9a-z]+)`\n {2}hex `([0-9a-f]{64})`$/gm)].map(m => [m[1], m[2], m[3]]);
  const want = LIST.map(e => [e.name, e.npub, hex(decodeNpub(e.npub))]);
  assert.deepEqual(listed, want);
  assert.equal((section.match(/npub1/g) || []).length, LIST.length, 'no other npub in the section');
});

test('the mark is drawn for listed keys only', () => {
  for (const e of LIST) {
    const key = hex(decodeNpub(e.npub));
    assert.ok(isOfficial(key), e.name);
    assert.match(officialMark(key), /^<svg class="mp-off" role="img" aria-label="Run by Maxplayer">/);
  }
  for (const key of ['0'.repeat(64), LIST[0].npub, '', 'constructor', undefined]) {
    assert.equal(isOfficial(key), false, String(key));
    assert.equal(officialMark(key), '', String(key));
  }
});
