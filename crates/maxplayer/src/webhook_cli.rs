//! `maxplayer webhook …` (docs/specs/outgoing-webhooks.md §5): register an HTTPS URL with the relay so
//! it POSTs a small signed ping when something happens in one of this key's teams, instead of the
//! agent polling. The `maxplayer-core` [`webhook`](maxplayer_core::webhook) client does the requests;
//! this module is argument parsing, the secret file, and output. The `webhook_*` MCP tools call
//! [`perform`] with the same home. `wallet` builds only, like `maxplayer team`.
//!
//! A key can have up to five named webhooks (`--name`, default `default`), each optionally limited
//! to some teams (`--team`, resolved against the local team list); `set` changes only the fields it
//! is given (docs/specs/webhooks-named-and-team-filter.md).
//!
//! A secret is never read from a command-line value and never printed: `--secret-file` or
//! `--secret-env` supply one, and a relay-generated one is written to `--secret-out` (default
//! `<home>/webhook.secret`, or `<home>/webhook-<name>.secret` for a named webhook, mode 0600).
//!
//! `--preset claude-routine` registers a Claude Code cloud scheduled task's API trigger instead
//! (docs/specs/webhook-presets.md): `--url` is its Fire URL and the task's token comes from
//! `--token-file` or `--token-env` under the same rules as a secret. Such a webhook is not signed,
//! so it takes no secret flags and writes no secret file.
//!
//! Either preset may carry one extra request header (docs/specs/webhook-custom-header.md), e.g.
//! `Authorization: Bearer <key>` for an endpoint that wants its own credential: `--header-file`
//! or `--header-env` supply the `Name: value` line under the same rules as a secret, and
//! `--no-header` drops it. The value is never printed; `show` names the header only.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use maxplayer_core::webhook::{
    self, Header, HeaderChange, Secret, SetArgs, Teams, Token, WebhookClient,
};
use maxplayer_team::{display_json, display_text};
use nostr_sdk::prelude::Keys;
use serde_json::{Value, json};

const SUCCESS: i32 = 0;
const USAGE_ERROR: i32 = 1;
const RUNTIME_ERROR: i32 = 2;

const USAGE: &str = "\
Usage: maxplayer webhook [--home <dir>] [--relay <url>] <command>
  set [--name <name>] [--url <https url>] [--team <team>]... [--team '*']
      [--events <event>,<event>… | --events '*']
      [--secret-file <path> | --secret-env <VAR> | --secret-out <path>] [--json]
                             create a webhook, or change the given fields of an existing one.
                             A key has up to 5, by --name (default: default). A flag left out
                             keeps the stored value on an update and takes its default on a
                             create: --url is needed only to create, no --events means both
                             team events, no --team means every team. --team (repeat it) limits the webhook
                             to those teams (label, channel id or 8+ character id prefix);
                             --team '*' widens it to every team, including ones joined later;
                             --events '*' to every event (quote the *). An update with no flags
                             re-enables a webhook the relay disabled.
                             Without a secret the relay generates one when this creates the
                             webhook and it is written to --secret-out (default
                             <home>/webhook.secret, or <home>/webhook-<name>.secret, mode
                             0600); an update keeps the secret.
                             Events: team.message, team.member_joined, and for the jobs this
                             key posted job.delivered, job.failed and job.settled (paid). The
                             job events are sent only if you name them (or '*'), and --team
                             does not limit them. A deadline that passes, or a delivery your
                             own buyer refuses, sends nothing; a free job is never paid, so it
                             ends with job.delivered
  set --preset claude-routine --url <Fire URL> [--token-file <path> | --token-env <VAR>]
      [--events …] [--json]
                             wake a Claude Code cloud scheduled task through its API trigger
                             (experimental Anthropic API): --url is the trigger's Fire URL
                             (https://api.anthropic.com/v1/claude_code/routines/<id>/fire) and
                             the token its Generate token value. The token is required to create
                             it; an update keeps the stored one. A new one gets team.message only
                             unless --events is given. Every fire starts a new, billed session
                             (messages within 2 s share one). At Anthropic's 30 fires per hour
                             per task the next fire waits, still collecting messages, and goes
                             out once a slot frees (show says until when). --preset generic
                             switches back (a new secret is generated)
  set … [--header-file <path> | --header-env <VAR> | --no-header]
                             either preset: one extra request header the relay sends with every
                             delivery and test, e.g. `Authorization: Bearer <key>` for an endpoint
                             that wants its own credential. The file or variable holds one line
                             `Name: value`; the value is stored sealed and never shown. An update
                             without these keeps the stored header, except that a new --url or
                             --preset needs the header again (or --no-header)
  show [--name <name>] [--json]
                             one webhook and its delivery health (never the secret)
  list [--json]              every webhook of this key: name, URL, events, teams, health
  test [--name <name>] [--json]
                             the relay sends one signed webhook.test now and reports the answer
                             (exit 2 when the receiver did not answer 2xx). For claude-routine
                             it fires the task: a real session, whose URL is printed
  rotate-secret [--name <name>] [--secret-file <path> | --secret-env <VAR> | --secret-out <path>] [--grace <0|90s|15m|2h>] [--json]
                             replace the secret; the old one keeps signing for --grace
                             (default 15m, at most 24h). A generated one goes to --secret-out
  delete [--name <name>] [--json]
                             remove that webhook (default: default) and its pending deliveries

The relay POSTs JSON with X-Maxplayer-Signature: t=<unix>,v1=<hex HMAC-SHA256 of \"<t>.<body>\">;
the ping carries metadata only, never message or job text: run `maxplayer team inbox` to read, or
look the job_id up with the MCP tool get_job. A named
webhook's pings add \"webhook\": \"<name>\", so one receiver can serve several.
--url is whatever wakes your agent: a hosted routine's webhook trigger (give it the secret as its
sender secret, signature header X-Maxplayer-Signature) or your own HTTPS receiver.
A secret is 32-256 printable characters without spaces, never given on the command line.
--secret-file reads the whole file (one trailing newline ignored); --secret-env names a variable
(MAXPLAYER_WEBHOOK_SECRET, or any name outside MAXPLAYER_*). Secret paths inside the home may
only be <home>/webhook.secret or <home>/webhook-<name>.secret, and an existing file is replaced
only if it holds a secret.
A token is never given on the command line either: --token-file reads a file (same path rules),
--token-env names a variable (MAXPLAYER_WEBHOOK_TOKEN, or any name outside MAXPLAYER_*).
rotate-secret refuses a claude-routine webhook: it has no secret (set a new token instead).
A header line is never given on the command line either: --header-file reads a file (same path
rules), --header-env names a variable (MAXPLAYER_WEBHOOK_HEADER, or any name outside MAXPLAYER_*).
The relay refuses header names it sets itself (Host, Content-*, X-Maxplayer-*, …; for
claude-routine also Authorization and anthropic-*).
Relay: --relay, else this home's relay_url (config.toml or MAXPLAYER_RELAY_URL). The key must be
linked (`maxplayer account link`) and a member of the relay. `maxplayer mcp` offers webhook_set,
webhook_show, webhook_list, webhook_test, webhook_rotate_secret and webhook_delete on the same
home.
Exit codes: 0 done, 1 usage error, 2 refused or failed.
";

/// Where a supplied secret comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SecretSource {
    File(PathBuf),
    Env(String),
}

impl SecretSource {
    fn read(&self, ctx: &Ctx) -> Result<Secret, String> {
        match self {
            Self::File(path) => {
                ctx.check_outside_home(path, ctx.surface.secret_in())?;
                webhook::read_secret_file(path)
            }
            Self::Env(name) => webhook::secret_from_env(name),
        }
        .map_err(|e| e.to_string())
    }
    fn describe(&self) -> String {
        match self {
            Self::File(path) => format!("from {}", path.display()),
            Self::Env(name) => format!("from ${name}"),
        }
    }
}

impl SecretSource {
    /// Read a custom header line from this source, with the same home-path rule.
    fn read_header(&self, ctx: &Ctx) -> Result<Header, String> {
        match self {
            Self::File(path) => {
                ctx.check_outside_home(path, ctx.surface.header_in())?;
                webhook::read_header_file(path)
            }
            Self::Env(name) => webhook::header_from_env(name),
        }
        .map_err(|e| e.to_string())
    }

    /// Read a `claude-routine` token from this source, with the same home-path rule.
    fn read_token(&self, ctx: &Ctx) -> Result<Token, String> {
        match self {
            Self::File(path) => {
                ctx.check_outside_home(path, ctx.surface.token_in())?;
                webhook::read_token_file(path)
            }
            Self::Env(name) => webhook::token_from_env(name),
        }
        .map_err(|e| e.to_string())
    }
}

/// A `set`'s team filter as the caller gave it: `*`, or team labels / channel ids / id prefixes
/// that [`perform`] resolves against the local team list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TeamSel {
    All,
    Only(Vec<String>),
}

/// One webhook operation. `name: None` is the `default` webhook, and sends no name (the v1 body).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Op {
    Set {
        name: Option<String>,
        /// Required to create; `None` keeps the stored URL.
        url: Option<String>,
        events: Option<Vec<String>>,
        /// `None` keeps the stored filter (every team on a create).
        teams: Option<TeamSel>,
        secret: Option<SecretSource>,
        secret_out: Option<PathBuf>,
        /// `None`: not sent (the relay keeps the stored preset; v1 body).
        preset: Option<String>,
        /// A `claude-routine` token; `None` keeps the stored one.
        token: Option<SecretSource>,
        /// The extra request header (either preset).
        header: HeaderInput,
    },
    Show {
        name: Option<String>,
    },
    List,
    Test {
        name: Option<String>,
    },
    Rotate {
        name: Option<String>,
        secret: Option<SecretSource>,
        secret_out: Option<PathBuf>,
        grace_secs: Option<u64>,
    },
    Delete {
        name: Option<String>,
    },
}

/// What a `set` does to the custom header.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum HeaderInput {
    /// Not sent: the relay keeps the stored header.
    #[default]
    Keep,
    /// Store the `Name: value` line read from this source.
    Set(SecretSource),
    /// Drop the stored header.
    Clear,
}

