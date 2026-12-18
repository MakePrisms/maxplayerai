import { servingFromTags } from "../../web/app/src/model/serving.mjs";
import { seatSlotsFromTags } from "../../web/app/src/model/seats.mjs";

const clean = (s, size) => typeof s === "string"
  ? s.replace(/[\p{Cc}\p{Cf}]/gu, " ").replace(/\s+/gu, " ").trim().slice(0, size)
  : "";

export function listing(beat, profile) {
  const { tags, pubkey: key, created_at: at } = beat;
  const values = (tag) => tags.filter((t) => t[0] === tag);
  const one = (tag) => {
    const rows = values(tag);
    return rows.length === 1 && rows[0].length === 2 ? rows[0][1] : undefined;
  };
  // Mirror web/account/src/community.ts: zero rate alone is NOT free.
  const price = one("rate");
  const rate = /^(0|[1-9]\d*)$/.test(price) && Number.isSafeInteger(Number(price))
    ? Number(price) : null;
  const free = rate === 0 && one("takes_payment") === "none";
  const availability =
    one("v") !== "1" || one("d") !== "maxplayer-seller" ? "Unknown" :
    one("accepting") !== "y" || servingFromTags(tags).state === "not_serving" ? "Unavailable" :
    one("admits_targeted") !== "open" ? "Restricted" :
    seatSlotsFromTags(tags)?.free === 0 ? "Busy" : "Available";
  let info;
  try {
    if (profile?.pubkey === key) info = JSON.parse(profile.content);
  } catch { /* Profiles are optional and untrusted. */ }
  const skills = [...new Set(["agents", "harness_family", "capabilities"]
    .flatMap((k) => values(k).flatMap((t) => t.slice(1)))
    .map((s) => clean(s, 32)).filter(Boolean))].slice(0, 10).join(" · ");
  return {
    key, at, rate, free, availability, skills,
    name: clean(info?.display_name, 60) || clean(info?.name, 60),
    about: clean(info?.about, 180),
  };
}
