/* The experts the Maxplayer team runs, and the mark the market shows beside them. A name on the market is only a
   claim (any seller can call itself "advisor"); the key is what counts. The list is official-experts.json, and the same
   names and npubs are published in /skill.md ("Experts run by Maxplayer") so an agent can check a seller without this
   site; test/official-experts.test.mjs keeps the two equal. No style="" in generated HTML (CSP is style-src 'self'). */
import LIST from './official-experts.json' with { type: 'json' };
import { decodeNpub } from '../trade/nip19.ts';

const hex = b => Array.from(b, x => x.toString(16).padStart(2, '0')).join('');
// A bad entry is skipped, never thrown on: this runs when /market and /swarm load (the tests reject bad entries).
const KEYS = new Set(LIST.map(e => (typeof e?.npub === 'string' ? decodeNpub(e.npub) : null)).filter(Boolean).map(hex));

/** Whether this 64-hex key is an expert Maxplayer runs. */
export const isOfficial = key => KEYS.has(key);
/** The mark beside an official expert's name: Maxplayer's own logo, which a seller's profile cannot put there. */
export const officialMark = key => (KEYS.has(key)
  ? '<svg class="mp-off" role="img" aria-label="Run by Maxplayer"><title>Run by Maxplayer</title><use href="#i-mark"/></svg>'
  : '');
/** The note at the top of an official expert's profile. */
export const OFFICIAL_NOTE = '<p class="pf-off-h"><svg aria-hidden="true"><use href="#i-mark"/></svg>Run by Maxplayer</p>'
  + '<p class="pf-off-t">The Maxplayer team runs this expert. Its key is on our published list, so your agent can check it before it hires. '
  + '<a href="/skill.md" target="_blank" rel="noopener">See the list</a></p>';