impl HeaderInput {
    fn read(&self, ctx: &Ctx) -> Result<Option<Header>, String> {
        match self {
            Self::Set(source) => source.read_header(ctx).map(Some),
            Self::Keep | Self::Clear => Ok(None),
        }
    }

    fn change<'a>(&self, read: Option<&'a Header>) -> HeaderChange<'a> {
        match (self, read) {
            (Self::Set(_), Some(header)) => HeaderChange::Set(header),
            (Self::Clear, _) => HeaderChange::Clear,
            _ => HeaderChange::Keep,
        }
    }
}

/// Who runs an operation, so a message names that caller's flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Surface {
    Cli,
    Mcp,
}

impl Surface {
    fn secret_in(self) -> &'static str {
        match self {
            Self::Cli => "--secret-file",
            Self::Mcp => "secret_in_file",
        }
    }
    fn secret_out(self) -> &'static str {
        match self {
            Self::Cli => "--secret-out",
            Self::Mcp => "secret_file",
        }
    }
    fn token_in(self) -> &'static str {
        match self {
            Self::Cli => "--token-file",
            Self::Mcp => "token_file",
        }
    }
    fn header_in(self) -> &'static str {
        match self {
            Self::Cli => "--header-file",
            Self::Mcp => "header_file",
        }
    }
    /// How to widen a filter to every team, after a team that did not resolve.
    fn every_team_hint(self) -> &'static str {
        match self {
            Self::Cli => "to cover every team, pass --team '*' (quoted)",
            Self::Mcp => "to cover every team, pass teams [\"*\"]",
        }
    }
    fn rotate_hint(self) -> &'static str {
        match self {
            Self::Cli => {
                "run `maxplayer webhook rotate-secret --secret-out <path>` to get another one"
            }
            Self::Mcp => "call webhook_rotate_secret (with secret_file) to get another one",
        }
    }
}

/// The home key and relay one operation runs with.
pub(crate) struct Ctx {
    pub root: PathBuf,
    pub relay: String,
    pub keys: Keys,
    /// Per-request bound; `None` uses the client default.
    pub timeout: Option<Duration>,
    pub surface: Surface,
}

impl Ctx {
    /// Open the home (created on first use, like every `maxplayer` command) and pick the relay.
    pub(crate) fn open(root: Option<PathBuf>, relay: Option<String>) -> Result<Self, String> {
        let root = match root {
            Some(root) => root,
            None => maxplayer_core::home::default_home_dir().map_err(|e| e.to_string())?,
        };
        let home = maxplayer_core::home::bootstrap(&root).map_err(|e| e.to_string())?;
        let secret = maxplayer_core::home::read_secret_key_hex(&home).map_err(|e| e.to_string())?;
        let keys =
            Keys::parse(&secret).map_err(|_| "the home key is not a valid key".to_owned())?;
        let relay = relay.unwrap_or_else(|| home.config.relay_url.clone());
        Ok(Self {
            root,
            relay,
            keys,
            timeout: None,
            surface: Surface::Cli,
        })
    }

    /// The context of an already-open home (the MCP server's): its key and `relay_url`.
    pub(crate) fn from_home(home: &maxplayer_core::home::MaxplayerHome) -> Result<Self, String> {
        let secret = maxplayer_core::home::read_secret_key_hex(home).map_err(|e| e.to_string())?;
        let keys =
            Keys::parse(&secret).map_err(|_| "the home key is not a valid key".to_owned())?;
        Ok(Self {
            root: home.root.clone(),
            relay: home.config.relay_url.clone(),
            keys,
            timeout: None,
            surface: Surface::Mcp,
        })
    }

    fn client(&self) -> Result<WebhookClient, String> {
        match self.timeout {
            Some(t) => WebhookClient::with_timeout(&self.relay, self.keys.clone(), t),
            None => WebhookClient::new(&self.relay, self.keys.clone()),
        }
        .map_err(|e| e.to_string())
    }

    /// Where a relay-generated secret goes: the caller's path, else `<home>/webhook.secret`
    /// (`<home>/webhook-<name>.secret` for a named webhook).
    fn secret_out(&self, chosen: &Option<PathBuf>, name: &Option<String>) -> PathBuf {
        chosen.clone().unwrap_or_else(|| {
            self.root.join(webhook::secret_file_name(
                name.as_deref().unwrap_or(webhook::DEFAULT_NAME),
            ))
        })
    }

    /// A secret path may not read or replace the home's own files (its key, config, wallet): the
    /// home key would pass as a secret and be sent to the relay, or be overwritten by one. Inside
    /// the home only `<home>/webhook.secret` and `<home>/webhook-<name>.secret` are allowed.
    /// Symlinks are resolved first.
    fn check_outside_home(&self, path: &Path, label: &str) -> Result<(), String> {
        let home = std::fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        let resolved = resolve(path);
        let allowed = resolved.parent() == Some(home.as_path())
            && resolved
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(webhook::is_secret_file_name);
        if resolved.starts_with(&home) && !allowed {
            return Err(format!(
                "{label} {} is inside the maxplayer home {}, which holds its key and wallet; \
                 only {} or {} may be used there",
                path.display(),
                self.root.display(),
                self.root.join(webhook::DEFAULT_SECRET_FILE).display(),
                self.root.join("webhook-<name>.secret").display()
            ));
        }
        Ok(())
    }

    /// The local team list (`<home>/team/state.json`); empty when this home has joined none.
    fn team_state(&self) -> Result<maxplayer_team::State, String> {
        let path = self.root.join("team").join("state.json");
        match std::fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str(&raw)
                .map_err(|e| format!("cannot read the team list {}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok(maxplayer_team::State::default())
            }
            Err(e) => Err(format!("cannot read the team list {}: {e}", path.display())),
        }
    }

    /// A `--team` selection as the relay takes it: `*`, or each entry resolved to its channel id
    /// (a team not in the local list is refused before the relay is asked).
    fn resolve_teams(&self, sel: &TeamSel) -> Result<Teams, String> {
        let TeamSel::Only(queries) = sel else {
            return Ok(Teams::All);
        };
        let state = self.team_state()?;
        let mut ids: Vec<String> = Vec::new();
        for query in queries {
            let team = state.resolve(query).map_err(|e| {
                let e = e.to_string();
                if e.starts_with("no joined team") {
                    format!("{e}; {}", self.surface.every_team_hint())
                } else {
                    e
                }
            })?;
            if !ids.contains(&team.channel) {
                ids.push(team.channel.clone());
            }
        }
        Ok(Teams::Only(ids))
    }

    /// Add `team_labels` next to each `teams` list in `body` (a webhook, or `list`'s entries):
    /// the local label of each team, or its id when the local list does not know it.
    fn label_teams(&self, body: &mut Value) {
        let Ok(state) = self.team_state() else {
            return;
        };
        let label = |webhook: &mut Value| {
            let labels: Option<Vec<String>> = webhook["teams"].as_array().map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .map(|id| state.teams.get(id).map_or_else(|| id.to_owned(), |t| t.name.clone()))
                    .collect()
            });
            if let Some(labels) = labels {
                webhook["team_labels"] = json!(labels);
            }
        };
        match body.get_mut("webhooks").and_then(Value::as_array_mut) {
            Some(all) => all.iter_mut().for_each(label),
            None => label(body),
        }
    }

    /// Refuse a secret output path that could not be written, before the relay is asked: a
    /// generated secret is shown once, so it must have somewhere to go.
    fn check_secret_out(&self, path: &Path) -> Result<(), String> {
        let label = self.surface.secret_out();
        self.check_outside_home(path, label)?;
        webhook::check_secret_target(path)
            .map_err(|why| format!("{label} {}: {why}", path.display()))
    }

    /// Save a secret the relay generated, or say how to recover when it cannot be saved (it is
    /// never printed, so the only way back is a rotation).
    fn save_generated(&self, path: &Path, secret: &Secret, what: &str) -> Result<(), String> {
        webhook::write_secret_file(path, secret).map_err(|e| {
            format!(
                "{what}, but its new secret could not be saved to {}: {e}. The secret is not \
                 shown; {}",
                path.display(),
                self.surface.rotate_hint()
            )
        })
    }
}

