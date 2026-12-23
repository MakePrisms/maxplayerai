//! Service configuration: one TOML file plus a few environment overrides.
//!
//! Secrets are never in this file. It only names the *paths* of the secret files
//! (relay admin key, Resend API key, Resend webhook secret); see [`crate::secrets`].

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// Where `serve` looks for its config when neither `--config` nor
/// `MAXPLAYER_REGISTRATION_CONFIG` is given.
pub const DEFAULT_CONFIG_PATH: &str = "/etc/maxplayer-registration/config.toml";

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Loopback bind; nginx on the relay box proxies `/account/` here.
    pub bind_addr: SocketAddr,
    /// The service's own public origin. NIP-98 `u` tags must equal
    /// `<public_base_url>/account/...` exactly (spec §11: no Vercel rewrite, so the
    /// service checks its own public URL).
    pub public_base_url: String,
    /// Postgres URL. Default: the service's own database and role over the local
    /// unix socket (peer auth), never the relay's database.
    pub database_url: String,
    pub max_db_connections: u32,
    /// Use nginx's `X-Real-IP` for per-IP rate limits. Only enable behind a proxy
    /// that sets it; otherwise any client could pick its own rate-limit bucket.
    pub trust_x_real_ip: bool,
    /// Browser origins (e.g. `https://app.maxplayer.ai`) that may call the four routes a web
    /// page needs: link request, link confirm, status and team join. Empty (the default) sends no
    /// CORS headers at all. Each entry is a bare origin exactly as a browser sends it in `Origin`
    /// (scheme, host, optional port; no path, no trailing slash, no `*`). NIP-98 stays the only
    /// authentication: CORS only lets the listed page read the answers.
    pub cors_allowed_origins: Vec<String>,
    pub relay: RelayConfig,
    pub email: EmailConfig,
    pub legal: LegalConfig,
    pub limits: Limits,
    pub sync: SyncConfig,
    pub teams: TeamsConfig,
    pub reports: ReportsConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:3100".parse().expect("static addr"),
            public_base_url: "https://relay.maxplayer.ai".into(),
            database_url:
                "postgresql:///maxplayer_registration?host=/run/postgresql&user=maxplayer_registration"
                    .into(),
            max_db_connections: 4,
            trust_x_real_ip: false,
            cors_allowed_origins: Vec::new(),
            relay: RelayConfig::default(),
            email: EmailConfig::default(),
            legal: LegalConfig::default(),
            limits: Limits::default(),
            sync: SyncConfig::default(),
            teams: TeamsConfig::default(),
            reports: ReportsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RelayConfig {
    /// Where NIP-43 commands are POSTed (`<base_url>/events`) and the member list is
    /// read (`<base_url>/query`).
    pub base_url: String,
    /// The origin the relay expects in NIP-98 `u` tags, when it differs from
    /// `base_url` (e.g. `base_url = "http://127.0.0.1:3000"` on the box). When set,
    /// requests also carry `Host: <its host>`, because the relay binds the tenant from
    /// the Host header. Unset = `base_url`.
    pub auth_base_url: Option<String>,
    /// Private file holding the relay admin secret key (64 hex or nsec). Never in
    /// the repo; must not be readable by other users.
    pub admin_key_file: PathBuf,
    /// The relay's own pubkey (hex or npub): the signer of the kind-13534 member list
    /// the reconcile job reads. Unset = no reconcile (the outbox still runs).
    pub relay_pubkey: Option<String>,
    pub timeout_secs: u64,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            base_url: "https://relay.maxplayer.ai".into(),
            auth_base_url: None,
            admin_key_file: PathBuf::from("/var/lib/secrets/maxplayer-registration-admin-key"),
            relay_pubkey: None,
            timeout_secs: 10,
        }
    }
}

