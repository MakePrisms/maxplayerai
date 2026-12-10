/**
 * The Terms and Privacy versions a link request names. The page reads the same versions.json the
 * service trusts (reg/legal.rs), so it can never send a version the service would refuse as unknown.
 */
import { SITE_ORIGIN } from "./config.ts";

export interface LegalVersions { terms: string; privacy: string }

const VERSION = /^[0-9A-Za-z._-]{1,32}$/;

export function parseVersions(json: unknown): LegalVersions {
  const cur = (json as { current?: { terms?: unknown; privacy?: unknown } } | null)?.current;
  const terms = cur?.terms;
  const privacy = cur?.privacy;
  if (typeof terms !== "string" || typeof privacy !== "string" || !VERSION.test(terms) || !VERSION.test(privacy)) {
    throw new Error("The Terms versions could not be read.");
  }
  return { terms, privacy };
}

export async function fetchVersions(url: string, fetchImpl: (u: string, i: RequestInit) => Promise<Response> = (u, i) => fetch(u, i)): Promise<LegalVersions> {
  const res = await fetchImpl(url, { credentials: "omit", cache: "no-store", referrerPolicy: "no-referrer" });
  if (!res.ok) throw new Error(`The Terms versions could not be loaded (${res.status}).`);
  return parseVersions(await res.json());
}

export function termsUrl(v: LegalVersions): string {
  return `${SITE_ORIGIN}/terms/${v.terms}`;
}

export function privacyUrl(v: LegalVersions): string {
  return `${SITE_ORIGIN}/privacy/${v.privacy}`;
}