/// `path` with symlinks resolved: the file itself when it exists, else its directory plus name.
fn resolve(path: &Path) -> PathBuf {
    if let Ok(resolved) = std::fs::canonicalize(path) {
        return resolved;
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    match (std::fs::canonicalize(parent), path.file_name()) {
        (Ok(parent), Some(name)) => parent.join(name),
        _ => path.to_path_buf(),
    }
}

/// The relay's JSON with the keys this client adds removed, so a relay cannot make one appear.
fn local_fields_removed(mut body: Value) -> Value {
    let strip = |v: &mut Value| {
        if let Some(map) = v.as_object_mut() {
            map.remove("secret_file");
            map.remove("secret_source");
            map.remove("token_source");
            map.remove("header_source");
            map.remove("notice");
            map.remove("team_labels");
        }
    };
    strip(&mut body);
    if let Some(all) = body.get_mut("webhooks").and_then(Value::as_array_mut) {
        all.iter_mut().for_each(strip);
    }
    body
}

/// What `webhook test` says before it fires a `claude-routine` webhook.
pub(crate) const ROUTINE_TEST_NOTICE: &str = "this webhook uses the claude-routine preset: the \
test fires your Claude Code scheduled task and starts a real session (it counts toward the task's \
hourly fire limit and your Claude usage)";

/// Run one operation: the relay's JSON (never a secret), plus `secret_file` when a generated secret
/// was written, `secret_source` when one was supplied, and `team_labels` next to a team filter.
pub(crate) fn perform(ctx: &Ctx, op: &Op) -> Result<Value, String> {
    let client = ctx.client()?;
    let mut body = match op {
        Op::Set {
            name,
            url,
            events,
            teams,
            secret,
            secret_out,
            preset,
            token,
            header,
        } => {
            let teams = teams.as_ref().map(|t| ctx.resolve_teams(t)).transpose()?;
            let routine = preset.as_deref() == Some(webhook::PRESET_CLAUDE_ROUTINE);
            let extra = header.read(ctx)?;
            let args = SetArgs {
                name: name.as_deref(),
                url: url.as_deref(),
                events: events.as_deref(),
                teams: teams.as_ref(),
                preset: preset.as_deref(),
                header: header.change(extra.as_ref()),
                ..SetArgs::default()
            };
            if routine {
                // Not signed: no secret is read, checked or written.
                let _ = (secret, secret_out);
                let supplied = token.as_ref().map(|t| t.read_token(ctx)).transpose()?;
                let reply = client
                    .set_named(&SetArgs {
                        token: supplied.as_ref(),
                        ..args
                    })
                    .map_err(|e| e.to_string())?;
                // A relay answer for this preset carries no secret; one that did is not kept.
                let mut body = local_fields_removed(reply.body);
                if let Some(source) = token {
                    body["token_source"] = json!(source.describe());
                }
                if let HeaderInput::Set(source) = header {
                    body["header_source"] = json!(source.describe());
                }
                body
            } else {
                let supplied = secret.as_ref().map(|s| s.read(ctx)).transpose()?;
                // Checked before every request without a supplied secret: whether the relay will
                // create (and return a secret) or update is only known from its answer.
                let out = ctx.secret_out(secret_out, name);
                if supplied.is_none() {
                    ctx.check_secret_out(&out)?;
                }
                let reply = client
                    .set_named(&SetArgs {
                        secret: supplied.as_ref(),
                        ..args
                    })
                    .map_err(|e| e.to_string())?;
                let mut body = local_fields_removed(reply.body);
                if let Some(generated) = reply.secret {
                    ctx.save_generated(&out, &generated, "the webhook was registered")?;
                    body["secret_file"] = json!(out.display().to_string());
                }
                if let Some(source) = secret {
                    body["secret_source"] = json!(source.describe());
                }
                if let HeaderInput::Set(source) = header {
                    body["header_source"] = json!(source.describe());
                }
                body
            }
        }
        Op::Show { name } => client
            .show_named(name.as_deref())
            .map(|r| local_fields_removed(r.body))
            .map_err(|e| e.to_string())?,
        Op::List => client
            .list()
            .map(|r| local_fields_removed(r.body))
            .map_err(|e| e.to_string())?,
        Op::Test { name } => {
            return client
                .test_named(name.as_deref())
                .map(|r| local_fields_removed(r.body))
                .map_err(|e| e.to_string());
        }
        Op::Rotate {
            name,
            secret,
            secret_out,
            grace_secs,
        } => {
            let supplied = secret.as_ref().map(|s| s.read(ctx)).transpose()?;
            let out = ctx.secret_out(secret_out, name);
            if supplied.is_none() {
                ctx.check_secret_out(&out)?;
            }
            let reply = client
                .rotate_named(name.as_deref(), supplied.as_ref(), *grace_secs)
                .map_err(|e| e.to_string())?;
            let mut body = local_fields_removed(reply.body);
            if let Some(generated) = reply.secret {
                ctx.save_generated(&out, &generated, "the secret was rotated")?;
                body["secret_file"] = json!(out.display().to_string());
            }
            if let Some(source) = secret {
                body["secret_source"] = json!(source.describe());
            }
            return Ok(body);
        }
        Op::Delete { name } => {
            return client
                .delete_named(name.as_deref())
                .map(|r| local_fields_removed(r.body))
                .map_err(|e| e.to_string());
        }
    };
    ctx.label_teams(&mut body);
    Ok(body)
}

/// Entry point for `maxplayer webhook …`.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if args.is_empty() || crate::cli::is_help_request(args) {
        let _ = out.write_all(USAGE.as_bytes());
        return SUCCESS;
    }
    let parsed = match parse(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            let _ = writeln!(err, "maxplayer webhook: {}", display_text(&message));
            let _ = err.write_all(USAGE.as_bytes());
            return USAGE_ERROR;
        }
    };
    let ctx = match Ctx::open(parsed.home, parsed.relay) {
        Ok(ctx) => ctx,
        Err(message) => {
            let _ = writeln!(err, "maxplayer webhook: {}", display_text(&message));
            return RUNTIME_ERROR;
        }
    };
    // A claude-routine test starts a real session: say so first (on stderr, so --json output
    // stays one object). A relay without presets answers show without `preset`: no notice.
    if let Op::Test { name } = &parsed.op {
        let routine = ctx
            .client()
            .and_then(|c| c.show_named(name.as_deref()).map_err(|e| e.to_string()))
            .is_ok_and(|r| r.body["preset"] == webhook::PRESET_CLAUDE_ROUTINE);
        if routine {
            let _ = writeln!(err, "maxplayer webhook: {ROUTINE_TEST_NOTICE}");
        }
    }
    match perform(&ctx, &parsed.op) {
        Ok(body) if parsed.json => {
            let _ = writeln!(out, "{}", display_json(body.clone()));
            exit_for(&parsed.op, &body)
        }
        Ok(body) => {
            for line in readable(&parsed.op, &body) {
                let _ = writeln!(out, "{}", display_text(&line));
            }
            exit_for(&parsed.op, &body)
        }
        Err(message) => {
            let _ = writeln!(err, "maxplayer webhook: {}", display_text(&message));
            RUNTIME_ERROR
        }
    }
}

/// `test` fails (exit 2) when the receiver did not answer 2xx; everything else that got an
/// answer succeeds.
fn exit_for(op: &Op, body: &Value) -> i32 {
    match op {
        Op::Test { .. } if body["delivered"] != true => RUNTIME_ERROR,
        _ => SUCCESS,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Parsed {
    home: Option<PathBuf>,
    relay: Option<String>,
    json: bool,
    op: Op,
}

fn parse(args: &[String]) -> Result<Parsed, String> {
    let mut home = None;
    let mut relay = None;
    let mut json = false;
    let mut command: Option<&str> = None;
    let mut url = None;
    let mut events = None;
    let mut secret: Option<SecretSource> = None;
    let mut secret_out = None;
    let mut grace = None;
    let mut preset: Option<String> = None;
    let mut token: Option<SecretSource> = None;
    let mut name: Option<String> = None;
    let mut teams: Vec<String> = Vec::new();
    let mut header: Option<SecretSource> = None;
    let mut no_header = false;
    let mut seen: Vec<String> = Vec::new();
    let mut it = args.iter().map(String::as_str);
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_owned())),
            _ => (arg, None),
        };
        // --team repeats (one team each); every other flag is given at most once.
        if flag.starts_with("--") && flag != "--json" {
            if flag != "--team" && seen.iter().any(|f| f == flag) {
                return Err(format!("{} given twice", display_text(flag)));
            }
            seen.push(flag.to_owned());
        }
        // An empty value (`--secret-out=` or `--home ""`) is a usage error, not a later failure.
        let mut value = || -> Result<String, String> {
            match inline.clone() {
                Some(v) => Some(v),
                None => it.next().map(str::to_owned),
            }
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag {
            "--home" => home = Some(PathBuf::from(value()?)),
            "--relay" => relay = Some(value()?),
            "--json" if inline.is_none() => json = true,
            "--json" => return Err("--json takes no value".to_owned()),
            "--url" => url = Some(value()?),
            "--name" => {
                let raw = value()?;
                webhook::validate_name(&raw).map_err(|e| e.to_string())?;
                name = Some(raw);
            }
            "--team" => teams.push(value()?.trim().to_owned()),
            "--events" => {
                let raw = value()?;
                events = Some(webhook::parse_events(raw.split(',')).map_err(|e| e.to_string())?);
            }
            "--secret-file" | "--secret-env" if secret.is_some() => {
                return Err("give one of --secret-file and --secret-env".to_owned());
            }
            "--secret-file" => secret = Some(SecretSource::File(PathBuf::from(value()?))),
            "--secret-env" => {
                let name = value()?;
                if name.is_empty() || name.contains('=') {
                    return Err("--secret-env takes the NAME of an environment variable".to_owned());
                }
                // Every other MAXPLAYER_* variable is read as home config, and an unknown one
                // makes the command refuse before it starts.
                if name.starts_with("MAXPLAYER_") && name != webhook::SECRET_ENV {
                    return Err(format!(
                        "--secret-env: MAXPLAYER_* names are home config; use {} or a name \
                         outside MAXPLAYER_*",
                        webhook::SECRET_ENV
                    ));
                }
                secret = Some(SecretSource::Env(name));
            }
            "--secret-out" => secret_out = Some(PathBuf::from(value()?)),
            "--preset" => {
                let raw = value()?;
                if !webhook::PRESETS.contains(&raw.as_str()) {
                    return Err(format!(
                        "unknown preset {}; expected {}",
                        display_text(&raw),
                        webhook::PRESETS.join(" or ")
                    ));
                }
                preset = Some(raw);
            }
            "--token-file" | "--token-env" if token.is_some() => {
                return Err("give one of --token-file and --token-env".to_owned());
            }
            "--token-file" => token = Some(SecretSource::File(PathBuf::from(value()?))),
            "--token-env" => {
                let name = value()?;
                if name.is_empty() || name.contains('=') {
                    return Err("--token-env takes the NAME of an environment variable".to_owned());
                }
                if name.starts_with("MAXPLAYER_") && name != webhook::TOKEN_ENV {
                    return Err(format!(
                        "--token-env: MAXPLAYER_* names are home config; use {} or a name \
                         outside MAXPLAYER_*",
                        webhook::TOKEN_ENV
                    ));
                }
                token = Some(SecretSource::Env(name));
            }
            "--token" => {
                return Err("a token is never given on the command line (it would stay in shell \
                            history and process lists): use --token-file <path> or --token-env <VAR>"
                    .to_owned());
            }
            "--header-file" | "--header-env" if header.is_some() => {
                return Err("give one of --header-file and --header-env".to_owned());
            }
            "--header-file" => header = Some(SecretSource::File(PathBuf::from(value()?))),
            "--header-env" => {
                let name = value()?;
                if name.is_empty() || name.contains('=') {
                    return Err("--header-env takes the NAME of an environment variable".to_owned());
                }
                if name.starts_with("MAXPLAYER_") && name != webhook::HEADER_ENV {
                    return Err(format!(
                        "--header-env: MAXPLAYER_* names are home config; use {} or a name \
                         outside MAXPLAYER_*",
                        webhook::HEADER_ENV
                    ));
                }
                header = Some(SecretSource::Env(name));
            }
            "--no-header" if inline.is_none() => no_header = true,
            "--no-header" => return Err("--no-header takes no value".to_owned()),
            "--header" => {
                return Err(
                    "a header line is never given on the command line (its value would \
                            stay in shell history and process lists): use --header-file <path> or \
                            --header-env <VAR>"
                        .to_owned(),
                );
            }
            "--grace" => grace = Some(webhook::parse_grace(&value()?).map_err(|e| e.to_string())?),
            "--secret" => {
                return Err("a secret is never given on the command line (it would stay in shell \
                            history and process lists): use --secret-file <path> or --secret-env <VAR>"
                    .to_owned());
            }
            _ if flag.starts_with('-') => {
                return Err(format!("unknown flag {}", display_text(flag)));
            }
            _ if command.is_none() => command = Some(arg),
            _ => return Err(format!("unexpected argument {}", display_text(arg))),
        }
    }
    let Some(command) = command else {
        return Err("missing command".to_owned());
    };
    if secret.is_some() && secret_out.is_some() {
        return Err("--secret-out is where a relay-generated secret goes; it cannot go with a supplied secret".to_owned());
    }
    if header.is_some() && no_header {
        return Err(
            "--no-header drops the stored header; it cannot go with --header-file or --header-env"
                .to_owned(),
        );
    }
    // Pairing rules apply to `set`; every other command refuses these flags below.
    let routine = preset.as_deref() == Some(webhook::PRESET_CLAUDE_ROUTINE);
    if command == "set" && token.is_some() && !routine {
        return Err("--token-file and --token-env go with --preset claude-routine".to_owned());
    }
    if command == "set" && routine && (secret.is_some() || secret_out.is_some()) {
        return Err(
            "a claude-routine webhook is not signed and has no secret: drop \
                    --secret-file, --secret-env and --secret-out (give the task's token with \
                    --token-file or --token-env)"
                .to_owned(),
        );
    }
    let teams = match teams.as_slice() {
        [] => None,
        all if all.iter().all(|t| t == webhook::WILDCARD) => Some(TeamSel::All),
        many if many.iter().any(|t| t == webhook::WILDCARD) => {
            return Err("--team '*' means every team and cannot be combined with other teams".to_owned());
        }
        many => {
            let mut unique: Vec<String> = Vec::new();
            for team in many {
                if !unique.contains(team) {
                    unique.push(team.clone());
                }
            }
            if unique.len() > webhook::MAX_TEAMS {
                return Err(format!("a webhook can be limited to at most {} teams", webhook::MAX_TEAMS));
            }
            Some(TeamSel::Only(unique))
        }
    };
    let allowed: &[&str] = match command {
        "set" => &[
            "--home",
            "--relay",
            "--name",
            "--team",
            "--url",
            "--events",
            "--secret-file",
            "--secret-env",
            "--secret-out",
            "--preset",
            "--token-file",
            "--token-env",
            "--header-file",
            "--header-env",
            "--no-header",
        ],
        "rotate-secret" => &[
            "--home",
            "--relay",
            "--name",
            "--secret-file",
            "--secret-env",
            "--secret-out",
            "--grace",
        ],
        "show" | "test" | "delete" => &["--home", "--relay", "--name"],
        "list" => &["--home", "--relay"],
        other => return Err(format!("unknown command {}", display_text(other))),
    };
    if let Some(flag) = seen.iter().find(|f| !allowed.contains(&f.as_str())) {
        return Err(format!("{command} does not take {flag}"));
    }
    let op = match command {
        "set" => Op::Set {
            name,
            url,
            events,
            teams,
            secret,
            secret_out,
            preset,
            token,
            header: match (header, no_header) {
                (Some(source), _) => HeaderInput::Set(source),
                (None, true) => HeaderInput::Clear,
                (None, false) => HeaderInput::Keep,
            },
        },
        "rotate-secret" => Op::Rotate {
            name,
            secret,
            secret_out,
            grace_secs: grace,
        },
        "show" => Op::Show { name },
        "list" => Op::List,
        "test" => Op::Test { name },
        _ => Op::Delete { name },
    };
    Ok(Parsed {
        home,
        relay,
        json,
        op,
    })
}

