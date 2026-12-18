// Operator-pinned, expiring pilot catalog. Network pairing only in an explicitly packaged live build.
const directoryOrigin = /* DIRECTORY */ null;
const endpoint = /* PAIR */ null;
const catalog = /* PINNED */ [];
export const inject = ["react", "pages", "relay"];
const hex = /^[0-9a-f]{64}$/;
const uuid = /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const title = (e) => "Maxplayer Experts · @" + e.handle;
const pending = new Set();

export function validSeller(e) {
  return (
    typeof e.key === "string" &&
    typeof e.handle === "string" &&
    hex.test(e.key) &&
    /^[a-z][a-z0-9-]{1,30}$/.test(e.handle) &&
    e.sats === 0 &&
    Number.isSafeInteger(e.until) &&
    /^\d{10}$/.test(String(e.until))
  );
}
export function valid(e) {
  return (
    /^https:\/\/[a-z0-9.-]+(?::[0-9]{1,5})?$/.test(e.origin) &&
    uuid.test(e.channel) &&
    (e.additionalChannels === undefined ||
      (Array.isArray(e.additionalChannels) &&
        e.additionalChannels.length <= 49 &&
        e.additionalChannels.every(
          (id) => typeof id === "string" && uuid.test(id),
        ) &&
        new Set(e.additionalChannels).size === e.additionalChannels.length)) &&
    hex.test(e.viewer) &&
    e.viewer !== e.key &&
    validSeller(e)
  );
}
export function rule(e, threaded = false, shared = false) {
  if (!valid(e)) throw Error("Invalid listing");
  const prefix = "@" + e.handle + " ";
  return [
    "name: " + title(e),
    "enabled: true",
    "trigger:",
    "  on: message_posted",
    "  filter: 'trigger_author == \"" +
      e.viewer +
      '" && ' +
      (threaded || shared ? "" : "trigger_is_reply == false && ") +
      'str_starts_with(trigger_text, "' +
      prefix +
      '") && str_len(trigger_text) > ' +
      prefix.length +
      ' && str_len(trigger_text) <= 400 && trigger_timestamp < "' +
      e.until +
      "\"'",
    "steps:",
    "  - id: ask",
    ...(shared ? ['    if: "trigger_is_reply == false"'] : []),
    "    action: send_dm",
    '    to: "' + e.key + '"',
    '    text: "' + (threaded ? "vps-thread-v1" : "vps-ai-v1") +
      ' {{trigger.channel_id}} {{trigger.message_id}} {{trigger.text}}"',
    ...(shared ? [
      "  - id: followup",
      '    if: "trigger_is_reply == true"',
      "    action: send_dm",
      '    to: "' + e.key + '"',
      '    text: "vps-channel-v2 {{trigger.channel_id}} {{trigger.message_id}} {{trigger.text}}"',
    ] : []),
    "",
  ].join("\n");
}
function activeOrigin(s) {
  if (
    s.status !== "ready" ||
    s.cached ||
    s.denied ||
    !s.session ||
    !hex.test(s.viewer)
  )
    return;
  const suffix = ":" + s.viewer;
  const raw =
    s.origin ??
    (s.scope?.endsWith(suffix) ? s.scope.slice(0, -suffix.length) : undefined);
  if (!raw || (s.scope !== undefined && s.scope !== raw + suffix)) return;
  const origin = raw.replace(/\/$/, "");
  return /^https:\/\/[a-z0-9.-]+(?::[0-9]{1,5})?$/.test(origin)
    ? origin
    : undefined;
}
function matches(s, e) {
  return s.viewer === e.viewer && !!e.origin && activeOrigin(s) === e.origin;
}
export function bindRoute(s, e, channel) {
  const origin = activeOrigin(s);
  if (
    !origin ||
    (e.scope !== "active" && (!matches(s, e) || !approved(e, channel)))
  )
    return;
  const route = { ...e, origin, viewer: s.viewer, channel };
  if (valid(route)) return route;
}
class PilotError extends Error {}
function requireState(ok, reason) {
  if (!ok) throw new PilotError(reason);
}
const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
async function receipt(w, id, check) {
  for (let i = 0; i < 60; i++) {
    check();
    const op = w.operations.snapshot().find((x) => x.eventId === id);
    if (op?.outcome === "succeeded") return;
    requireState(
      !op || op.outcome === "pending",
      "Not confirmed. Inspect Buzz Workflows before retrying.",
    );
    await pause(250);
  }
  throw new PilotError(
    "Delivery uncertain. Check Buzz Workflows before retrying.",
  );
}
const roleLabel = (c) =>
  c.visibility === "public" ? "Public · Participate" : "Private · Post only";
