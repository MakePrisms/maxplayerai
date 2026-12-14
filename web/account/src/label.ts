/**
 * The account label rule, the same as the CLI's `normalize_label`
 * (crates/maxplayer-core/src/registration.rs) and the signup service's
 * (crates/maxplayer-registration/src/validate.rs): trimmed, 1–64 characters, only ASCII letters,
 * digits, space, `.`, `_` and `-`. The page checks it before sending; the service checks it again.
 * `testdata/web-rules/label.json` pins all three to the same answers.
 */
export function normalizeLabel(raw: string): string | null {
  const label = trimUnicodeWhitespace(raw);
  if (label.length === 0) return null;
  // Rust counts chars (scalar values); a JS length counts UTF-16 units.
  if ([...label].length > 64) return null;
  return /^[A-Za-z0-9 ._-]+$/.test(label) ? label : null;
}

// Rust's `str::trim` removes Unicode White_Space. JS `trim` also removes U+FEFF, which is not
// White_Space, so the page trims with Rust's set instead (label.json has a case for it).
const WS = "\\u0009-\\u000D\\u0020\\u0085\\u00A0\\u1680\\u2000-\\u200A\\u2028\\u2029\\u202F\\u205F\\u3000";
const TRIM = new RegExp(`^[${WS}]+|[${WS}]+$`, "g");

export function trimUnicodeWhitespace(s: string): string {
  return s.replace(TRIM, "");
}

/** The service's email check is the authority; this only catches typos before a request. */
export function looksLikeEmail(raw: string): boolean {
  const email = raw.trim();
  const at = email.indexOf("@");
  if (at <= 0) return false;
  const domain = email.slice(at + 1);
  return domain.includes(".") && !domain.startsWith(".") && !domain.endsWith(".") && !/\s/.test(email);
}

/** "482 913" and "482-913" are accepted, as the service does (`normalize_code`). */
export function normalizeCode(raw: string): string | null {
  const code = raw.replace(/[ -]/g, "");
  return /^[0-9]{6}$/.test(code) ? code : null;
}

/** Only team display names can have ASCII apostrophes. */
export function normalizeTeamName(raw: string): string | null {
  return normalizeLabel(raw.replaceAll("'", "_")) ? trimUnicodeWhitespace(raw) : null;
}