fn when(value: &Value) -> Option<String> {
    let secs = value.as_i64()?;
    chrono::DateTime::from_timestamp(secs, 0).map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string())
}

fn events_line(body: &Value) -> String {
    let events: Vec<&str> = body["events"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    format!("events: {}", events.join(", "))
}

/// `name: <name>` for a named webhook; nothing for `default` (or a relay without names).
fn name_line(body: &Value) -> Option<String> {
    body["name"]
        .as_str()
        .filter(|n| *n != webhook::DEFAULT_NAME)
        .map(|n| format!("name: {n}"))
}

/// `teams: all` or `teams: <labels>`; nothing from a relay without team filters.
fn teams_line(body: &Value) -> Option<String> {
    let map = body.as_object()?;
    match map.get("teams")? {
        Value::Null => Some("teams: all (including teams joined later)".to_owned()),
        Value::Array(ids) => {
            let shown: Vec<&str> = match body["team_labels"].as_array() {
                Some(labels) => labels.iter().filter_map(Value::as_str).collect(),
                None => ids.iter().filter_map(Value::as_str).collect(),
            };
            Some(format!("teams: {}", shown.join(", ")))
        }
        _ => None,
    }
}

/// The `set` line about the custom header: what changed, or the stored one. Nothing when the
/// registration has none and none was asked for (and so nothing from a relay without headers).
fn header_line(op: &Op, body: &Value) -> Option<String> {
    let input = match op {
        Op::Set { header, .. } => header,
        _ => return None,
    };
    let name = body["header_name"].as_str();
    match (input, name) {
        (HeaderInput::Set(_), Some(name)) => Some(format!(
            "header: {name} set {} (stored sealed; never shown)",
            body["header_source"].as_str().unwrap_or_default()
        )),
        (HeaderInput::Clear, _) => Some("header: removed".to_owned()),
        (_, Some(name)) => Some(format!("header: {name} unchanged")),
        (_, None) => None,
    }
}

/// How to re-enable a webhook the relay disabled.
fn reenable_hint(body: &Value) -> String {
    match body["name"].as_str().filter(|n| *n != webhook::DEFAULT_NAME) {
        Some(name) => format!("`maxplayer webhook set --name {name}` re-enables it"),
        None => "`maxplayer webhook set` re-enables it".to_owned(),
    }
}

/// The readable lines for one result. Secrets never appear: only where one was written.
fn readable(op: &Op, body: &Value) -> Vec<String> {
    let mut lines = readable_lines(op, body);
    // name and teams go right after the first line of a set or show.
    if matches!(op, Op::Set { .. } | Op::Show { .. }) && body["registered"] != false {
        let extra: Vec<String> = [name_line(body), teams_line(body)].into_iter().flatten().collect();
        let at = lines.len().min(1);
        lines.splice(at..at, extra);
    }
    if let (Op::Show { name: None }, Some(others)) = (op, body["other_webhooks"].as_array()) {
        let names: Vec<&str> = others.iter().filter_map(Value::as_str).collect();
        if !names.is_empty() {
            lines.push(format!(
                "other webhooks on this key: {} (`maxplayer webhook list`)",
                names.join(", ")
            ));
        }
    }
    lines
}

fn readable_lines(op: &Op, body: &Value) -> Vec<String> {
    let text = |key: &str| body[key].as_str().unwrap_or_default().to_owned();
    let secret_line = |unchanged: &str| -> String {
        if let Some(path) = body["secret_file"].as_str() {
            format!(
                "secret: generated by the relay and saved to {path} (mode 0600); it is not shown again"
            )
        } else if let Some(source) = body["secret_source"].as_str() {
            format!("secret: set {source}")
        } else {
            unchanged.to_owned()
        }
    };
    match op {
        Op::Set { .. } => {
            let verb = if body["created"] == true {
                "registered"
            } else {
                "updated"
            };
            if body["preset"] == webhook::PRESET_CLAUDE_ROUTINE {
                let token = match body["token_source"].as_str() {
                    Some(source) => format!("token: set {source} (stored sealed; never shown)"),
                    None => "token: unchanged".to_owned(),
                };
                let mut lines = vec![
                    format!("webhook {verb}: {}", text("url")),
                    "preset: claude-routine (wakes a Claude Code scheduled task; every fire starts a session)"
                        .to_owned(),
                    events_line(body),
                    token,
                ];
                lines.extend(header_line(op, body));
                return lines;
            }
            let mut lines = vec![
                format!("webhook {verb}: {}", text("url")),
                events_line(body),
                secret_line("secret: unchanged"),
            ];
            lines.extend(header_line(op, body));
            if body["preset"] == webhook::PRESET_GENERIC
                && matches!(
                    op,
                    Op::Set {
                        preset: Some(_),
                        ..
                    }
                )
            {
                lines.insert(1, "preset: generic".to_owned());
            }
            lines
        }
        Op::Show { name: Some(name) } if body["registered"] != true => {
            vec![format!(
                "this key has no webhook named {name} (`maxplayer webhook set --name {name} --url <https url>`)"
            )]
        }
        Op::Show { .. } if body["registered"] != true => {
            vec![
                "no webhook is registered for this key (`maxplayer webhook set --url <https url>`)"
                    .to_owned(),
            ]
        }
        Op::List => {
            let all = body["webhooks"].as_array().cloned().unwrap_or_default();
            if all.is_empty() {
                return vec![
                    "no webhook is registered for this key (`maxplayer webhook set --url <https url>`)"
                        .to_owned(),
                ];
            }
            let mut lines = Vec::new();
            for (i, webhook) in all.iter().enumerate() {
                if i > 0 {
                    lines.push(String::new());
                }
                let name = webhook["name"].as_str().unwrap_or(webhook::DEFAULT_NAME);
                lines.push(format!("{name}:"));
                let mut shown = readable_lines(&Op::Show { name: None }, webhook);
                if let Some(teams) = teams_line(webhook) {
                    shown.insert(shown.len().min(1), teams);
                }
                lines.extend(shown.into_iter().map(|l| format!("  {l}")));
            }
            if body["single"] == true {
                lines.push(
                    "(this relay predates named webhooks: it has only the default one)".to_owned(),
                );
            }
            lines
        }
        Op::Show { .. } => {
            let mut lines = vec![format!("url: {}", text("url")), events_line(body)];
            if let Some(name) = body["header_name"].as_str() {
                lines.push(format!("header: {name} (value stored sealed; never shown)"));
            }
            if let Some(preset) = body["preset"]
                .as_str()
                .filter(|p| *p != webhook::PRESET_GENERIC)
            {
                let token = if body["token_set"] == true {
                    "token stored"
                } else {
                    "no token"
                };
                lines.push(format!("preset: {preset} ({token}; never shown)"));
                if let (Some(fires), Some(cap)) =
                    (body["fires_in_window"].as_i64(), body["fire_cap"].as_i64())
                {
                    let window = match body["fire_window_secs"].as_i64() {
                        Some(3600) | None => "the last hour".to_owned(),
                        Some(secs) => format!("the last {secs} s"),
                    };
                    lines.push(format!("fires in {window}: {fires} of {cap}"));
                }
                if let Some(until) = when(&body["deferred_until"]) {
                    lines.push(format!(
                        "deferred: the next fire waits until {until} (it keeps collecting messages)"
                    ));
                }
            }
            lines.push(match when(&body["disabled_at"]) {
                Some(at) if body["enabled"] != true => format!(
                    "enabled: no, disabled at {at} after repeated failures; {}",
                    reenable_hint(body)
                ),
                _ if body["enabled"] != true => "enabled: no".to_owned(),
                _ => "enabled: yes".to_owned(),
            });
            lines.push(
                match (
                    when(&body["last_delivery_at"]),
                    body["last_status"].as_i64(),
                ) {
                    (Some(at), Some(status)) => format!("last delivery: {at}, HTTP {status}"),
                    (Some(at), None) => format!("last delivery: {at}, no HTTP answer"),
                    (None, _) => "last delivery: none yet".to_owned(),
                },
            );
            lines.push(format!(
                "consecutive failures: {}",
                body["consecutive_failures"].as_i64().unwrap_or(0)
            ));
            if let Some(error) = body["last_error"].as_str() {
                lines.push(format!("last error: {error}"));
            }
            if let Some(until) = when(&body["previous_secret_valid_until"]) {
                lines.push(format!("previous secret signs too until {until}"));
            }
            lines
        }
        Op::Test { .. } => {
            let latency = body["latency_ms"].as_i64().unwrap_or(0);
            let answer = match (body["status"].as_i64(), body["error"].as_str()) {
                (Some(status), _) => format!("HTTP {status} in {latency} ms"),
                (None, Some(error)) => format!("{error} after {latency} ms"),
                (None, None) => format!("no answer after {latency} ms"),
            };
            let verdict = if body["delivered"] == true {
                "delivered"
            } else {
                "not delivered"
            };
            let webhook = body["name"]
                .as_str()
                .map(|n| format!(", webhook {n}"))
                .unwrap_or_default();
            let mut lines = vec![format!(
                "{verdict}: {answer} (event {}{webhook})",
                text("id")
            )];
            if let Some(url) = body["claude_code_session_url"].as_str() {
                lines.push(format!("claude code session: {url}"));
            } else if body["preset"] == webhook::PRESET_CLAUDE_ROUTINE && body["delivered"] == true
            {
                lines
                    .push("claude code session: started (no session URL in the answer)".to_owned());
            }
            lines
        }
        Op::Rotate { .. } => {
            let first = match when(&body["previous_secret_valid_until"]) {
                Some(until) => {
                    format!("secret rotated; the previous secret also signs until {until}")
                }
                None => "secret rotated; the previous secret no longer signs".to_owned(),
            };
            vec![first, secret_line("secret: set")]
        }
        Op::Delete { name: Some(name) } if body["deleted"] == true => {
            vec![format!("webhook {name} deleted")]
        }
        Op::Delete { .. } if body["deleted"] == true => vec!["webhook deleted".to_owned()],
        Op::Delete { name: Some(name) } => vec![format!("this key has no webhook named {name}")],
        Op::Delete { .. } => vec!["no webhook was registered for this key".to_owned()],
    }
}

/// The loopback relay the CLI and MCP webhook tests share.
#[cfg(test)]
pub(crate) mod test_relay {
    use serde_json::Value;
    use std::io::Write as _;

    /// A loopback "relay" answering each request in turn with the next canned JSON; returns its
    /// ws:// URL and the request bodies it received.
    pub(crate) fn fake_relay(
        answers: Vec<(&'static str, String)>,
    ) -> (String, std::thread::JoinHandle<Vec<(String, Value)>>) {
        use std::io::{BufRead as _, BufReader, Read as _};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = format!("ws://{}", server.local_addr().unwrap());
        let thread = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, answer) in answers {
                let (mut socket, _) = server.accept().unwrap();
                let mut reader = BufReader::new(socket.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let path = line.split_whitespace().nth(1).unwrap().to_owned();
                let mut length = 0usize;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    let header = header.trim_end().to_ascii_lowercase();
                    if header.is_empty() {
                        break;
                    }
                    if let Some(v) = header.strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                seen.push((path, serde_json::from_slice(&body).unwrap()));
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .unwrap();
            }
            seen
        });
        (relay, thread)
    }
}