function eligible(list, c) {
  return (
    list.status === "ready" &&
    ["private", "public"].includes(c?.visibility) &&
    c.channelType === "stream" &&
    !c.archived &&
    !c.pending &&
    !c.metadataPending &&
    !c.metadataCached &&
    !c.readOnly &&
    !c.cached &&
    !c.huddle &&
    ["owner", "admin"].includes(c.viewerRole) &&
    uuid.test(c.id)
  );
}
const approved = (e, id) =>
  e.scope === "active" ||
  id === e.channel ||
  e.additionalChannels?.includes(id) === true;
const emptyList = () => null;
const noSubscription = () => () => {};
export function choices(list, e) {
  if (list?.status !== "ready") return [];
  return list.channels
    .filter((c) => eligible(list, c) && (!e.enabled || approved(e, c.id)))
    .sort((a, b) => safeName(a).localeCompare(safeName(b)));
}
// No question text, channel names, signing keys or Buzz credentials.
class AdmissionNeeded extends PilotError {}
export function membershipTarget(origin, viewer) {
  return {
    version: 1,
    kind: "settings",
    section: "buzz.moderation/membership",
    scope: { communityOrigin: origin, viewer },
    route: { version: 1, params: "direct" },
  };
}
export function pairing(host, url) {
  return async (phase, e, check) => {
    check();
    requireState(host?.request, "Use Buzz Desktop for setup.");
    const { origin, viewer, channel, key, handle, until } = e;
    const body = JSON.stringify({
      phase,
      ...(e.threaded ? { threaded: true } : {}),
      origin,
      viewer,
      channel,
      key,
      handle,
      until,
    });
    let result;
    try {
      result = await host.request({
        url: url + "/pair",
        method: "POST",
        headers: {
          "Content-Type": "application/json",
        },
        body,
        timeoutMs: 25000,
      });
    } catch {
      throw new PilotError(
        "Seller unavailable. Check channel membership before retrying.",
      );
    }
    check();
    if (result?.status === 403)
      throw new PilotError("This Buzz account is not enabled for the pilot.");
    if (result?.status === 409)
      throw new PilotError(
        "Could not verify community access. Check Membership and retry.",
      );
    requireState(
      result?.status === 200 && result.body === body,
      "Seller did not confirm. Check channel membership and retry.",
    );
  };
}

