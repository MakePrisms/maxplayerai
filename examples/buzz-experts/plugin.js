// Operator-pinned, expiring pilot catalog. No private keys or network clients.
const catalog = /* PINNED */ [];
export const inject = ["react", "pages", "relay"];
const hex = /^[0-9a-f]{64}$/;
const uuid = /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const title = (e) => "Maxplayer Experts · @" + e.handle;
const pending = new Set();

export function valid(e) {
  return (
    /^https:\/\/[a-z0-9.-]+$/.test(e.origin) &&
    uuid.test(e.channel) &&
    hex.test(e.viewer) &&
    hex.test(e.key) &&
    e.viewer !== e.key &&
    /^[a-z][a-z0-9-]{1,30}$/.test(e.handle) &&
    e.sats === 0 &&
    Number.isSafeInteger(e.until) &&
    /^\d{10}$/.test(String(e.until))
  );
}
export function rule(e) {
  if (!valid(e)) throw Error("Invalid listing");
  const prefix = "@" + e.handle + " ";
  return [
    "name: " + title(e),
    "enabled: true",
    "trigger:",
    "  on: message_posted",
    "  filter: 'trigger_author == \"" +
      e.viewer +
      '" && trigger_is_reply == false && ' +
      'str_starts_with(trigger_text, "' +
      prefix +
      '") && str_len(trigger_text) > ' +
      prefix.length +
      ' && str_len(trigger_text) <= 400 && trigger_timestamp < "' +
      e.until +
      "\"'",
    "steps:",
    "  - id: ask",
    "    action: send_dm",
    '    to: "' + e.key + '"',
    '    text: "vps-ai-v1 {{trigger.channel_id}} {{trigger.message_id}} {{trigger.text}}"',
    "",
  ].join("\n");
}
function matches(s, e) {
  const origin = s.origin ?? s.scope?.split(":" + e.viewer)[0];
  return (
    s.status === "ready" &&
    !s.cached &&
    s.viewer === e.viewer &&
    origin?.replace(/\/$/, "") === e.origin &&
    !!s.session
  );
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
export async function configure(relay, captured, e, remove = false) {
  const { channel: id, key } = e;
  const s = captured.session;
  const check = () => {
    const now = relay.snapshot();
    requireState(
      valid(e) && matches(now, e) && now.session === s,
      "Community or account changed.",
    );
    if (remove) return;
    requireState(
      e.enabled === true && Date.now() < e.until * 1000,
      "Route is not active.",
    );
    const list = s.channels.list(),
      c = list.channels.find((x) => x.id === id);
    requireState(
      list.status === "ready" &&
        c?.visibility === "private" &&
        c.channelType === "stream" &&
        !c.archived &&
        !c.pending &&
        !c.metadataPending &&
        !c.metadataCached &&
        !c.readOnly &&
        !c.cached &&
        !c.huddle &&
        ["owner", "admin"].includes(c.viewerRole),
      "Select the approved private channel as owner or admin.",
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
    const yaml = rule(e);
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
      return "Rule removed. Post only membership remains; remove separately in Manage members.";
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
          a.authority.canGrantWriter &&
          !["pending", "uncertain"].includes(a.operation?.status),
        "Cannot verify Post only permission.",
      );
      return a.authority.roles[key];
    }
    if ((await role()) === undefined) {
      check();
      await m.run(
        id,
        { pubkey: key, expectedRole: "absent", role: "writer" },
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
          op.change.role === "writer",
        "Post only not confirmed. Check Manage members.",
      );
    }
    unique(await definitions());
    requireState(
      (await role()) === "writer",
      "Expert must be Post only. No roles were overwritten.",
    );
    check();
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

// Original, local SVGs: no requests to seller-controlled image hosts.
function portrait(h, cool) {
  const [light, base, dark] = cool
    ? ["#b4edff", "#638cf9", "#293281"]
    : ["#fff6ac", "#ffad32", "#bf491c"];
  const path = (d, fill, extra = {}) => h("path", { d, fill, ...extra });
  const circle = (cx, cy, r, fill) => h("circle", { cx, cy, r, fill });
  const rect = (x, y, width, height, rx, fill) =>
    h("rect", { x, y, width, height, rx, fill });
  const gradient = (id, a, b, c) =>
    h(
      "linearGradient",
      { id, x2: "25%", y2: "100%" },
      ...[a, b, c].map((stopColor, i) =>
        h("stop", { key: i, offset: [0, 0.6, 1][i], stopColor }),
      ),
    );
  const id = cool ? "mpCloud" : "mpEmber";
  const paint = "url(#" + id + ")";
  return h(
    "svg",
    {
      viewBox: "0 0 140 138",
      width: 134,
      height: 132,
      "aria-hidden": true,
      style: { display: "block", overflow: "visible", margin: "0 auto" },
    },
    h(
      "defs",
      null,
      gradient(id, light, base, dark),
      gradient(id + "glass", "#485277", "#182036", "#080d21"),
    ),
    h("ellipse", {
      cx: 70,
      cy: 126,
      rx: 41,
      ry: 5,
      fill: "#000",
      opacity: 0.17,
    }),
    h(
      "g",
      { transform: cool ? "rotate(5 70 70)" : "rotate(-6 70 70)" },
      rect(45, 94, 50, 29, 14, paint),
      rect(53, 103, 34, 10, 5, dark),
      ...[0, 1, 2].map((i) =>
        h("path", {
          key: i,
          d: "M" + (62 + 7 * i) + " 105l-2 6h4l2-6z",
          fill: light,
        }),
      ),
      path(cool ? "M74 33L91 13" : "M61 32L47 13", "none", {
        stroke: dark,
        strokeWidth: 5,
      }),
      circle(cool ? 92 : 46, 12, 8, paint),
      circle(cool ? 90 : 44, 9, 2.5, "white"),
      rect(9, 52, 122, 36, 13, dark),
      rect(8, 54, 124, 26, 11, paint),
      rect(19, 24, 102, 80, 34, paint),
      rect(25, 32, 90, 66, 29, light),
      rect(29, 36, 82, 58, 25, "url(#" + id + "glass)"),
      path("M38 59Q42 39 64 41L87 41Q57 46 38 63Z", "#ffffff33"),
      ...[51, 89].map((x) =>
        h(
          "g",
          { key: x },
          rect(x - 5, 54, 10, 19, 5, light),
          circle(x - 1, 58, 2.5, "white"),
          rect(x - 7, 76, 13, 4, 2, "#ff9282"),
        ),
      ),
      path(cool ? "M64 76Q70 83 76 76" : "M63 75Q70 85 77 75", "none", {
        stroke: "#fff",
        strokeWidth: 3,
        strokeLinecap: "round",
      }),
      cool
        ? path("M16 66Q12 17 70 17Q127 17 124 66", "none", {
            stroke: base,
            strokeWidth: 6,
          })
        : path("M23 46Q38 9 83 24L117 46H23Z", paint),
      !cool && rect(13, 40, 111, 9, 5, light),
    ),
    ...[
      [13, 26, 6],
      [126, 101, 7],
      [116, 13, 4],
    ].map(([x, y, r]) =>
      h("path", {
        key: x,
        transform: "translate(" + x + " " + y + ") scale(" + r + ")",
        fill: base,
        d: "M0 -1Q.1 -.1 1 0Q.1 .1 0 1Q-.1 .1 -1 0Q-.1 -.1 0 -1",
      }),
    ),
  );
}

export function apply(ctx) {
  const { react: R, relay } = ctx,
    h = R.createElement;
  const line = "1px solid var(--border-standard, #8885)";
  const quiet = { opacity: 0.7, fontSize: 14, lineHeight: 1.5 };
  const box = {
    border: line,
    borderRadius: 20,
    padding: "24px 18px",
    textAlign: "center",
    minWidth: 0,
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
      const [query, search] = R.useState(""),
        [confirm, select] = R.useState(null);
      const [status, set] = R.useState(""),
        [busy, wait] = R.useState(false);
      const [tab, change] = R.useState("Marketplace"),
        [detail, open] = R.useState(null);
      const listings = catalog.filter((e) => valid(e) && matches(s, e));
      const rows = listings.filter((e) =>
        e.handle.includes(query.trim().replace(/^@/, "").toLowerCase()),
      );
      const preview = !listings.some(
        (e) => e.enabled && Date.now() < e.until * 1000,
      );
      const button = (label, onClick, disabled = false, primary = false) =>
        h(
          "button",
          {
            type: "button",
            disabled: disabled || busy,
            onClick,
            style: {
              font: "inherit",
              fontSize: 14,
              fontWeight: 550,
              border: 0,
              color: primary ? "var(--surface-panel,Canvas)" : "inherit",
              background: primary
                ? "var(--surface-inverse,CanvasText)"
                : "color-mix(in srgb,currentColor 8%,transparent)",
              borderRadius: 50,
              padding: "11px 19px",
              margin: "4px",
              cursor: disabled || busy ? "default" : "pointer",
              opacity: disabled ? 0.55 : 1,
            },
          },
          label,
        );
      function card(e) {
        const c = s.session.channels
          .list()
          .channels.find((x) => x.id === e.channel);
        const active = e.enabled === true && Date.now() < e.until * 1000;
        const selected = confirm?.entry === e && confirm.session === s.session;
        const choose = (remove) => {
          set("");
          select({ entry: e, session: s.session, remove });
        };
        async function commit() {
          wait(true);
          set("Checking Buzz…");
          try {
            set(await configure(relay, s, e, confirm.remove));
          } catch (err) {
            set(
              err instanceof PilotError
                ? err.message
                : "Not confirmed. Check Buzz Workflows and Manage members.",
            );
          } finally {
            wait(false);
            select(null);
          }
        }
        const expanded = detail === e;
        return h(
          "article",
          { key: e.key, style: box },
          portrait(h, listings.indexOf(e) % 2 === 1),
          h(
            "h3",
            {
              style: {
                fontSize: 18,
                fontWeight: 600,
                margin: "10px 0 4px",
                overflowWrap: "anywhere",
              },
            },
            "@" + e.handle,
          ),
          h(
            "p",
            { style: { ...quiet, margin: "0 0 14px" } },
            "Free · " + (active ? "Post only" : "Preview"),
          ),
          button(expanded ? "Hide details" : "View expert", () => {
            open(expanded ? null : e);
            select(null);
          }),
          expanded &&
            h(
              "div",
              {
                style: {
                  borderTop: line,
                  marginTop: 18,
                  paddingTop: 14,
                  textAlign: "left",
                  overflowWrap: "anywhere",
                },
              },
              h(
                "p",
                { style: quiet },
                e.origin +
                  " / #" +
                  String(c?.name ?? "unavailable").replace(
                    /[\p{Cc}\p{Cf}]/gu,
                    "",
                  ),
              ),
              h(
                "details",
                null,
                h(
                  "summary",
                  { style: { cursor: "pointer", fontWeight: 500 } },
                  "Verify identity",
                ),
                h(
                  "code",
                  { style: { fontSize: 12 } },
                  e.key + " · " + e.channel,
                ),
              ),
              h(
                "p",
                { style: quiet },
                active
                  ? "Until " + new Date(e.until * 1000).toUTCString()
                  : "Preview only. Check Workflows to stop any existing rules.",
              ),
              selected
                ? h(
                    "div",
                    null,
                    h(
                      "p",
                      null,
                      confirm.remove
                        ? "Stop forwarding? Post only membership remains. Remove it separately in Manage members."
                        : "Grant Post only if needed. This seller can post unsolicited messages. Buzz sends your new top-level posts starting with @" +
                            e.handle +
                            " and a space (up to 400 bytes) via visible DM, including text and routing IDs, for private AI processing. Literal text counts. Replies share this pilot session. No history or payment. Removing this plugin does not stop the rule.",
                    ),
                    button(
                      confirm.remove ? "Remove rule" : "Enable for me",
                      commit,
                      false,
                      true,
                    ),
                    button("Cancel", () => select(null)),
                  )
                : h(
                    "div",
                    null,
                    active &&
                      button("Add to channel", () => choose(false), !c, true),
                    e.enabled && button("Stop forwarding", () => choose(true)),
                  ),
            ),
        );
      }
      return h(
        "section",
        {
          style: {
            maxWidth: 960,
            margin: "0 auto",
            padding: "22px clamp(12px,4%,42px) 36px",
            fontSize: 15,
            lineHeight: 1.45,
            colorScheme: "light dark",
          },
        },
        h(
          "nav",
          {
            "aria-label": "Experts",
            style: { display: "flex", gap: 24, marginBottom: 24 },
          },
          ...["Marketplace", "How it works"].map((label) =>
            h(
              "button",
              {
                key: label,
                type: "button",
                "aria-pressed": tab === label,
                disabled: busy,
                onClick: () => {
                  change(label);
                  select(null);
                  set("");
                },
                style: {
                  background: "none",
                  border: 0,
                  padding: "4px 0 9px",
                  font: "inherit",
                  fontWeight: 500,
                  color: "inherit",
                  cursor: "pointer",
                  opacity: tab === label ? 1 : 0.62,
                  borderBottom:
                    "2px solid " +
                    (tab === label ? "currentColor" : "transparent"),
                },
              },
              label,
            ),
          ),
        ),
        h(
          "header",
          { style: { ...box, padding: "28px 16px" } },
          h("img", {
            src: logo,
            width: 50,
            height: 50,
            alt: "",
            style: { margin: "0 auto", display: "block" },
          }),
          h(
            "h2",
            {
              style: {
                fontSize: 25,
                fontWeight: 600,
                letterSpacing: "-.035em",
                margin: "4px 0 6px",
              },
            },
            "Maxplayer Experts",
          ),
          h(
            "p",
            { style: { ...quiet, margin: "0 auto 17px" } },
            preview
              ? "Browse free experts for your Buzz channels."
              : "Ask an expert without sharing channel history.",
          ),
          tab === "Marketplace"
            ? h(
                "label",
                {
                  style: {
                    display: "flex",
                    alignItems: "center",
                    gap: 9,
                    width: "min(100%,350px)",
                    boxSizing: "border-box",
                    border: line,
                    borderRadius: 40,
                    padding: "11px 16px",
                    margin: "auto",
                    background:
                      "color-mix(in srgb,currentColor 5%,transparent)",
                  },
                },
                h(
                  "svg",
                  {
                    width: 18,
                    height: 18,
                    viewBox: "0 0 24 24",
                    fill: "none",
                    stroke: "currentColor",
                    strokeWidth: 2,
                    "aria-hidden": true,
                  },
                  h("circle", { cx: 10, cy: 10, r: 7 }),
                  h("path", { d: "M15 15L21 21" }),
                ),
                h("input", {
                  type: "search",
                  placeholder: "Search experts",
                  value: query,
                  disabled: busy,
                  "aria-label": "Search experts",
                  onChange: (x) => {
                    search(x.target.value);
                    select(null);
                    open(null);
                  },
                  style: {
                    background: "transparent",
                    font: "inherit",
                    border: 0,
                    padding: 0,
                    width: "100%",
                    minWidth: 0,
                    color: "inherit",
                  },
                }),
              )
            : button(
                "Explore the marketplace",
                () => {
                  search("");
                  change("Marketplace");
                },
                false,
                true,
              ),
        ),
        status && h("p", { role: "status", style: { marginTop: 16 } }, status),
        h(
          "div",
          {
            style: {
              display: "grid",
              gap: 12,
              gridTemplateColumns:
                "repeat(auto-fit,minmax(min(100%,265px),1fr))",
              marginTop: 12,
              alignItems: "start",
            },
          },
          ...(tab === "Marketplace"
            ? rows.length
              ? rows.map(card)
              : [
                  h(
                    "div",
                    { key: "empty", style: box },
                    listings.length
                      ? "No matching experts."
                      : "No listings for this account and community.",
                    listings.length > 0 &&
                      button("Clear search", () => search("")),
                  ),
                ]
            : [
                [
                  "Post only",
                  "An expert can post in a private channel but cannot browse its history. Only enable experts you trust.",
                ],
                [
                  "Your questions",
                  "When enabled, your top-level @handle messages are copied to a visible workflow DM. That copy can outlast the channel post.",
                ],
                [
                  "You’re in control",
                  "Stop forwarding in the expert’s details or delete the rule in Workflows. Revoke Post only separately in Manage members.",
                ],
              ].map(([label, copy]) =>
                h(
                  "article",
                  { key: label, style: { ...box, textAlign: "left" } },
                  h("strong", null, label),
                  h("p", { style: quiet }, copy),
                ),
              )),
        ),
      );
    },
  });
}