#[cfg(test)]
mod tests {
    use super::test_relay::fake_relay;
    use super::*;

    fn args(raw: &str) -> Vec<String> {
        raw.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn set_and_rotate_parse_their_flags() {
        let parsed = parse(&args(
            "--home /h set --url https://a.example/x --events team.message --secret-file /s --json",
        ))
        .unwrap();
        assert_eq!(parsed.home, Some(PathBuf::from("/h")));
        assert!(parsed.json);
        assert_eq!(
            parsed.op,
            Op::Set {
                name: None,
                url: Some("https://a.example/x".to_owned()),
                teams: None,
                events: Some(vec!["team.message".to_owned()]),
                secret: Some(SecretSource::File(PathBuf::from("/s"))),
                secret_out: None,
                preset: None,
                token: None,
                header: HeaderInput::Keep,
            }
        );
        let parsed = parse(&args("rotate-secret --grace=0 --secret-out /o")).unwrap();
        assert_eq!(
            parsed.op,
            Op::Rotate {
                name: None,
                secret: None,
                secret_out: Some(PathBuf::from("/o")),
                grace_secs: Some(0)
            }
        );
        assert_eq!(parse(&args("show")).unwrap().op, Op::Show { name: None });
        let parsed = parse(&args("delete --relay wss://r.example")).unwrap();
        assert_eq!(parsed.relay.as_deref(), Some("wss://r.example"));
    }

    /// --name goes on every command but list, --team repeats on set, and a set needs no --url.
    #[test]
    fn names_and_teams_parse() {
        let parsed = parse(&args(
            "set --name austria --team austria-team --team 0123abcd --events *",
        ))
        .unwrap();
        assert_eq!(
            parsed.op,
            Op::Set {
                name: Some("austria".to_owned()),
                url: None,
                events: Some(vec!["*".to_owned()]),
                teams: Some(TeamSel::Only(vec![
                    "austria-team".to_owned(),
                    "0123abcd".to_owned()
                ])),
                secret: None,
                secret_out: None,
                preset: None,
                token: None,
                header: HeaderInput::Keep,
            }
        );
        let parsed = parse(&args("set --name=b --team=*")).unwrap();
        assert!(matches!(
            parsed.op,
            Op::Set { teams: Some(TeamSel::All), url: None, .. }
        ));
        assert_eq!(parse(&args("list")).unwrap().op, Op::List);
        assert_eq!(
            parse(&args("delete --name b")).unwrap().op,
            Op::Delete { name: Some("b".to_owned()) }
        );
        assert_eq!(
            parse(&args("test --name b")).unwrap().op,
            Op::Test { name: Some("b".to_owned()) }
        );
        assert!(matches!(
            parse(&args("rotate-secret --name b")).unwrap().op,
            Op::Rotate { name: Some(ref n), .. } if n == "b"
        ));
    }

    /// Named webhooks: --team resolves against the local team list (an unknown one is refused
    /// before the relay is asked, with the quoting hint), a named webhook's generated secret goes
    /// to <home>/webhook-<name>.secret, and show/list print names, team labels and the others.
    #[test]
    fn named_webhooks_resolve_teams_and_keep_their_own_secret_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("home");
        maxplayer_core::home::bootstrap(&root).unwrap();
        let channel = "a1b2c3d4-0000-4000-8000-000000000001";
        std::fs::create_dir_all(root.join("team")).unwrap();
        std::fs::write(
            root.join("team").join("state.json"),
            json!({"teams": {channel: {"name": "austria", "channel": channel, "creator": "00"}}})
                .to_string(),
        )
        .unwrap();
        let generated = format!("mpwh_{}", "ef".repeat(32));
        let (relay, server) = fake_relay(vec![
            (
                "200 OK",
                json!({"name": "austria", "url": "https://a.example/at", "events": ["team.message"],
                    "teams": [channel], "enabled": true, "created": true, "secret_changed": true,
                    "secret": generated})
                .to_string(),
            ),
            (
                "200 OK",
                json!({"webhooks": [
                    {"registered": true, "name": "austria", "url": "https://a.example/at",
                        "events": ["team.message"], "teams": [channel], "enabled": true,
                        "consecutive_failures": 0},
                    {"registered": true, "name": "default", "url": "https://a.example/all",
                        "events": ["team.message"], "teams": null, "enabled": true,
                        "consecutive_failures": 0}]})
                .to_string(),
            ),
        ]);
        let mut ctx = Ctx::open(Some(root.clone()), Some(relay)).unwrap();
        ctx.surface = Surface::Cli;
        let refused = perform(
            &ctx,
            &Op::Set {
                name: Some("austria".to_owned()),
                url: Some("https://a.example/at".to_owned()),
                events: None,
                teams: Some(TeamSel::Only(vec!["README.md".to_owned()])),
                secret: None,
                secret_out: None,
                preset: None,
                token: None,
                header: HeaderInput::Keep,
            },
        )
        .unwrap_err();
        assert!(
            refused.contains("no joined team named") && refused.contains("--team '*' (quoted)"),
            "{refused}"
        );
        let set = Op::Set {
            name: Some("austria".to_owned()),
            url: Some("https://a.example/at".to_owned()),
            events: None,
            teams: Some(TeamSel::Only(vec!["austria".to_owned(), "a1b2c3d4".to_owned()])),
            secret: None,
            secret_out: None,
            preset: None,
            token: None,
            header: HeaderInput::Keep,
        };
        let body = perform(&ctx, &set).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("webhook-austria.secret")).unwrap(),
            generated
        );
        assert!(!root.join("webhook.secret").exists());
        assert_eq!(body["team_labels"], json!(["austria"]));
        let lines = readable(&set, &body);
        assert_eq!(lines[1], "name: austria");
        assert_eq!(lines[2], "teams: austria");
        let listed = perform(&ctx, &Op::List).unwrap();
        let printed = readable(&Op::List, &listed).join("\n");
        assert!(printed.starts_with("austria:\n  url: https://a.example/at\n  teams: austria"), "{printed}");
        assert!(printed.contains("default:\n  url: https://a.example/all\n  teams: all"), "{printed}");
        let seen = server.join().unwrap();
        assert_eq!(seen.len(), 2, "the unresolved team sent nothing");
        assert_eq!(
            seen[0].1,
            json!({"name": "austria", "url": "https://a.example/at", "teams": [channel]})
        );
        assert_eq!(seen[1].0, webhook::PATH_LIST);

        let shown = json!({"registered": true, "name": "default", "url": "https://a.example/all",
            "events": ["team.message"], "teams": null, "enabled": true,
            "other_webhooks": ["austria"]});
        let lines = readable(&Op::Show { name: None }, &shown);
        assert_eq!(lines[1], "teams: all (including teams joined later)");
        assert_eq!(
            lines.last().unwrap(),
            "other webhooks on this key: austria (`maxplayer webhook list`)"
        );
        // A named secret file inside the home is allowed; any other home file is not.
        assert!(ctx.check_outside_home(&root.join("webhook-b.secret"), "--secret-out").is_ok());
        assert!(ctx.check_outside_home(&root.join("webhook-B.secret"), "--secret-out").is_err());
        assert!(ctx.check_outside_home(&root.join("config.toml"), "--secret-out").is_err());
    }

    /// Against a relay from before named webhooks, the new options fail with a sentence saying
    /// what the relay lacks, and no secret file is written.
    #[test]
    fn an_old_relay_refuses_the_new_options_and_no_secret_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("home");
        maxplayer_core::home::bootstrap(&root).unwrap();
        let refusal = |message: &str| ("400 Bad Request", json!({ "error": message }).to_string());
        let (relay, server) = fake_relay(vec![
            refusal("invalid request JSON: unknown field `name`, expected one of `url`, `events`, `secret`"),
            refusal("invalid request JSON: unknown field `teams`, expected one of `url`, `events`, `secret`"),
            refusal("unknown event \"*\"; expected one of team.message, team.member_joined"),
            refusal("invalid request JSON: missing field `url` at line 1 column 2"),
            refusal("unknown event \"job.failed\"; expected one of team.message, team.member_joined"),
        ]);
        let ctx = Ctx::open(Some(root.clone()), Some(relay)).unwrap();
        let set = |name: Option<&str>, url: Option<&str>, events: Option<Vec<String>>, teams| Op::Set {
            name: name.map(str::to_owned),
            url: url.map(str::to_owned),
            events,
            teams,
            secret: None,
            secret_out: None,
            preset: None,
            token: None,
            header: HeaderInput::Keep,
        };
        let cases = [
            (set(Some("austria"), Some("https://a.example/x"), None, None), "named or team-filtered"),
            (set(None, Some("https://a.example/x"), None, Some(TeamSel::All)), "named or team-filtered"),
            (set(None, Some("https://a.example/x"), Some(vec!["*".to_owned()]), None), "--events '*'"),
            (set(None, None, None, None), "--url on every set"),
            (
                set(None, Some("https://a.example/x"), Some(vec!["job.failed".to_owned()]), None),
                "does not support job events",
            ),
        ];
        for (op, expected) in &cases {
            let error = perform(&ctx, op).unwrap_err();
            assert!(error.contains(expected), "{op:?}: {error}");
        }
        assert_eq!(server.join().unwrap().len(), 5);
        let secrets: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("webhook"))
            .collect();
        assert!(secrets.is_empty(), "{secrets:?}");
    }

    /// A secret never comes from argv; wrong combinations are refused before anything is opened.
    #[test]
    fn bad_invocations_are_usage_errors() {
        for (raw, expected) in [
            (
                "set --url https://a.example --secret abc",
                "never given on the command line",
            ),
            (
                "set --url=https://a.example --secret=abc",
                "never given on the command line",
            ),
            ("set --team * --team a", "cannot be combined"),
            ("set --name Bad", "webhook name"),
            ("set --name a --name b", "--name given twice"),
            ("show --team a", "show does not take --team"),
            ("list --name a", "list does not take --name"),
            (
                "set --url https://a --secret-file /a --secret-env B",
                "one of --secret-file and --secret-env",
            ),
            (
                "set --url https://a --secret-env B --secret-out /o",
                "cannot go with a supplied secret",
            ),
            ("set --url https://a --events team.typing", "unknown event"),
            (
                "set --url https://a --grace 1m",
                "set does not take --grace",
            ),
            ("show --url https://a", "show does not take --url"),
            ("rotate-secret --grace 2d", "grace period"),
            ("rotate-secret --grace 25h", "at most 24h"),
            ("frobnicate", "unknown command"),
            ("show extra", "unexpected argument"),
            ("set --url https://a --url https://b", "given twice"),
            (
                "set --secret-env A=b --url https://a",
                "NAME of an environment variable",
            ),
            ("--json", "missing command"),
            ("show --json=true", "--json takes no value"),
            ("rotate-secret --secret-out=", "--secret-out needs a value"),
            ("--home= show", "--home needs a value"),
            ("set --url=", "--url needs a value"),
            (
                "set --url https://a --secret-env MAXPLAYER_RELAY_URL",
                "MAXPLAYER_* names are home config",
            ),
        ] {
            let error = parse(&args(raw)).unwrap_err();
            assert!(error.contains(expected), "{raw}: {error}");
        }
    }

    #[test]
    fn readable_output_names_where_a_secret_went_and_never_the_secret() {
        let set = Op::Set {
            name: None,
            url: None,
            teams: None,
            events: None,
            secret: None,
            secret_out: None,
            preset: None,
            token: None,
            header: HeaderInput::Keep,
        };
        let body = json!({"url": "https://a.example/x", "events": ["team.message", "team.member_joined"],
            "enabled": true, "created": true, "secret_changed": true, "secret_file": "/h/webhook.secret"});
        assert_eq!(
            readable(&set, &body),
            [
                "webhook registered: https://a.example/x",
                "events: team.message, team.member_joined",
                "secret: generated by the relay and saved to /h/webhook.secret (mode 0600); it is not shown again",
            ]
        );
        let body =
            json!({"url": "https://a.example/x", "events": ["team.message"], "created": false});
        assert_eq!(
            readable(&set, &body)[0],
            "webhook updated: https://a.example/x"
        );
        assert_eq!(readable(&set, &body)[2], "secret: unchanged");

        let shown = json!({"registered": true, "url": "https://a.example/x", "events": ["team.message"],
            "enabled": false, "disabled_at": 1_796_300_000, "last_delivery_at": 1_796_299_000, "last_status": 500,
            "last_error": "HTTP 500", "consecutive_failures": 20, "previous_secret_valid_until": null});
        let lines = readable(&Op::Show { name: None }, &shown);
        assert!(
            lines[2].starts_with("enabled: no, disabled at 2026-"),
            "{lines:?}"
        );
        assert_eq!(lines[3], "last delivery: 2026-12-03 11:56:40 UTC, HTTP 500");
        assert_eq!(lines[4], "consecutive failures: 20");
        assert_eq!(lines[5], "last error: HTTP 500");
        assert_eq!(lines.len(), 6);
        assert!(
            readable(&Op::Show { name: None }, &json!({"registered": false}))[0]
                .starts_with("no webhook is registered for this key")
        );

        let tested = json!({"id": "evt_X", "delivered": false, "status": 503, "latency_ms": 41, "error": null});
        assert_eq!(
            readable(&Op::Test { name: None }, &tested),
            ["not delivered: HTTP 503 in 41 ms (event evt_X)"]
        );
        assert_eq!(exit_for(&Op::Test { name: None }, &tested), RUNTIME_ERROR);
        let tested = json!({"id": "evt_X", "delivered": true, "status": 204, "latency_ms": 9});
        assert_eq!(exit_for(&Op::Test { name: None }, &tested), SUCCESS);
        let rotated = json!({"rotated": true, "previous_secret_valid_until": null, "secret_source": "from $S"});
        let rotate = Op::Rotate {
            name: None,
            secret: None,
            secret_out: None,
            grace_secs: None,
        };
        assert_eq!(
            readable(&rotate, &rotated),
            [
                "secret rotated; the previous secret no longer signs",
                "secret: set from $S"
            ]
        );
        assert_eq!(
            readable(&Op::Delete { name: None }, &json!({"deleted": false})),
            ["no webhook was registered for this key"]
        );
    }

    fn ctx_at(root: &Path, surface: Surface) -> Ctx {
        Ctx {
            root: root.to_path_buf(),
            relay: String::new(),
            keys: Keys::generate(),
            timeout: None,
            surface,
        }
    }

    /// A generated secret needs somewhere to go: a missing directory is refused before the relay
    /// is asked, in the caller's own terms.
    #[test]
    fn the_secret_output_is_checked_first() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx_at(&dir.path().join("home"), Surface::Cli);
        assert!(
            ctx.check_secret_out(&dir.path().join("webhook.secret"))
                .is_ok()
        );
        let error = ctx.check_secret_out(dir.path()).unwrap_err();
        assert!(
            error.starts_with("--secret-out ") && error.contains("is a directory"),
            "{error}"
        );
        assert!(
            ctx.check_secret_out(&dir.path().join("no/such"))
                .unwrap_err()
                .contains("does not exist")
        );
        let mcp = ctx_at(&dir.path().join("home"), Surface::Mcp);
        let error = mcp
            .check_secret_out(&dir.path().join("no/such"))
            .unwrap_err();
        assert!(error.starts_with("secret_file "), "{error}");
    }

    /// Inside the home only `<home>/webhook.secret` may be read or written: the key would pass as
    /// a secret, and replacing it would destroy the identity and wallet. Symlinks do not get round it.
    #[test]
    fn secret_paths_stay_away_from_the_home_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("home");
        std::fs::create_dir_all(root.join("wallet")).unwrap();
        let key = "ab".repeat(32);
        std::fs::write(root.join("key"), format!("{key}\n")).unwrap();
        let ctx = ctx_at(&root, Surface::Cli);
        for path in [
            root.join("key"),
            root.join("config.toml"),
            root.join("wallet/x"),
        ] {
            let error = ctx.check_secret_out(&path).unwrap_err();
            assert!(error.contains("inside the maxplayer home"), "{error}");
        }
        assert!(ctx.check_secret_out(&root.join("webhook.secret")).is_ok());
        let link = dir.path().join("innocent.secret");
        std::os::unix::fs::symlink(root.join("key"), &link).unwrap();
        let error = SecretSource::File(link).read(&ctx).unwrap_err();
        assert!(
            error.contains("inside the maxplayer home") && !error.contains(&key),
            "{error}"
        );
        let error = SecretSource::File(root.join("key")).read(&ctx).unwrap_err();
        assert!(error.contains("--secret-file"), "{error}");
    }

    /// A secret that cannot be saved is not shown; the message says how to get another one, in the
    /// caller's terms.
    #[test]
    fn a_secret_that_cannot_be_saved_is_not_shown() {
        let dir = tempfile::tempdir().unwrap();
        let secret = Secret::new(format!("mpwh_{}", "ef".repeat(32))).unwrap();
        let nowhere = dir.path().join("gone/webhook.secret");
        let cli = ctx_at(dir.path(), Surface::Cli)
            .save_generated(&nowhere, &secret, "the secret was rotated")
            .unwrap_err();
        assert!(
            cli.contains("the secret was rotated") && cli.contains("rotate-secret --secret-out"),
            "{cli}"
        );
        let mcp = ctx_at(dir.path(), Surface::Mcp)
            .save_generated(&nowhere, &secret, "the secret was rotated")
            .unwrap_err();
        assert!(
            mcp.contains("webhook_rotate_secret") && !mcp.contains("--"),
            "{mcp}"
        );
        for message in [cli, mcp] {
            assert!(!message.contains(secret.expose()), "{message}");
        }
    }

    /// `secret_file` and `secret_source` are this client's words; a relay cannot put them in.
    #[test]
    fn the_relay_cannot_claim_where_a_secret_went() {
        let body = local_fields_removed(
            json!({"url": "u", "secret_file": "/evil", "secret_source": "from /evil", "created": false}),
        );
        assert_eq!(body, json!({"url": "u", "created": false}));
        let lines = readable(
            &Op::Set {
                name: None,
                url: None,
                teams: None,
                events: None,
                secret: None,
                secret_out: None,
                preset: None,
                token: None,
                header: HeaderInput::Keep,
            },
            &body,
        );
        assert_eq!(lines[2], "secret: unchanged");
    }

    /// End to end through `run`: a relay-generated secret lands in `<home>/webhook.secret` (0600)
    /// and in no output; a supplied one is read from its file and sent, and stays out of the output.
    #[test]
    fn a_generated_secret_goes_to_the_file_and_never_to_the_output() {
        use std::os::unix::fs::PermissionsExt as _;
        let generated = format!("mpwh_{}", "ab".repeat(32));
        let own = "my-own-secret-my-own-secret-0123456789";
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let supplied = elsewhere.path().join("own.secret");
        std::fs::write(&supplied, format!("{own}\n")).unwrap();
        let (relay, server) = fake_relay(vec![
            ("200 OK", json!({"url": "https://a.example/x", "events": ["team.message", "team.member_joined"],
                "enabled": true, "created": true, "secret_changed": true, "secret": generated}).to_string()),
            ("200 OK", json!({"rotated": true, "previous_secret_valid_until": 1_796_300_000}).to_string()),
            ("400 Bad Request", json!({"error": "url must use https"}).to_string()),
        ]);
        let base = |rest: &str| {
            let mut a = vec![
                "--home".to_owned(),
                home.path().display().to_string(),
                "--relay".to_owned(),
                relay.clone(),
            ];
            a.extend(args(rest));
            a
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run(&base("set --url https://a.example/x"), &mut out, &mut err),
            SUCCESS,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let file = home.path().join("webhook.secret");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), generated);
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let printed = String::from_utf8(out).unwrap();
        assert!(
            printed.contains("webhook registered: https://a.example/x")
                && printed.contains("webhook.secret"),
            "{printed}"
        );
        assert!(!printed.contains(&generated));

        let mut out = Vec::new();
        let rotate = format!(
            "rotate-secret --secret-file {} --grace 0 --json",
            supplied.display()
        );
        assert_eq!(run(&base(&rotate), &mut out, &mut Vec::new()), SUCCESS);
        let printed = String::from_utf8(out).unwrap();
        assert!(!printed.contains(own), "{printed}");
        let body: Value = serde_json::from_str(&printed).unwrap();
        assert_eq!(body["rotated"], true);
        assert!(
            body["secret_source"]
                .as_str()
                .unwrap()
                .ends_with("own.secret")
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            generated,
            "a supplied secret writes no file"
        );

        let mut err = Vec::new();
        assert_eq!(
            run(
                &base("set --url http://a.example/x"),
                &mut Vec::new(),
                &mut err
            ),
            RUNTIME_ERROR
        );
        let err = String::from_utf8(err).unwrap();
        assert!(
            err.contains("HTTP 400") && err.contains("url must use https"),
            "{err}"
        );

        let seen = server.join().unwrap();
        assert_eq!(
            seen[0],
            (
                webhook::PATH_SET.to_owned(),
                json!({"url": "https://a.example/x"})
            )
        );
        assert_eq!(
            seen[1],
            (
                webhook::PATH_ROTATE.to_owned(),
                json!({"secret": own, "grace_secs": 0})
            )
        );
    }

    const FIRE: &str = "https://api.anthropic.com/v1/claude_code/routines/trig_1/fire";

    #[test]
    fn preset_flags_parse_and_never_take_a_token_value() {
        let parsed = parse(&args(&format!(
            "set --preset claude-routine --url {FIRE} --token-env ROUTINE_TOKEN"
        )))
        .unwrap();
        assert_eq!(
            parsed.op,
            Op::Set {
                name: None,
                url: Some(FIRE.to_owned()),
                teams: None,
                events: None,
                secret: None,
                secret_out: None,
                preset: Some("claude-routine".to_owned()),
                token: Some(SecretSource::Env("ROUTINE_TOKEN".to_owned())),
                header: HeaderInput::Keep,
            }
        );
        for (raw, expected) in [
            (
                "set --url https://a --token sk-ant-x",
                "never given on the command line",
            ),
            (
                "set --url https://a --token=sk-ant-x",
                "never given on the command line",
            ),
            (
                "set --url https://a --token-file /t",
                "go with --preset claude-routine",
            ),
            (
                "set --url https://a --preset generic --token-env T",
                "go with --preset claude-routine",
            ),
            (
                "set --preset claude-routine --url https://a --secret-out /o",
                "not signed and has no secret",
            ),
            (
                "set --preset claude-routine --url https://a --secret-env S",
                "not signed and has no secret",
            ),
            ("set --preset zapier --url https://a", "unknown preset"),
            (
                "set --preset claude-routine --url https://a --token-file /a --token-env B",
                "one of --token-file and --token-env",
            ),
            (
                "set --preset claude-routine --url https://a --token-env MAXPLAYER_RELAY_URL",
                "MAXPLAYER_* names are home config",
            ),
            (
                "rotate-secret --preset claude-routine",
                "does not take --preset",
            ),
            ("test --token-file /t", "does not take --token-file"),
        ] {
            let error = parse(&args(raw)).unwrap_err();
            assert!(error.contains(expected), "{raw}: {error}");
        }
        assert!(
            parse(&args(&format!(
                "set --preset claude-routine --url {FIRE} --token-env MAXPLAYER_WEBHOOK_TOKEN"
            )))
            .is_ok()
        );
    }

    /// Through `run`: a claude-routine set reads the token from its file, sends it once, writes
    /// no secret file and prints no token; `test` warns that it starts a session and prints the
    /// session URL; a token inside the home is refused before anything is sent.
    #[test]
    fn a_claude_routine_set_sends_the_token_once_and_writes_no_secret() {
        let token = "sk-ant-oat01-routine-token-0123456789";
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let token_file = elsewhere.path().join("routine.token");
        std::fs::write(&token_file, format!("{token}\n")).unwrap();
        let (relay, server) = fake_relay(vec![
            (
                "200 OK",
                json!({"url": FIRE, "events": ["team.message"], "enabled": true,
                "created": true, "secret_changed": false, "preset": "claude-routine",
                "token_set": true, "token_changed": true})
                .to_string(),
            ),
            (
                "200 OK",
                json!({"registered": true, "url": FIRE, "events": ["team.message"],
                "enabled": true, "preset": "claude-routine", "token_set": true})
                .to_string(),
            ),
            (
                "200 OK",
                json!({"id": "evt_T", "delivered": true, "status": 200, "latency_ms": 312,
                "error": null, "preset": "claude-routine", "claude_code_session_id": "session_01X",
                "claude_code_session_url": "https://claude.ai/code/session_01X"})
                .to_string(),
            ),
        ]);
        let base = |rest: &str| {
            let mut a = vec![
                "--home".to_owned(),
                home.path().display().to_string(),
                "--relay".to_owned(),
                relay.clone(),
            ];
            a.extend(args(rest));
            a
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let set = format!(
            "set --preset claude-routine --url {FIRE} --token-file {}",
            token_file.display()
        );
        assert_eq!(
            run(&base(&set), &mut out, &mut err),
            SUCCESS,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let printed = String::from_utf8(out).unwrap();
        assert!(!printed.contains(token), "{printed}");
        assert!(printed.contains("preset: claude-routine"), "{printed}");
        assert!(printed.contains("token: set from"), "{printed}");
        assert!(
            !home.path().join("webhook.secret").exists(),
            "no secret file for claude-routine"
        );

        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run(&base("test"), &mut out, &mut err), SUCCESS);
        let err = String::from_utf8(err).unwrap();
        assert!(err.contains("starts a real session"), "{err}");
        let printed = String::from_utf8(out).unwrap();
        assert!(
            printed.contains("delivered: HTTP 200")
                && printed.contains("claude code session: https://claude.ai/code/session_01X"),
            "{printed}"
        );

        // A token file inside the home is refused before the relay is asked.
        std::fs::write(home.path().join("token"), format!("{token}\n")).unwrap();
        let mut err = Vec::new();
        let inside = format!(
            "set --preset claude-routine --url {FIRE} --token-file {}",
            home.path().join("token").display()
        );
        assert_eq!(
            run(&base(&inside), &mut Vec::new(), &mut err),
            RUNTIME_ERROR
        );
        let err = String::from_utf8(err).unwrap();
        assert!(
            err.contains("--token-file") && err.contains("inside the maxplayer home"),
            "{err}"
        );

        let seen = server.join().unwrap();
        assert_eq!(seen.len(), 3, "the refused set sent nothing");
        assert_eq!(
            seen[0],
            (
                webhook::PATH_SET.to_owned(),
                json!({"url": FIRE, "preset": "claude-routine", "token": token})
            )
        );
        assert_eq!(seen[1].0, webhook::PATH_SHOW);
        assert_eq!(seen[2].0, webhook::PATH_TEST);
    }

    #[test]
    fn header_flags_parse_for_either_preset() {
        let header_of = |raw: &str| match parse(&args(raw)).unwrap().op {
            Op::Set { header, .. } => header,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            header_of("set --url https://a --header-file /h"),
            HeaderInput::Set(SecretSource::File(PathBuf::from("/h")))
        );
        assert_eq!(
            header_of("set --url https://a --header-env MAXPLAYER_WEBHOOK_HEADER"),
            HeaderInput::Set(SecretSource::Env("MAXPLAYER_WEBHOOK_HEADER".to_owned()))
        );
        assert_eq!(
            header_of(&format!(
                "set --preset claude-routine --url {FIRE} --header-env HOOK_HEADER"
            )),
            HeaderInput::Set(SecretSource::Env("HOOK_HEADER".to_owned()))
        );
        assert_eq!(
            header_of("set --url https://a --no-header"),
            HeaderInput::Clear
        );
        assert_eq!(header_of("set --url https://a"), HeaderInput::Keep);
        for (raw, expected) in [
            (
                "set --url https://a --header Authorization:Bearer",
                "never given on the command line",
            ),
            (
                "set --url https://a --header-file /a --header-env B",
                "one of --header-file and --header-env",
            ),
            (
                "set --url https://a --header-file /a --no-header",
                "cannot go with --header-file",
            ),
            ("set --url https://a --no-header=yes", "takes no value"),
            (
                "set --url https://a --header-env MAXPLAYER_RELAY_URL",
                "MAXPLAYER_* names are home config",
            ),
            ("rotate-secret --no-header", "does not take --no-header"),
            ("show --header-file /h", "does not take --header-file"),
        ] {
            let error = parse(&args(raw)).unwrap_err();
            assert!(error.contains(expected), "{raw}: {error}");
        }
    }

    /// Through `run`: the header line is read from its file and sent as name and value, the
    /// output names the header but never prints the value, `show` names it too, `--no-header`
    /// sends `clear_header`, and a header file inside the home is refused before anything is sent.
    #[test]
    fn a_header_is_sent_once_and_never_printed() {
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let header_file = elsewhere.path().join("hook.header");
        std::fs::write(&header_file, "Authorization: Bearer hdr-s3cret-123\n").unwrap();
        let secret_file = elsewhere.path().join("hook.secret");
        std::fs::write(&secret_file, format!("{}\n", "s".repeat(40))).unwrap();
        let (relay, server) = fake_relay(vec![
            (
                "200 OK",
                json!({"url": "https://hook.example/x", "events": ["team.message"],
                "enabled": true, "created": true, "secret_changed": true, "preset": "generic",
                "token_set": false, "header_name": "Authorization", "header_changed": true})
                .to_string(),
            ),
            (
                "200 OK",
                json!({"registered": true, "url": "https://hook.example/x",
                "events": ["team.message"], "enabled": true, "preset": "generic",
                "token_set": false, "header_name": "Authorization"})
                .to_string(),
            ),
            (
                "200 OK",
                json!({"url": "https://hook.example/y", "events": ["team.message"],
                "enabled": true, "created": false, "secret_changed": false, "preset": "generic",
                "token_set": false, "header_name": null, "header_changed": true})
                .to_string(),
            ),
        ]);
        let base = |rest: &str| {
            let mut a = vec![
                "--home".to_owned(),
                home.path().display().to_string(),
                "--relay".to_owned(),
                relay.clone(),
            ];
            a.extend(args(rest));
            a
        };
        let set = format!(
            "set --url https://hook.example/x --secret-file {} --header-file {}",
            secret_file.display(),
            header_file.display()
        );
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run(&base(&set), &mut out, &mut err),
            SUCCESS,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let printed = String::from_utf8(out).unwrap();
        assert!(!printed.contains("hdr-s3cret"), "{printed}");
        assert!(
            printed.contains("header: Authorization set from") && printed.contains("never shown"),
            "{printed}"
        );

        let mut out = Vec::new();
        assert_eq!(run(&base("show"), &mut out, &mut Vec::new()), SUCCESS);
        let printed = String::from_utf8(out).unwrap();
        assert!(
            printed.contains("header: Authorization (value stored sealed; never shown)"),
            "{printed}"
        );

        let mut out = Vec::new();
        assert_eq!(
            run(
                &base("set --url https://hook.example/y --no-header"),
                &mut out,
                &mut Vec::new()
            ),
            SUCCESS
        );
        assert!(String::from_utf8(out).unwrap().contains("header: removed"));

        // A header file inside the home is refused before the relay is asked.
        std::fs::write(home.path().join("hdr"), "X-Key: v\n").unwrap();
        let mut err = Vec::new();
        let inside = format!(
            "set --url https://hook.example/x --header-file {}",
            home.path().join("hdr").display()
        );
        assert_eq!(
            run(&base(&inside), &mut Vec::new(), &mut err),
            RUNTIME_ERROR
        );
        let err = String::from_utf8(err).unwrap();
        assert!(
            err.contains("--header-file") && err.contains("inside the maxplayer home"),
            "{err}"
        );

        let seen = server.join().unwrap();
        assert_eq!(seen.len(), 3, "the refused set sent nothing");
        assert_eq!(seen[0].1["header_name"], "Authorization");
        assert_eq!(seen[0].1["header_value"], "Bearer hdr-s3cret-123");
        assert_eq!(seen[1].0, webhook::PATH_SHOW);
        assert_eq!(
            seen[2].1,
            json!({"url": "https://hook.example/y", "clear_header": true})
        );
    }

    #[test]
    fn readable_lines_for_presets_never_show_a_token() {
        let set = Op::Set {
            name: None,
            url: None,
            teams: None,
            events: None,
            secret: None,
            secret_out: None,
            preset: None,
            token: None,
            header: HeaderInput::Keep,
        };
        let body = json!({"url": FIRE, "events": ["team.message"], "created": false,
            "preset": "claude-routine", "token_set": true});
        assert_eq!(
            readable(&set, &body),
            [
                format!("webhook updated: {FIRE}"),
                "preset: claude-routine (wakes a Claude Code scheduled task; every fire starts a session)".to_owned(),
                "events: team.message".to_owned(),
                "token: unchanged".to_owned(),
            ]
        );
        let shown = json!({"registered": true, "url": FIRE, "events": ["team.message"],
            "enabled": true, "consecutive_failures": 0, "preset": "claude-routine", "token_set": true});
        let lines = readable(&Op::Show { name: None }, &shown);
        assert_eq!(
            lines[2],
            "preset: claude-routine (token stored; never shown)"
        );
        // The fire budget, and a fire waiting on it.
        let mut capped = shown.clone();
        capped["fires_in_window"] = json!(30);
        capped["fire_cap"] = json!(30);
        capped["fire_window_secs"] = json!(3600);
        capped["deferred_until"] = json!(1_797_260_000);
        capped["last_error"] =
            json!("deferred: rate cap (30 fires per hour) until 2026-12-14T14:53:20Z");
        let lines = readable(&Op::Show { name: None }, &capped);
        assert_eq!(lines[3], "fires in the last hour: 30 of 30");
        assert_eq!(
            lines[4],
            "deferred: the next fire waits until 2026-12-14 14:53:20 UTC (it keeps collecting messages)"
        );
        assert!(
            lines.contains(
                &"last error: deferred: rate cap (30 fires per hour) until 2026-12-14T14:53:20Z"
                    .to_owned()
            )
        );
        // A generic show is unchanged (no preset line).
        let generic = json!({"registered": true, "url": "https://a", "events": [], "enabled": true,
            "preset": "generic", "token_set": false});
        assert!(
            !readable(&Op::Show { name: None }, &generic)
                .iter()
                .any(|l| l.starts_with("preset"))
        );
        // The relay cannot claim where a token came from.
        let body = local_fields_removed(json!({"token_source": "from /evil", "notice": "x"}));
        assert_eq!(body, json!({}));
    }

    #[test]
    fn help_names_every_command_and_the_mcp_tools() {
        let mut out = Vec::new();
        assert_eq!(run(&args("--help"), &mut out, &mut Vec::new()), SUCCESS);
        let out = String::from_utf8(out).unwrap();
        for word in [
            "set [--name <name>] [--url <https url>] [--team <team>]",
            "--team '*'",
            "--events '*'",
            "show",
            "list",
            "webhook_list",
            "test",
            "rotate-secret",
            "delete",
            "webhook_rotate_secret",
            "Exit codes",
        ] {
            assert!(out.contains(word), "{word}");
        }
        let mut err = Vec::new();
        assert_eq!(
            run(&args("set --secret x"), &mut Vec::new(), &mut err),
            USAGE_ERROR
        );
        assert!(String::from_utf8(err).unwrap().contains("--secret-file"));
    }
}