export async function configure(
  relay,
  captured,
  e,
  remove = false,
  access = "private",
  pair,
  available = () => true,
) {
  const isPublic = access === "public";
  const grant = isPublic ? "member" : "writer";
  const label = isPublic ? "Participate" : "Post only";
  const { channel: id, key } = e;
  const s = captured.session;
  const check = () => {
    const now = relay.snapshot();
    requireState(
      valid(e) && matches(now, e) && now.session === s,
      "Community or account changed.",
    );
    if (remove) return;
    requireState(available(), "Refresh the directory and check availability.");
    requireState(
      e.enabled === true && Date.now() < e.until * 1000,
      "Route is not active.",
    );
    const list = s.channels.list(),
      c = list.channels.find((x) => x.id === id);
    requireState(
      eligible(list, c) && c.visibility === access,
      "Channel or visibility changed. Select it again as owner or admin.",
    );
  };
  check();
  const lock = [e.origin, id, e.viewer, key].join("/");
  requireState(!pending.has(lock), "Action already pending.");
  pending.add(lock);
  let view;
  try {
    const w = s.workflows,
      m = s.memberAdministration;
    requireState(
      w?.availability?.definitions &&
        w.availability[remove ? "delete" : "save"] &&
        w.operations,
      "Update Buzz Desktop to manage workflows.",
    );
    view = w.definitions(id);
    const threaded = isPublic && !!pair;
    const route = threaded ? { ...e, threaded: true } : e;
    const yaml = rule(e, threaded, !isPublic && !!pair);
    async function definitions() {
      await view.refresh();
      check();
      const r = view.snapshot();
      requireState(
        r.status === "ready" && r.data.partial === false,
        "Incomplete workflow list. Refresh Buzz.",
      );
      return r.data.items.filter(
        (x) => x.owner === e.viewer && x.channelId === id,
      );
    }
    const existing = await definitions();
    const exact = existing.filter((x) => x.yaml === yaml);
    if (remove) {
      requireState(
        exact.length === 1 && w.permissions.canDelete(exact[0]),
        "No unique matching rule. Check Workflows.",
      );
      check();
      await receipt(w, w.delete(exact[0]), check);
      return "Rule removed. Channel membership remains; remove separately in Manage members.";
    }
    const unique = (rows) =>
      requireState(
        !rows.some(
          (x) =>
            x.yaml
              .split(/\r?\n/)
              .some((line) => line.trim() === "name: " + title(e)) ||
            (x.yaml.includes("send_dm") && x.yaml.includes(key)),
        ),
        "A rule already targets this expert. Inspect Workflows before adding another.",
      );
    unique(existing);
    requireState(m?.available, "Member administration unavailable.");
    async function role() {
      await m.refresh(id);
      check();
      const a = m.snapshot(id);
      requireState(
        a.status === "ready" &&
          a.authority.canManage &&
          a.authority.canGrantWriter === !isPublic &&
          !["pending", "uncertain"].includes(a.operation?.status),
        "Cannot verify " + label + " permission.",
      );
      return a.authority.roles[key];
    }
    if (pair) {
      requireState(
        e.scope === "active",
        "Automatic setup requires a portable listing.",
      );
      const before = await role();
      requireState(
        before === undefined || before === grant,
        "Check existing seller role.",
      );
      // Keep roster data inside Buzz. Only offer admission for a verified
      // missing member, not for a timeout or seller connection failure.
      const author = s.relayAuthor;
      requireState(hex.test(author) && s.read, "Cannot check community membership.");
      const [roster] = await s.read(
        [{ kinds: [13534], authors: [author], limit: 1 }],
        { fresh: true },
      );
      check();
      requireState(
        roster?.kind === 13534 && roster.pubkey === author &&
          roster.tags.some(([t, p]) => t === "member" && p === e.viewer),
        "Cannot verify community membership.",
      );
      if (!roster.tags.some(([t, p]) => t === "member" && p === key))
        throw new AdmissionNeeded("Community approval required.");
      await pair("check", route, check);
      check();
    }
    if ((await role()) === undefined) {
      check();
      await m.run(
        id,
        { pubkey: key, expectedRole: "absent", role: grant },
        undefined,
        () => {
          try {
            check();
            return true;
          } catch {
            return false;
          }
        },
      );
      const op = m.snapshot(id).operation;
      requireState(
        op?.status === "confirmed" &&
          op.change.pubkey === key &&
          op.change.role === grant,
        label + " not confirmed. Check Manage members.",
      );
    }
    unique(await definitions());
    requireState(
      (await role()) === grant,
      "Expert must have " + label + ". No roles were overwritten.",
    );
    check();
    if (pair) {
      await pair("listen", route, check);
      check();
      unique(await definitions());
      requireState(
        (await role()) === grant,
        "Expert access changed before save.",
      );
      check();
    }
    await receipt(w, w.save({ channelId: id, yaml }), check);
    requireState(
      (await definitions()).some((x) => x.yaml === yaml),
      "Save acknowledged; check Workflows for confirmation.",
    );
    return "Rule saved. Test with a new message starting @" + e.handle + " ";
  } finally {
    pending.delete(lock);
    view?.dispose();
  }
}

// The packager embeds the same official mark that ships as icon.png.
const logo = "PINNED_LOGO";

// Mirror web/account/src/chat.ts expertsPanel and account.css, without global CSS.
const label = (e) =>
  e.handle
    .split("-")
    .filter(Boolean)
    .map((word) =>
      word === "vps"
        ? word.toUpperCase()
        : word[0].toUpperCase() + word.slice(1),
    )
    .join(" ");
const safeName = (c) =>
  String(c?.name ?? "unavailable").replace(/[\p{Cc}\p{Cf}]/gu, "");