impl RelayConfig {
    pub fn effective_auth_base(&self) -> &str {
        self.auth_base_url
            .as_deref()
            .unwrap_or(&self.base_url)
            .trim_end_matches('/')
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EmailConfig {
    pub resend_api_base: String,
    /// Sent explicitly on every email so the sender never depends on a template default.
    pub from: String,
    /// Resend template id or alias of the published code email.
    pub code_template: String,
    /// Resend template id or alias of the published welcome email.
    pub welcome_template: String,
    /// File holding the Resend API key. Unset = `RESEND_API_KEY` from the environment.
    pub api_key_file: Option<PathBuf>,
    /// File holding the Resend webhook signing secret (`whsec_...`). Unset =
    /// `RESEND_WEBHOOK_SECRET`; if neither is set the webhook answers 503.
    pub webhook_secret_file: Option<PathBuf>,
    pub timeout_secs: u64,
}

impl Default for EmailConfig {
    fn default() -> Self {
        Self {
            resend_api_base: "https://api.resend.com".into(),
            from: "Maxplayer <noreply@mail.maxplayer.ai>".into(),
            code_template: "maxplayer-code".into(),
            welcome_template: "maxplayer-welcome".into(),
            api_key_file: None,
            webhook_secret_file: None,
            timeout_secs: 10,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LegalConfig {
    /// Terms versions a link request may name. Each has a stable page (spec §7.1).
    pub terms_versions: Vec<String>,
    pub privacy_versions: Vec<String>,
    /// Versions of the CLI's marketing notice text (spec §8.1). The last one is
    /// recorded when the CLI does not say which it showed.
    pub marketing_notice_versions: Vec<String>,
    /// `{version}` is replaced by the accepted version.
    pub terms_url: String,
    pub privacy_url: String,
    /// The website's legal versions manifest (`web/app/public/legal/versions.json`). A link
    /// request naming a dated (`YYYYMMDD`) terms or privacy version that the lists above lack is
    /// accepted when this file lists it, so publishing a new version needs no deploy here.
    /// Versions learned this way are stored and stay accepted. Empty = off (lists only).
    pub versions_url: String,
    /// At most one manifest fetch per this many seconds; failures are remembered as long.
    pub versions_refresh_secs: u64,
    pub versions_timeout_secs: u64,
}

impl Default for LegalConfig {
    fn default() -> Self {
        Self {
            // Every published version a CLI may still send (20261123 replaces 20261029 as current;
            // CLIs released before it keep sending 20261029).
            terms_versions: vec!["20261029".into(), "20261123".into()],
            privacy_versions: vec!["20261029".into(), "20261123".into()],
            marketing_notice_versions: vec!["v1".into()],
            terms_url: "https://www.maxplayer.ai/terms/{version}".into(),
            privacy_url: "https://www.maxplayer.ai/privacy/{version}".into(),
            versions_url: "https://www.maxplayer.ai/legal/versions.json".into(),
            versions_refresh_secs: 60,
            versions_timeout_secs: 5,
        }
    }
}

impl LegalConfig {
    pub fn terms_url_for(&self, version: &str) -> String {
        self.terms_url.replace("{version}", version)
    }
    pub fn privacy_url_for(&self, version: &str) -> String {
        self.privacy_url.replace("{version}", version)
    }
    pub fn default_notice_version(&self) -> &str {
        self.marketing_notice_versions
            .last()
            .map(String::as_str)
            .unwrap_or("v1")
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Code lifetime (spec §3 step 4: 10 minutes).
    pub code_ttl_secs: i64,
    /// Wrong tries per code (spec §3 step 4: 5).
    pub max_attempts: i32,
    /// At most one code email per key per this many seconds.
    pub resend_cooldown_secs: i64,
    pub sends_per_email_per_hour: i32,
    pub sends_per_pubkey_per_hour: i32,
    pub sends_per_ip_per_hour: i32,
    pub confirms_per_pubkey_per_hour: i32,
    pub confirms_per_ip_per_hour: i32,
    /// NIP-98 `created_at` must be within this many seconds of now.
    pub nip98_max_skew_secs: i64,
    /// Team invite links one key may create per hour.
    pub invite_links_per_pubkey_per_hour: i32,
    /// Join-link redeems (each a relay write as the shared invite key) one key may try per hour.
    pub team_joins_per_pubkey_per_hour: i32,
    /// Link revokes (each a relay read as the shared invite key) one key may ask per hour.
    pub team_revokes_per_pubkey_per_hour: i32,
    /// Bug reports (docs/specs/maxplayer-report.md §6) one linked key may file per hour.
    pub reports_per_pubkey_per_hour: i32,
    /// Bug reports per account email per rolling 24 hours, over all its linked keys.
    pub reports_per_email_per_day: i32,
    pub reports_per_ip_per_hour: i32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            code_ttl_secs: 600,
            max_attempts: 5,
            resend_cooldown_secs: 60,
            sends_per_email_per_hour: 5,
            sends_per_pubkey_per_hour: 5,
            sends_per_ip_per_hour: 20,
            confirms_per_pubkey_per_hour: 30,
            confirms_per_ip_per_hour: 60,
            nip98_max_skew_secs: 60,
            invite_links_per_pubkey_per_hour: 30,
            team_joins_per_pubkey_per_hour: 30,
            team_revokes_per_pubkey_per_hour: 30,
            reports_per_pubkey_per_hour: 5,
            reports_per_email_per_day: 20,
            reports_per_ip_per_hour: 20,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SyncConfig {
    /// How often pending NIP-43 commands are retried.
    pub outbox_interval_secs: u64,
    /// How often the relay's member list (13534) is compared with `registrations`.
    pub reconcile_interval_secs: u64,
    /// When true, the reconcile sends a 9031 for every `member`-role key on the relay
    /// that has no registration row (this is how operator removal-by-SQL works,
    /// spec §4). Off by default so turning the service on cannot drop keys that were
    /// added by hand before they were registered (spec §10). Admins and owners are
    /// never removed by the reconcile.
    pub reconcile_removals: bool,
    /// Keys (hex or npub) the reconcile never removes, e.g. the deploy probe.
    pub keep_members: Vec<String>,
    pub cleanup_interval_secs: u64,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            outbox_interval_secs: 30,
            reconcile_interval_secs: 300,
            reconcile_removals: false,
            keep_members: Vec::new(),
            cleanup_interval_secs: 3600,
        }
    }
}

/// Team invite links (docs/specs/maxplayer-team.md §12).
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TeamsConfig {
    /// Private file holding the service-wide team invite key (64 hex or nsec). Its pubkey is
    /// compiled into maxplayer (`maxplayer_team::INVITE_PUBKEY`), and it must be a relay member
    /// (NIP-43) to sign in. Unset = invite links are off (`503 invites_not_configured`); they
    /// also need `relay.relay_pubkey` (the signer of the member lists read).
    pub invite_key_file: Option<PathBuf>,
    /// A link is `<join_url>/<token>`: the site page that tells the agent what to run.
    pub join_url: String,
    /// Default link lifetime (72 h).
    pub link_ttl_secs: i64,
    /// Longest lifetime a client may ask for (`--expires`).
    pub max_link_ttl_secs: i64,
}

impl Default for TeamsConfig {
    fn default() -> Self {
        Self {
            invite_key_file: None,
            join_url: "https://www.maxplayer.ai/join".into(),
            link_ttl_secs: 72 * 3600,
            max_link_ttl_secs: 30 * 86400,
        }
    }
}

/// Agent-filed bug reports (docs/specs/maxplayer-report.md §6).
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReportsConfig {
    /// `false` = all three report routes answer `503 reports_disabled`. On by default: filing
    /// needs a linked key and is rate limited, and triage needs a listed key.
    pub enabled: bool,
    /// Keys (hex or npub) that may read reports and set their status: the triage agent signs
    /// NIP-98 with its own key, so this adds no new secret. Empty (the default) = the triage
    /// routes answer `503 triage_not_configured`; filing still works.
    pub triage_pubkeys: Vec<String>,
}

impl Default for ReportsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            triage_pubkeys: Vec::new(),
        }
    }
}

impl ReportsConfig {
    /// The parsed `triage_pubkeys` (validated at load, so none is dropped).
    pub fn triage_keys(&self) -> Vec<nostr::PublicKey> {
        self.triage_pubkeys
            .iter()
            .filter_map(|p| nostr::PublicKey::parse(p).ok())
            .collect()
    }
}

fn is_version_token(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 32
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn check_origin(name: &str, value: &str) -> Result<()> {
    let url = url::Url::parse(value).with_context(|| format!("{name} is not a URL"))?;
    if !matches!(url.scheme(), "https" | "http") {
        bail!("{name} must be http(s)");
    }
    if url.host_str().is_none() || url.query().is_some() || !url.path().trim_matches('/').is_empty()
    {
        bail!("{name} must be a bare origin like https://relay.maxplayer.ai");
    }
    Ok(())
}

/// A browser `Origin` value: what `Url::origin()` serializes to, so `https://x/`, `https://X`,
/// `https://x:443`, paths and `*` are refused rather than silently never matching.
fn check_browser_origin(value: &str) -> Result<()> {
    let url = url::Url::parse(value)
        .with_context(|| format!("cors_allowed_origins entry {value:?} is not a URL"))?;
    if !matches!(url.scheme(), "https" | "http") || url.origin().ascii_serialization() != value {
        bail!(
            "cors_allowed_origins entry {value:?} must be a bare origin like https://app.maxplayer.ai"
        );
    }
    Ok(())
}

impl Config {
    pub fn from_toml(text: &str) -> Result<Self> {
        let cfg: Config = toml::from_str(text).context("invalid config TOML")?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Read the file, apply `MAXPLAYER_REGISTRATION_DATABASE_URL` /
    /// `MAXPLAYER_REGISTRATION_BIND` overrides, and validate.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&text).context("invalid config TOML")?;
        if let Ok(url) = std::env::var("MAXPLAYER_REGISTRATION_DATABASE_URL") {
            cfg.database_url = url;
        }
        if let Ok(bind) = std::env::var("MAXPLAYER_REGISTRATION_BIND") {
            cfg.bind_addr = bind
                .parse()
                .context("MAXPLAYER_REGISTRATION_BIND is not host:port")?;
        }
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        check_origin("public_base_url", &self.public_base_url)?;
        check_origin("relay.base_url", &self.relay.base_url)?;
        for origin in &self.cors_allowed_origins {
            check_browser_origin(origin)?;
        }
        if let Some(auth) = &self.relay.auth_base_url {
            check_origin("relay.auth_base_url", auth)?;
        }
        if let Some(pk) = &self.relay.relay_pubkey {
            nostr::PublicKey::parse(pk).context("relay.relay_pubkey is not a pubkey")?;
        }
        for pk in &self.sync.keep_members {
            nostr::PublicKey::parse(pk)
                .with_context(|| format!("sync.keep_members entry {pk:?} is not a pubkey"))?;
        }
        for pk in &self.reports.triage_pubkeys {
            nostr::PublicKey::parse(pk)
                .with_context(|| format!("reports.triage_pubkeys entry {pk:?} is not a pubkey"))?;
        }
        url::Url::parse(&self.email.resend_api_base).context("email.resend_api_base")?;
        let legal = &self.legal;
        for (name, list) in [
            ("legal.terms_versions", &legal.terms_versions),
            ("legal.privacy_versions", &legal.privacy_versions),
            (
                "legal.marketing_notice_versions",
                &legal.marketing_notice_versions,
            ),
        ] {
            if list.is_empty() {
                bail!("{name} must not be empty");
            }
            if let Some(bad) = list.iter().find(|v| !is_version_token(v)) {
                bail!("{name} entry {bad:?} must be 1-32 of [A-Za-z0-9._-]");
            }
        }
        for (name, tpl) in [
            ("legal.terms_url", &legal.terms_url),
            ("legal.privacy_url", &legal.privacy_url),
        ] {
            if !tpl.contains("{version}") {
                bail!("{name} must contain {{version}}");
            }
            url::Url::parse(&tpl.replace("{version}", "v1"))
                .with_context(|| format!("{name} is not a URL"))?;
        }
        if !legal.versions_url.is_empty() {
            let u =
                url::Url::parse(&legal.versions_url).context("legal.versions_url is not a URL")?;
            if !matches!(u.scheme(), "https" | "http") {
                bail!("legal.versions_url must be an http(s) URL");
            }
        }
        if legal.versions_refresh_secs == 0 || legal.versions_timeout_secs == 0 {
            bail!("legal.versions_refresh_secs and legal.versions_timeout_secs must be positive");
        }
        let l = &self.limits;
        if l.code_ttl_secs <= 0
            || l.max_attempts <= 0
            || l.resend_cooldown_secs <= 0
            || l.sends_per_email_per_hour <= 0
            || l.sends_per_pubkey_per_hour <= 0
            || l.sends_per_ip_per_hour <= 0
            || l.confirms_per_pubkey_per_hour <= 0
            || l.confirms_per_ip_per_hour <= 0
            || l.nip98_max_skew_secs <= 0
            || l.invite_links_per_pubkey_per_hour <= 0
            || l.team_joins_per_pubkey_per_hour <= 0
            || l.team_revokes_per_pubkey_per_hour <= 0
            || l.reports_per_pubkey_per_hour <= 0
            || l.reports_per_email_per_day <= 0
            || l.reports_per_ip_per_hour <= 0
        {
            bail!("every [limits] value must be positive");
        }
        let t = &self.teams;
        let join = url::Url::parse(&t.join_url).context("teams.join_url is not a URL")?;
        if !matches!(join.scheme(), "https" | "http") || join.query().is_some() {
            bail!("teams.join_url must be an http(s) URL without a query");
        }
        if t.link_ttl_secs < 60 || t.max_link_ttl_secs < t.link_ttl_secs {
            bail!("teams.link_ttl_secs must be >= 60 and <= teams.max_link_ttl_secs");
        }
        if self.max_db_connections == 0 {
            bail!("max_db_connections must be positive");
        }
        Ok(())
    }

    /// `<public_base_url><path>`: the exact URL a NIP-98 `u` tag must carry.
    pub fn public_url(&self, path: &str) -> String {
        format!("{}{}", self.public_base_url.trim_end_matches('/'), path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_gives_spec_defaults() {
        let cfg = Config::from_toml("").unwrap();
        assert_eq!(cfg.limits.code_ttl_secs, 600);
        assert_eq!(cfg.limits.max_attempts, 5);
        assert_eq!(
            cfg.public_url("/account/link/request"),
            "https://relay.maxplayer.ai/account/link/request"
        );
        assert_eq!(cfg.email.code_template, "maxplayer-code");
        assert_eq!(cfg.email.welcome_template, "maxplayer-welcome");
        assert_eq!(cfg.email.from, "Maxplayer <noreply@mail.maxplayer.ai>");
        assert!(!cfg.sync.reconcile_removals);
        assert!(!cfg.trust_x_real_ip);
        assert!(
            cfg.cors_allowed_origins.is_empty(),
            "CORS is off by default"
        );
        assert!(cfg.database_url.contains("maxplayer_registration"));
        assert!(cfg.reports.enabled, "report routes are on by default");
        assert!(cfg.reports.triage_keys().is_empty());
        assert_eq!(cfg.limits.reports_per_pubkey_per_hour, 5);
        assert_eq!(cfg.limits.reports_per_email_per_day, 20);
        assert_eq!(cfg.limits.reports_per_ip_per_hour, 20);
        assert_eq!(
            cfg.legal.terms_url_for("20261029"),
            "https://www.maxplayer.ai/terms/20261029"
        );
        // Old CLIs send 20261029, current ones 20261123: the default accepts both.
        assert_eq!(cfg.legal.terms_versions, ["20261029", "20261123"]);
        assert_eq!(cfg.legal.privacy_versions, ["20261029", "20261123"]);
        assert_eq!(
            cfg.legal.terms_url_for("20261123"),
            "https://www.maxplayer.ai/terms/20261123"
        );
        assert_eq!(
            cfg.legal.privacy_url_for("v2"),
            "https://www.maxplayer.ai/privacy/v2"
        );
    }

    #[test]
    fn unknown_keys_are_refused() {
        assert!(Config::from_toml("resend_api_key = \"re_x\"").is_err());
        assert!(Config::from_toml("[email]\napi_key = \"re_x\"").is_err());
    }

    #[test]
    fn bad_values_are_refused() {
        assert!(
            Config::from_toml("public_base_url = \"https://relay.maxplayer.ai/account\"").is_err()
        );
        assert!(Config::from_toml("public_base_url = \"ftp://x\"").is_err());
        assert!(Config::from_toml("[legal]\nterms_url = \"https://x/terms\"").is_err());
        assert!(Config::from_toml("[legal]\nterms_versions = []").is_err());
        assert!(Config::from_toml("[legal]\nterms_versions = [\"v1/../x\"]").is_err());
        assert!(Config::from_toml("[limits]\nmax_attempts = 0").is_err());
        assert!(Config::from_toml("[relay]\nrelay_pubkey = \"nope\"").is_err());
        assert!(Config::from_toml("[sync]\nkeep_members = [\"nope\"]").is_err());
        for teams in [
            "[limits]\nteam_joins_per_pubkey_per_hour = 0",
            "[limits]\nteam_revokes_per_pubkey_per_hour = 0",
            "[limits]\ninvite_links_per_pubkey_per_hour = 0",
            "[teams]\njoin_url = \"ftp://x/join\"",
            "[teams]\njoin_url = \"https://x/join?a=1\"",
            "[teams]\nlink_ttl_secs = 59",
            "[teams]\nmax_link_ttl_secs = 3600",
            "[limits]\nreports_per_pubkey_per_hour = 0",
            "[limits]\nreports_per_email_per_day = 0",
            "[limits]\nreports_per_ip_per_hour = -1",
            "[reports]\ntriage_pubkeys = [\"nope\"]",
            "[reports]\ntriage_token = \"x\"",
        ] {
            assert!(Config::from_toml(teams).is_err(), "{teams}");
        }
    }

    #[test]
    fn cors_origins_must_be_exact_browser_origins() {
        let cfg = Config::from_toml(
            "cors_allowed_origins = [\"https://app.maxplayer.ai\", \"http://127.0.0.1:5173\"]",
        )
        .unwrap();
        assert_eq!(
            cfg.cors_allowed_origins,
            ["https://app.maxplayer.ai", "http://127.0.0.1:5173"]
        );
        for bad in [
            "*",
            "null",
            "app.maxplayer.ai",
            "https://app.maxplayer.ai/",
            "https://app.maxplayer.ai/chat",
            "https://App.maxplayer.ai",
            "https://app.maxplayer.ai:443",
            "ftp://app.maxplayer.ai",
        ] {
            let toml = format!("cors_allowed_origins = [{bad:?}]");
            assert!(Config::from_toml(&toml).is_err(), "{bad}");
        }
    }

    #[test]
    fn triage_pubkeys_take_hex_or_npub() {
        let hex = "5fda3774ed565fd500ae7e4289f839a0f06dc2aee4cc19a1acf783b77bfe73ec";
        let pk = nostr::PublicKey::parse(hex).unwrap();
        let npub = nostr::ToBech32::to_bech32(&pk).unwrap();
        let cfg = Config::from_toml(&format!(
            "[reports]\nenabled = false\ntriage_pubkeys = [{hex:?}, {npub:?}]"
        ))
        .unwrap();
        assert!(!cfg.reports.enabled);
        assert_eq!(cfg.reports.triage_keys(), [pk, pk]);
    }

    #[test]
    fn auth_base_defaults_to_base_url() {
        let cfg = Config::from_toml("[relay]\nbase_url = \"http://127.0.0.1:3000/\"").unwrap();
        assert_eq!(cfg.relay.effective_auth_base(), "http://127.0.0.1:3000");
        let cfg = Config::from_toml(
            "[relay]\nbase_url = \"http://127.0.0.1:3000\"\nauth_base_url = \"https://relay.maxplayer.ai\"",
        )
        .unwrap();
        assert_eq!(
            cfg.relay.effective_auth_base(),
            "https://relay.maxplayer.ai"
        );
    }
}
