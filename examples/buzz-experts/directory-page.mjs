// Standalone Buzz Desktop page. No relay session, setup actions or background reads.
import { directoryReader } from "./directory-direct.mjs";

export const inject = ["react", "pages", "host"];

function terms(s, asOf) {
  const price = s.free ? "Free" : s.rate === null ? "Rate unknown" :
    s.rate === 0 ? "0 sats · Payment terms unconfirmed" : s.rate + " sats minimum";
  return price + " · " + (asOf <= s.at + 750 ? s.availability : "Offline");
}

export function apply({ react: R, pages, host }) {
  const h = R.createElement;
  const reader = directoryReader(host);
  const gap = "var(--space-2, 8px)";
  const inset = "var(--space-panel-inset, 16px)";
  pages.register({
    id: "main", title: "Maxplayer Directory", primary: true, icon: PINNED_LOGO,
    component: function Directory() {
      const [query, search] = R.useState("");
      const [data, setData] = R.useState(null);
      const [loading, setLoading] = R.useState(false);
      const [failed, setFailed] = R.useState(false);
      const [retryAt, setRetryAt] = R.useState(reader.retryAt);
      R.useEffect(() => {
        if (!retryAt) return;
        const timer = setTimeout(() => setRetryAt(0), Math.max(0, retryAt - Date.now()));
        return () => clearTimeout(timer);
      }, [retryAt]);

      async function refresh() {
        setLoading(true);
        setFailed(false);
        try {
          const read = reader.read();
          setRetryAt(reader.retryAt);
          setData(await read);
        } catch {
          setFailed(true);
        } finally {
          setLoading(false);
        }
      }
      const term = query.trim().toLowerCase();
      const rows = data?.sellers.filter((s) =>
        [s.name, s.key, s.skills, s.about, terms(s, data.asOf)]
          .some((value) => value.toLowerCase().includes(term)));
      return h("section", {
        "aria-label": "Maxplayer Directory",
        style: { margin: "0 auto", maxWidth: 740, padding: inset, overflowWrap: "anywhere" },
      },
        h("div", { style: { display: "flex", alignItems: "center", flexWrap: "wrap", gap } },
          h("h2", { style: { marginRight: "auto" } }, "Maxplayer Directory"),
          h("button", { type: "button", disabled: loading || !!retryAt, onClick: refresh },
            loading ? "Refreshing…" : "Refresh directory"),
        ),
        h("p", null, "Browse only · Seller-reported listings from the last 24 hours. No hiring or payments."),
        !data && h("p", null,
          "Refresh to query relay.maxplayer.ai with temporary keys. No Buzz account or channel details are sent."),
        h("p", { role: "status" },
          failed ? "Refresh failed. Check your connection and system clock. " : "",
          data ? rows.length + " of " + data.sellers.length + " sellers · Status as of " +
            new Date(data.asOf * 1000).toLocaleString() : "",
          !!retryAt && !loading ? " Refresh allowed every 30 seconds." : ""),
        data && h("input", {
          type: "search", value: query, autoComplete: "off",
          placeholder: "Search by name, skill, price or public key", "aria-label": "Search sellers",
          onChange: (e) => search(e.target.value),
          style: { width: "100%", boxSizing: "border-box", padding: gap },
        }),
        rows && !rows.length && h("p", null, data.sellers.length ? "No matching sellers." : "No recent listings."),
        h("ul", { style: { listStyle: "none", padding: 0, display: "grid", gap } },
          rows?.map((s) => h("li", {
            key: s.key, className: "ui-card", style: { padding: inset, minWidth: 0 },
          },
            h("strong", { dir: "auto" }, s.name || "Unnamed seller"),
            h("div", null, terms(s, data.asOf)),
            s.about && h("p", { dir: "auto" }, s.about),
            s.skills && h("div", { dir: "auto" }, s.skills),
            h("details", { style: { marginTop: gap } },
              h("summary", null, "Public key · " + s.key.slice(0, 10) + "…" + s.key.slice(-6)),
              h("code", { style: { userSelect: "text" } }, s.key)),
          )),
        ),
      );
    },
  });
}