// Discovery never supplies a route, handle, price cap, or permission. Join by
// exact public key only; keep seller-supplied text separate from operator pins.
export async function fetchDirectory(host, url) {
  const result = await host.request({
    url: url + "/directory", method: "GET", timeoutMs: 15000,
  });
  if (result.status !== 200 || typeof result.body !== "string" || result.body.length > 262144)
    throw Error("Directory unavailable");
  const { asOf, sellers } = JSON.parse(result.body);
  const now = Math.floor(Date.now() / 1000);
  if (!Number.isSafeInteger(asOf) || Math.abs(asOf - now) > 60 ||
      !Array.isArray(sellers) || sellers.length > 100)
    throw Error("Invalid directory");
  const byKey = new Map();
  for (const { key, name, about, skills, rate, free, availability, at } of sellers) {
    if (typeof key !== "string" || !hex.test(key) || byKey.has(key) ||
        ![name, about, skills].every((t) => typeof t === "string" &&
          t.length <= 400 && !/[\p{Cc}\p{Cf}]/u.test(t)) ||
        !Number.isSafeInteger(at) || at > asOf + 60 || at > now + 60 ||
        (rate !== null && (!Number.isSafeInteger(rate) || rate < 0)) ||
        typeof free !== "boolean" || (free && rate !== 0) ||
        !["Available", "Busy", "Restricted", "Unavailable", "Unknown"].includes(availability))
      throw Error("Invalid listing");
    byKey.set(key, { key, name, about, skills, rate, free, availability, at });
  }
  return { asOf, byKey };
}

const freshBeat = (seller) => seller && Math.floor(Date.now() / 1000) <= seller.at + 750;
const terms = (seller) => {
  const price = seller.free ? "Free" : seller.rate === null ? "Rate unknown" :
    seller.rate === 0 ? "0 sats · Payment terms unconfirmed" : seller.rate + " sats minimum";
  return price + " · " + (freshBeat(seller) ? seller.availability : "Offline");
};

export function apply(ctx) {
  const { react: R, relay } = ctx,
    h = R.createElement;
  const edge = "1px solid rgba(255,255,255,.09)";
  const fine = {
    fontSize: 14,
    lineHeight: 1.45,
    color: "#d2d2ce",
    margin: 0,
    overflowWrap: "anywhere",
  };
  const bar = {
    display: "flex",
    alignItems: "center",
    gap: 12,
    flexWrap: "wrap",
  };
  const handle = {
    font: '12px/1.4 "SF Mono",ui-monospace,Menlo,Consolas,monospace',
    color: "#ffdf00",
    overflowWrap: "anywhere",
  };
  ctx.pages.register({
    id: "main",
    title: "Maxplayer Experts",
    icon: logo,
    primary: true,
    component: function Experts() {
      const s = R.useSyncExternalStore(
        relay.subscribe,
        relay.snapshot,
        relay.snapshot,
      );
      const [query, search] = R.useState(null),
        [selection, select] = R.useState(null);
      const [status, set] = R.useState(null),
        [busy, wait] = R.useState(false);
      const [directory, showDirectory] = R.useState(null);
      const market = directory?.byKey;
      const available = (e) => {
        if (!directoryOrigin) return true;
        const seller = market?.get(e.key);
        return seller?.free && freshBeat(seller) && seller.availability === "Available";
      };
      const live = (e) => e.enabled === true && Date.now() < e.until * 1000 && available(e);
      async function refresh() {
        if (busy) return;
        wait(true);
        select(null);
        showDirectory({ loading: true });
        try {
          showDirectory(await fetchDirectory(ctx.host, directoryOrigin));
        } catch {
          showDirectory({ error: true });
        } finally {
          wait(false);
        }
      }
      const origin = activeOrigin(s);
      const listings = catalog.filter((e) =>
        e.scope === "active"
          ? !!origin && validSeller(e) && s.viewer !== e.key
          : valid(e) && matches(s, e),
      );
      const service = listings.length ? s.session.channels : null;
      const list = R.useSyncExternalStore(
        service?.subscribeList ?? noSubscription,
        service?.list ?? emptyList,
        emptyList,
      );
      const preview = !listings.some(live);
      const term = query?.trim().toLowerCase() ?? "";
      const pins = new Map(listings.map((e) => [e.key, e]));
      const rows = [...new Set([...pins.keys(), ...(market?.keys() ?? [])])]
        .map((key) => {
          const pin = pins.get(key);
          const seller = market?.get(key);
          const name = pin ? label(pin) : seller.name || "Unnamed seller";
          const info = seller ? terms(seller) : directoryOrigin
            ? market ? "No recent listing" : "Availability not checked"
            : live(pin) ? "Free expert" : "Free expert · Preview";
          return { key, pin, seller, name, info };
        })
        .filter(({ key, pin, seller, name, info }) =>
          [key, pin && "@" + pin.handle, seller?.name, seller?.about, seller?.skills, name, info]
            .some((t) => t?.toLowerCase().includes(term)));
      if (query !== null) rows.sort((a, b) => a.name.localeCompare(b.name));
      const selected =
        selection?.session === s.session &&
        selection?.origin === origin &&
        selection?.viewer === s.viewer &&
        listings.includes(selection?.entry)
          ? selection.entry
          : null;
      function button(
        text,
        onClick,
        primary = false,
        disabled = false,
        style = {},
        aria = text,
      ) {
        return h(
          "button",
          {
            type: "button",
            onClick,
            disabled: busy || disabled,
            "aria-label": aria,
            style: {
              font: "inherit",
              fontWeight: 500,
              fontSize: 15,
              letterSpacing: "-.012em",
              lineHeight: 1.2,
              padding: "0 17px",
              minHeight: 40,
              borderRadius: 24,
              border: 0,
              color: primary ? "#111" : "#fff",
              background: primary ? "#fff" : "transparent",
              boxShadow: primary
                ? "none"
                : "inset 0 0 0 1px rgba(255,255,255,.18)",
              opacity: busy || disabled ? 0.45 : 1,
              cursor: busy || disabled ? "default" : "pointer",
              ...style,
            },
          },
          text,
        );
      }
      function switchView(next) {
        search(next);
        select(null);
        set(null);
      }
      const options = selected ? choices(list, selected) : [];
      const chosen = selected
        ? options.filter((c) => selection.ids.includes(c.id))
        : [];
      const complete =
        chosen.length > 0 &&
        chosen.length === selection.ids.length &&
        chosen.every((c) => selection.visibility[c.id] === c.visibility);
      const publicTargets = chosen.filter((c) => c.visibility === "public");
      const needsConsent =
        publicTargets.length > 0 &&
        !selection?.remove &&
        !selection?.participate;
      async function commit() {
        if (
          !selected ||
          busy ||
          !selection.review ||
          needsConsent ||
          !complete ||
          !selected.enabled ||
          (!selection.remove && !live(selected))
        )
          return;
        const results = [];
        let admission = false;
        const report = (text) =>
          set({ session: s.session, origin, viewer: s.viewer, text });
        wait(true);
        try {
          for (const c of chosen) {
            const name = "#" + safeName(c);
            report([...results, name + ": Checking Buzz…"].join("\n"));
            try {
              const fresh = s.session.channels.list();
              const current = fresh.channels.find((x) => x.id === c.id);
              requireState(
                approved(selected, c.id) &&
                  eligible(fresh, current) &&
                  current.name === c.name &&
                  current.visibility === c.visibility,
                "Channel changed. Review permissions.",
              );
              const route = bindRoute(s, selected, c.id);
              requireState(route, "Invalid community or channel.");
              const result = await configure(
                relay,
                s,
                route,
                selection.remove,
                c.visibility,
                endpoint
                  ? pairing(ctx.host, endpoint)
                  : undefined,
                () => available(selected),
              );
              results.push(name + ": " + result);
            } catch (err) {
              if (err instanceof AdmissionNeeded && !results.length) {
                admission = true;
                select({ ...selection, admission: true });
                set(null);
                return;
              }
              results.push(
                name +
                  ": " +
                  (err instanceof PilotError
                    ? err.message
                    : "Not confirmed. Check Buzz Workflows and Manage members."),
              );
              if (
                activeOrigin(relay.snapshot()) !== origin ||
                relay.snapshot().viewer !== s.viewer ||
                relay.snapshot().session !== s.session
              )
                break;
            }
          }
          report(results.join("\n"));
        } finally {
          wait(false);
          if (!admission) select(null);
        }
      }
      function picker(e) {
        const update = (patch) => select({ ...selection, ...patch });
        return h(
          "div",
          {
            style: {
              gridColumn: "1 / -1",
              borderTop: edge,
              marginTop: 10,
              paddingTop: 14,
              display: "grid",
              gap: 10,
              minWidth: 0,
            },
          },
          h("strong", null, "Choose channels"),
          h(
            "p",
            { style: fine },
            "Channels you manage on " +
              origin +
              ". Nothing is selected by default.",
          ),
          options.length
            ? h(
                "div",
                {
                  role: "group",
                  "aria-label": "Channels",
                  style: { maxHeight: 230, overflowY: "auto" },
                },
                ...options.map((c) =>
                  h(
                    "label",
                    {
                      key: c.id,
                      style: {
                        ...bar,
                        minHeight: 44,
                        cursor: "pointer",
                        borderBottom: edge,
                        flexWrap: "nowrap",
                      },
                    },
                    h("input", {
                      type: "checkbox",
                      checked: selection.ids.includes(c.id),
                      style: {
                        accentColor: "#ffdf00",
                        width: 18,
                        height: 18,
                        flexShrink: 0,
                      },
                      onChange: (ev) =>
                        update({
                          visibility: {
                            ...selection.visibility,
                            [c.id]: c.visibility,
                          },
                          participate: false,
                          ids: ev.target.checked
                            ? [...selection.ids, c.id]
                            : selection.ids.filter((id) => id !== c.id),
                        }),
                    }),
                    h(
                      "bdi",
                      { style: { overflowWrap: "anywhere" } },
                      "#" + safeName(c),
                    ),
                    h(
                      "span",
                      {
                        style: {
                          ...fine,
                          marginLeft: "auto",
                          textAlign: "right",
                          fontSize: 13,
                        },
                      },
                      roleLabel(c),
                    ),
                    options.filter((x) => safeName(x) === safeName(c)).length >
                      1 && h("code", { style: fine }, c.id),
                  ),
                ),
              )
            : h(
                "p",
                { role: "status", style: fine },
                list?.status === "ready"
                  ? "No eligible channels."
                  : "Waiting for Buzz to sync channels…",
              ),
          selection.ids.length > 0 &&
            !complete &&
            h(
              "p",
              { role: "alert", style: fine },
              "Channel permissions changed. Cancel and select again.",
            ),
          h(
            "div",
            { style: bar },
            button(
              "Review" + (chosen.length ? " (" + chosen.length + ")" : ""),
              () => update({ review: true, remove: false }),
              true,
              !complete || (e.enabled && !live(e)),
            ),
            button("Cancel", () => select(null)),
            e.enabled &&
              button(
                "Stop forwarding",
                () => update({ review: true, remove: true }),
                false,
                !complete,
              ),
          ),
        );
      }
      function review(e) {
        if (!selection.review || !complete) return picker(e);
        const remove = selection.remove;
        return h(
          "div",
          {
            style: {
              gridColumn: "1 / -1",
              borderTop: edge,
              marginTop: 10,
              paddingTop: 14,
              display: "grid",
              gap: 10,
              minWidth: 0,
            },
          },
          h(
            "strong",
            { style: { fontSize: 16, overflowWrap: "anywhere" } },
            remove
              ? "Stop forwarding in " +
                  chosen
                    .map((c) => "#" + safeName(c) + " (" + roleLabel(c) + ")")
                    .join(", ") +
                  "?"
              : "Add @" +
                  e.handle +
                  " to " +
                  chosen
                    .map((c) => "#" + safeName(c) + " (" + roleLabel(c) + ")")
                    .join(", ") +
                  "?",
          ),
          h(
            "p",
            { style: fine },
            remove
              ? "Only your matching rules will be removed. Revoke channel access separately in Manage members."
              : "Only the selected channels on " +
                  origin +
                  (endpoint
                    ? ". Setup sends this community address, your public key, selected channel IDs, expert identity and deadline to " +
                      endpoint +
                      ". Community admission may also grant access to default channels."
                    : ". Confirm the seller is enrolled here.") +
                  " Experts can post without being tagged." +
                  (chosen.some((c) => c.visibility === "private")
                    ? " Private channels grant Post only, without history access."
                    : ""),
          ),
          !remove && selection.admission &&
            h("div", { style: fine },
              "A community admin must add this expert once as a Member. Check default channel access first. Copy the public key, then open Membership → Add directly.",
              h("input", {
                readOnly: true, value: e.key, "aria-label": "Expert public key",
                onFocus: (ev) => ev.target.select(),
                style: { width: "100%", margin: "8px 0" },
              }),
              button("Open Membership", () => {
                const current = relay.snapshot();
                if (current.session === s.session && current.viewer === s.viewer &&
                    activeOrigin(current) === origin)
                  void ctx.navigation.open(membershipTarget(origin, s.viewer));
              }),
            ),
          !remove &&
            publicTargets.length > 0 &&
            h(
              "label",
              {
                style: {
                  ...fine,
                  display: "flex",
                  gap: 10,
                  alignItems: "start",
                  cursor: "pointer",
                },
              },
              h("input", {
                type: "checkbox",
                checked: selection.participate,
                disabled: busy,
                style: {
                  accentColor: "#ffdf00",
                  flexShrink: 0,
                  width: 18,
                  height: 18,
                },
                onChange: (ev) =>
                  select({ ...selection, participate: ev.target.checked }),
              }),
              "I agree to grant Participate in the selected public channels. The expert can read history and untagged messages. Membership can persist if a channel becomes private.",
            ),
          !remove &&
            h(
              "p",
              { style: fine },
              "Start with @" + e.handle + " and a space (up to 400 bytes). Typed text counts. " +
                (endpoint
                  ? "Tagged posts and thread replies are forwarded. " +
                    (publicTargets.length ? "Public: repeat the tag in a thread to continue its session. " : "") +
                    (chosen.some(c => c.visibility === "private")
                      ? "Private: your questions share one session per expert and channel. Tagged follow-ups go under your one answered question, even if you tag from another thread. Otherwise answers appear at the channel top level. "
                      : "")
                  : "Only top-level messages are forwarded. Questions in each channel share a pilot session. ") +
                "Buzz copies the text and routing IDs to a visible workflow DM for private AI processing. The DM can outlast the post. No payment.",
            ),
          h(
            "details",
            null,
            h(
              "summary",
              { style: { ...fine, cursor: "pointer" } },
              "Verify identity",
            ),
            h(
              "div",
              { style: { ...handle, marginTop: 6 } },
              origin,
              h("br"),
              "Channel IDs: ",
              chosen.map((c) => c.id).join(", "),
              h("br"),
              "Expert: ",
              e.key,
            ),
          ),
          !remove &&
            h(
              "p",
              { style: fine },
              live(e)
                ? "Until " +
                    new Date(e.until * 1000).toUTCString() +
                    ". Uninstalling won’t stop the rule."
                : "Preview only. Nothing will be added. Check Workflows for existing rules.",
            ),
          h(
            "div",
            { style: bar },
            button(
              remove ? "Remove rule" : selection.admission ? "Retry setup" : "Enable for me",
              commit,
              true,
              needsConsent ||
                !e.enabled ||
                (!remove && !live(e)),
            ),
            button("Back", () =>
              select({
                ...selection,
                review: false,
                remove: false,
                participate: false,
              }),
            ),
            button("Cancel", () => select(null)),
          ),
        );
      }
      function row({ key, pin: e, seller, name, info }, i) {
        return h(
          "li",
          {
            key,
            style: {
              display: "grid",
              gridTemplateColumns: "minmax(0,1fr) auto",
              alignItems: "center",
              gap: "4px 12px",
              padding: "14px 16px",
              borderTop: i ? edge : 0,
            },
          },
          h(
            "div",
            {
              style: {
                ...bar,
                alignItems: "baseline",
                gap: "2px 8px",
                minWidth: 0,
                overflowWrap: "anywhere",
              },
            },
            h(
              "strong",
              {
                style: {
                  fontSize: 16,
                  letterSpacing: "-.02em",
                  fontWeight: 600,
                },
              },
              name,
            ),
            h("span", { style: handle, title: key },
              e ? "@" + e.handle : key.slice(0, 10) + "…" + key.slice(-6)),
          ),
          h("div", { style: { ...fine, minWidth: 0 } },
            h("p", { style: { margin: 0, color: "#fff" } }, info),
            seller?.about && h("p", { style: { margin: "4px 0" } }, seller.about),
            seller?.skills && h("span", { style: { color: "#aaa" } }, seller.skills),
          ),
          !e ? h("span", {
            style: { ...fine, gridColumn: 2, gridRow: "1 / 3", fontSize: 13 },
          }, "Browse only") : button(
            directoryOrigin && !live(e) ? "Manage" : "Add",
            () => {
              select({
                entry: e,
                session: s.session,
                origin,
                viewer: s.viewer,
                ids: [],
                visibility: {},
                participate: false,
                review: false,
                remove: false,
              });
              set(null);
            },
            true,
            false,
            { gridColumn: 2, gridRow: "1 / 3", minWidth: 78 },
            (directoryOrigin && !live(e) ? "Manage @" : "Add @") + e.handle,
          ),
          selected === e && review(e),
        );
      }
      return h(
        "section",
        {
          "aria-label": "Maxplayer experts",
          style: {
            boxSizing: "border-box",
            display: "flex",
            flexDirection: "column",
            gap: 12,
            width: "100%",
            maxWidth: 680,
            margin: "24px auto",
            padding: "clamp(14px,3%,24px)",
            colorScheme: "dark",
            background: "#1a1a1a",
            color: "#fff",
            fontFamily:
              '"Instrument Sans","Helvetica Neue",Helvetica,Arial,sans-serif',
            lineHeight: 1.4,
            borderRadius: 20,
          },
        },
        h(
          "div",
          { style: { ...bar, gap: 10 } },
          query !== null
            ? button(
                "←",
                () => switchView(null),
                false,
                false,
                {},
                "Back to Maxplayer experts",
              )
            : h("img", { src: logo, alt: "", width: 28, height: 28 }),
          h(
            "h2",
            {
              style: {
                margin: 0,
                fontSize: "clamp(18px,3vw,21px)",
                fontWeight: 550,
                letterSpacing: "-.025em",
                color: "#fff",
              },
            },
            query === null ? "Maxplayer experts" : "All experts",
          ),
          query === null &&
            button("All experts", () => switchView(""), false, false, {
              marginLeft: "auto",
              padding: "0 13px",
            }),
        ),
        directoryOrigin && h("div", { style: bar },
          button(directory?.loading ? "Refreshing…" : "Refresh directory", refresh),
          h("p", { role: "status", style: { ...fine, flex: "1 1 220px", fontSize: 13 } },
            directory?.error ? "Directory unavailable. Try refreshing again." :
            market ? market.size + " sellers · Checked " +
              new Date(directory.asOf * 1000).toLocaleTimeString() +
              ". Seller-reported details. Only pinned free experts can be added." :
            "Read public listings via " + directoryOrigin + ". No channel or account details are sent."),
        ),
        query !== null &&
          h("input", {
            type: "search",
            autoFocus: true,
            autoComplete: "off",
            value: query,
            onChange: (ev) => {
              search(ev.target.value);
              select(null);
            },
            placeholder: "Search by name, handle or specialty",
            "aria-label": "Search by name, handle or specialty",
            style: {
              boxSizing: "border-box",
              width: "100%",
              minHeight: 44,
              border: edge,
              borderRadius: 24,
              background: "#101010",
              color: "white",
              padding: "0 16px",
              fontSize: 16,
            },
          }),
        listings.length > 0 &&
          h(
            "p",
            { style: fine },
            "Choose where to add each expert. Access depends on channel visibility.",
          ),
        h(
          "ul",
          {
            style: {
              margin: 0,
              padding: 0,
              listStyle: "none",
              background: "#101010",
              border: edge,
              borderRadius: 16,
            },
          },
          rows.length
            ? rows.map(row)
            : h(
                "li",
                {
                  role: "status",
                  style: { ...fine, padding: 18, textAlign: "center" },
                },
                directoryOrigin && !market && !listings.length
                  ? directory?.loading ? "Reading seller profiles…" : "Refresh to browse Maxplayer experts."
                  : !directoryOrigin && !listings.length
                    ? "Connect to a Buzz community to see available experts."
                    : "No matching experts.",
              ),
        ),
        status?.session === s.session &&
          status?.viewer === s.viewer &&
          status?.origin === origin &&
          status &&
          listings.length > 0 &&
          h(
            "p",
            { role: "status", style: { ...fine, whiteSpace: "pre-line" } },
            status.text,
          ),
        listings.length > 0 &&
          !directoryOrigin && preview &&
          h(
            "p",
            { style: { ...fine, color: "#aaa", fontSize: 13 } },
            "Preview only. No channel permissions or workflows will change.",
          ),
      );
    },
  });
}
