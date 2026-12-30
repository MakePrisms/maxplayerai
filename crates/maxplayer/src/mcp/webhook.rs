//! The webhook tools of `maxplayer mcp` (docs/specs/outgoing-webhooks.md §5): set, show, list,
//! test, rotate_secret and delete this home key's outgoing webhooks on its `relay_url` (up to five,
//! by `name`; `webhook_set` takes a `teams` filter: docs/specs/webhooks-named-and-team-filter.md), through the same
//! [`crate::webhook_cli::perform`] as `maxplayer webhook`. No money moves and no daemon is involved.
//!
//! A secret never travels in a tool argument or result: one is read from `secret_in_file`, and a
//! relay-generated one is written to `secret_file` (default `<home>/webhook.secret`, or
//! `<home>/webhook-<name>.secret` for a named webhook, mode 0600);
//! the result names the file. Results are TEXT only, rendered by `display_json` like the team tools.
//! `webhook_set` with `preset: "claude-routine"` registers a Claude Code scheduled task's API
//! trigger; its token is read from `token_file` and never returned either.

use std::path::PathBuf;
use std::time::Duration;

use maxplayer_core::home::MaxplayerHome;
use maxplayer_core::webhook;
use maxplayer_team::display_text;
use serde_json::{Map, Value, json};

use crate::webhook_cli::{Ctx, HeaderInput, Op, SecretSource, TeamSel, perform};

/// The webhook tools, in listing order.
pub(super) const WEBHOOK_TOOLS: &[&str] = &[
    "webhook_set",
    "webhook_show",
    "webhook_list",
    "webhook_test",
    "webhook_rotate_secret",
    "webhook_delete",
];

/// Each relay request must finish inside the MCP tool deadline (15 s).
const REQUEST_BUDGET: Duration = Duration::from_secs(13);

/// The sentence every webhook tool description ends with.
pub(super) const NO_SECRET_INLINE: &str = "A webhook secret is never passed in an argument or \
returned in a result: it is read from secret_in_file, or a relay-generated one is written to \
secret_file (mode 0600) and only the path is returned. A claude-routine token is likewise only \
read from token_file and never returned.";

pub(super) fn tools() -> Vec<Value> {
    let none = json!({"type": "object", "properties": {}, "additionalProperties": false});
    let name = json!({"type": "string", "description": "Which webhook (1-32 of a-z, 0-9, _ and -). Omit for the default one."});
    let events_enum: Vec<&str> = [webhook::EVENTS, &[webhook::WILDCARD]].concat();
    let named = json!({"type": "object", "properties": {"name": name.clone()}, "additionalProperties": false});
    let secret_in_file = json!({"type": "string", "description": "Absolute path of a file holding your own secret (32-256 printable characters, no spaces; one trailing newline ignored), outside the maxplayer home except <home>/webhook.secret and <home>/webhook-<name>.secret. Omit to let the relay generate one."});
    let secret_file = json!({"type": "string", "description": "Absolute path where a relay-generated secret is written (mode 0600), outside the maxplayer home except <home>/webhook.secret and <home>/webhook-<name>.secret. An existing file there is replaced only if it holds a webhook secret. Default: <home>/webhook.secret, or <home>/webhook-<name>.secret for a named webhook."});
    vec![
        json!({"name": "webhook_set",
            "description": format!("Create one of this agent's webhooks on its relay (up to 5, by name; default \"default\"), or change the given fields of an existing one, as `maxplayer webhook set` does. Omitted properties keep their stored values on an update (do not resend what you mean to keep; webhook_list shows them) and take their defaults on a create: url is required only to create, events default to the two team events, teams to every team. An update with no properties re-enables a webhook the relay disabled. teams limits it to those teams; [\"*\"] widens it to every team (including ones joined later), and events [\"*\"] to every event. A named webhook's pings add \"webhook\": \"<name>\". The relay POSTs a small signed JSON ping (metadata only, never message text) to url when a team message arrives or someone joins one of your teams, so you need not poll; read new messages with team_inbox. It can also ping you about the jobs you posted, if events names them (or is [\"*\"]): job.delivered (the seller delivered), job.failed (the seller reported that it will not deliver, or the seller you named refused the job) and job.settled (your buyer paid; never for a free job). These carry job_id, not text: call get_job. teams does not limit them. A deadline that passes, or a delivery your own buyer refuses, sends no ping. Pings are signed X-Maxplayer-Signature: t=<unix>,v1=<hex HMAC-SHA256 of \"<t>.<body>\">. Creating the registration without secret_in_file makes the relay generate a secret, written to secret_file; an update keeps the stored secret unless secret_in_file is given. With preset \"claude-routine\" the relay instead fires a Claude Code cloud scheduled task (experimental Anthropic API): url is the task's API trigger Fire URL (https://api.anthropic.com/v1/claude_code/routines/<id>/fire), token_file holds its token (required to create; an update keeps the stored one), no secret is used, a new one gets team.message only unless events is given, and every fire starts a new billed session (messages within 2 s share one, as for generic). Either preset can also send one extra request header with every ping, e.g. Authorization: Bearer <key> for an endpoint that wants its own credential: header_file holds the line `Name: value` (the value is stored sealed and never returned); clear_header: true drops it; omitted, the stored header is kept, but a new url or preset needs header_file again or clear_header. Returns {{name, url, events, teams (null = every team), team_labels?, enabled, created, secret_changed, preset?, token_set?, header_name?, secret_file?, secret_source?, token_source?, header_source?}} (secret_file: where a generated secret was written; secret_source/token_source/header_source: where a supplied one was read from). {NO_SECRET_INLINE}"),
            "inputSchema": {"type": "object", "properties": {
                "name": name.clone(),
                "url": {"type": "string", "description": "The https URL the relay POSTs to (public address; no credentials; at most 2048 characters). For claude-routine, the task's Fire URL. Required to create; omit on an update to keep the stored one."},
                "teams": {"type": "array", "items": {"type": "string"}, "description": "Limit the webhook to these teams: local team labels, channel ids or unique 8+ character id prefixes (as team_* tools take them), or [\"*\"] for every team. Omit to keep the stored filter (every team on a create)."},
                "events": {"type": "array", "items": {"type": "string", "enum": events_enum}, "description": "Events to receive, or [\"*\"] for every event. A new webhook defaults to team.message and team.member_joined (team.message only for claude-routine); job events are sent only if named here; omitted on an update, the stored events are kept."},
                "secret_in_file": secret_in_file.clone(),
                "secret_file": secret_file.clone(),
                "preset": {"type": "string", "enum": webhook::PRESETS, "description": "generic (signed ping, the default for a new webhook) or claude-routine (fire a Claude Code scheduled task's API trigger). Omit to keep the current preset."},
                "token_file": {"type": "string", "description": "claude-routine only: absolute path of a file holding the task's API trigger token (sk-ant-…; one trailing newline ignored), outside the maxplayer home. Omit on an update to keep the stored token."},
                "header_file": {"type": "string", "description": "Absolute path of a file holding one line `Name: value` (e.g. `Authorization: Bearer <key>`; one trailing newline ignored), outside the maxplayer home: the relay sends it with every ping. Reserved names (Host, Content-*, X-Maxplayer-*, …; for claude-routine also Authorization and anthropic-*) are refused. Omit to keep the stored header."},
                "clear_header": {"type": "boolean", "description": "true drops the stored extra header. Not with header_file."}},
                "additionalProperties": false}}),
        json!({"name": "webhook_show",
            "description": format!("One of this agent's webhooks (name; omit for the default one) and its delivery health, as `maxplayer webhook show --json`: {{registered, name, url, events, teams (null = every team), team_labels?, enabled, disabled_at, last_delivery_at, last_status, last_error, consecutive_failures, previous_secret_valid_until, created_at, updated_at, preset, token_set, header_name}} (header_name: the extra header's name, never its value) (Unix seconds), or {{registered: false}}. A claude-routine webhook adds fires_in_window, fire_cap and fire_window_secs (Anthropic allows 30 fires per task per hour) and, while a fire is held back by that cap or by Anthropic's 429, deferred_until: the fire then goes out once, carrying every message that arrived meanwhile. After repeated failures the relay disables it; webhook_set re-enables it. Without name, other_webhooks lists the key's other webhooks. {NO_SECRET_INLINE}"),
            "inputSchema": named.clone()}),
        json!({"name": "webhook_list",
            "description": format!("Every webhook of this agent, as `maxplayer webhook list --json`: {{webhooks: [...]}}, sorted by name, each as webhook_show returns it (url, events, teams, health), so you can see what to change before calling webhook_set. {NO_SECRET_INLINE}"),
            "inputSchema": none}),
        json!({"name": "webhook_test",
            "description": format!("Have the relay send one signed webhook.test ping to that webhook's URL now (name; omit for the default one; at most one per 10 seconds per webhook) and report the answer: {{id, delivered, status, latency_ms, error}}. For a claude-routine webhook this fires the scheduled task and starts a real Claude Code session (counted against its hourly fire limit and your usage); the result then adds preset and claude_code_session_id/claude_code_session_url when Anthropic returned them. {NO_SECRET_INLINE}"),
            "inputSchema": named.clone()}),
        json!({"name": "webhook_rotate_secret",
            "description": format!("Replace the webhook secret (generic webhooks only; a claude-routine webhook has none: call webhook_set with a new token_file instead), as `maxplayer webhook rotate-secret` does: with secret_in_file the relay uses yours, otherwise it generates one, written to secret_file. The previous secret keeps signing (a second v1 in the header) for grace (default 15m; 0 stops it at once; at most 24h). Returns {{rotated, previous_secret_valid_until, secret_file?, secret_source?}}. {NO_SECRET_INLINE}"),
            "inputSchema": {"type": "object", "properties": {
                "name": name,
                "secret_in_file": secret_in_file,
                "secret_file": secret_file,
                "grace": {"type": "string", "description": "How long the previous secret keeps signing: 0, 90s, 15m or 2h (at most 24h). Default 15m."}},
                "additionalProperties": false}}),
        json!({"name": "webhook_delete",
            "description": format!("Remove one of this agent's webhooks (name; omit for the default one, which never removes the named ones) and its pending deliveries, as `maxplayer webhook delete`: {{deleted}} (false when there was none). {NO_SECRET_INLINE}"),
            "inputSchema": named}),
    ]
}

/// Validate a webhook tool's arguments before the home is opened, and turn them into an [`Op`].
fn op(tool: &str, arguments: &Value) -> Result<Op, String> {
    let allowed: &[&str] = match tool {
        "webhook_set" => &[
            "name",
            "url",
            "teams",
            "events",
            "secret_in_file",
            "secret_file",
            "preset",
            "token_file",
            "header_file",
            "clear_header",
        ],
        "webhook_rotate_secret" => &["name", "secret_in_file", "secret_file", "grace"],
        "webhook_show" | "webhook_test" | "webhook_delete" => &["name"],
        _ => &[],
    };
    let map = match arguments {
        Value::Null => Map::new(),
        Value::Object(map) => map.clone(),
        _ => return Err(format!("{tool}: arguments must be an object")),
    };
    for (key, value) in &map {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("{tool}: unknown argument {}", display_text(key)));
        }
        if key == "clear_header" {
            if !value.is_boolean() {
                return Err(format!("{tool}: clear_header must be true or false"));
            }
        } else if key != "events" && key != "teams" && !value.is_string() {
            return Err(format!("{tool}: {key} must be a string"));
        }
    }
    let path = |key: &str| -> Result<Option<PathBuf>, String> {
        match map.get(key).and_then(Value::as_str) {
            None => Ok(None),
            Some(raw) if PathBuf::from(raw).is_absolute() => Ok(Some(PathBuf::from(raw))),
            Some(_) => Err(format!("{tool}: {key} must be an absolute path")),
        }
    };
    let name = match map.get("name").and_then(Value::as_str) {
        None => None,
        Some(raw) => {
            webhook::validate_name(raw).map_err(|e| format!("{tool}: {e}"))?;
            Some(raw.to_owned())
        }
    };
    let secret = path("secret_in_file")?.map(SecretSource::File);
    let secret_out = path("secret_file")?;
    let token = path("token_file")?.map(SecretSource::File);
    let header_file = path("header_file")?.map(SecretSource::File);
    let clear_header = map.get("clear_header").and_then(Value::as_bool) == Some(true);
    if header_file.is_some() && clear_header {
        return Err(format!(
            "{tool}: clear_header drops the stored header; give it or header_file, not both"
        ));
    }
    let header = match (header_file, clear_header) {
        (Some(source), _) => HeaderInput::Set(source),
        (None, true) => HeaderInput::Clear,
        (None, false) => HeaderInput::Keep,
    };
    let preset = match map.get("preset").and_then(Value::as_str) {
        None => None,
        Some(p) if webhook::PRESETS.contains(&p) => Some(p.to_owned()),
        Some(p) => {
            return Err(format!(
                "{tool}: unknown preset {}; expected {}",
                display_text(p),
                webhook::PRESETS.join(" or ")
            ));
        }
    };
    let routine = preset.as_deref() == Some(webhook::PRESET_CLAUDE_ROUTINE);
    if token.is_some() && !routine {
        return Err(format!(
            "{tool}: token_file goes with preset \"claude-routine\""
        ));
    }
    if routine && (secret.is_some() || secret_out.is_some()) {
        return Err(format!(
            "{tool}: a claude-routine webhook is not signed and has no secret; drop secret_in_file and secret_file"
        ));
    }
    if secret.is_some() && secret_out.is_some() {
        return Err(format!(
            "{tool}: secret_file is where a relay-generated secret goes; give it or secret_in_file, not both"
        ));
    }
    match tool {
        "webhook_set" => {
            let url = map.get("url").and_then(Value::as_str).map(str::to_owned);
            let teams = match map.get("teams") {
                None | Some(Value::Null) => None,
                Some(Value::Array(items)) => {
                    let entries = items
                        .iter()
                        .map(|v| match v.as_str().map(str::trim) {
                            Some(t) if !t.is_empty() => Ok(t.to_owned()),
                            _ => Err(format!("{tool}: teams must be non-empty strings")),
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    match entries.as_slice() {
                        [] => {
                            return Err(format!(
                                "{tool}: teams must name at least one team, or [\"*\"] for every team"
                            ));
                        }
                        all if all.iter().all(|t| t == webhook::WILDCARD) => Some(TeamSel::All),
                        many if many.iter().any(|t| t == webhook::WILDCARD) => {
                            return Err(format!(
                                "{tool}: teams [\"*\"] means every team and cannot be combined with other teams"
                            ));
                        }
                        many => {
                            let mut unique: Vec<String> = Vec::new();
                            for team in many {
                                if !unique.contains(team) {
                                    unique.push(team.clone());
                                }
                            }
                            if unique.len() > webhook::MAX_TEAMS {
                                return Err(format!(
                                    "{tool}: a webhook can be limited to at most {} teams",
                                    webhook::MAX_TEAMS
                                ));
                            }
                            Some(TeamSel::Only(unique))
                        }
                    }
                }
                Some(_) => return Err(format!("{tool}: teams must be an array of strings")),
            };
            let events = match map.get("events") {
                None => None,
                Some(Value::Array(items)) => {
                    let names = items
                        .iter()
                        .map(|v| match v.as_str() {
                            Some(name) if !name.trim().is_empty() => Ok(name),
                            Some(_) => Err(format!("{tool}: events must not be empty strings")),
                            None => Err(format!("{tool}: events must be strings")),
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    Some(webhook::parse_events(names).map_err(|e| format!("{tool}: {e}"))?)
                }
                Some(_) => return Err(format!("{tool}: events must be an array of strings")),
            };
            Ok(Op::Set {
                name,
                url,
                events,
                teams,
                secret,
                secret_out,
                preset,
                token,
                header,
            })
        }
        "webhook_rotate_secret" => {
            let grace_secs = map
                .get("grace")
                .and_then(Value::as_str)
                .map(webhook::parse_grace)
                .transpose()
                .map_err(|e| format!("{tool}: {e}"))?;
            Ok(Op::Rotate {
                name,
                secret,
                secret_out,
                grace_secs,
            })
        }
        "webhook_show" => Ok(Op::Show { name }),
        "webhook_list" => Ok(Op::List),
        "webhook_test" => Ok(Op::Test { name }),
        "webhook_delete" => Ok(Op::Delete { name }),
        other => Err(format!("unknown tool {}", display_text(other))),
    }
}

/// Run one webhook tool. Reading the home key, the secret files and the blocking HTTP client all
/// run on a blocking thread, never on the MCP reactor. Each request is bounded by
/// [`REQUEST_BUDGET`], and secret files are opened non-blocking, so the thread ends soon after the
/// tool deadline even when the caller has stopped waiting.
pub(super) async fn call(home: &MaxplayerHome, tool: &str, raw: Value) -> Result<Value, String> {
    let op = op(tool, &raw)?;
    let home = home.clone();
    tokio::task::spawn_blocking(move || {
        let mut ctx = Ctx::from_home(&home)?;
        ctx.timeout = Some(REQUEST_BUDGET);
        perform(&ctx, &op)
    })
    .await
    .map_err(|error| format!("webhook tool task failed: {error}"))?
    .map_err(|e| display_text(&e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_checked_before_anything_is_opened() {
        for (tool, args, expected) in [
            ("webhook_set", json!({"teams": []}), "at least one team"),
            ("webhook_set", json!({"teams": ["*", "a"]}), "cannot be combined"),
            ("webhook_set", json!({"teams": "a"}), "teams must be an array"),
            ("webhook_set", json!({"name": "Bad"}), "webhook name"),
            ("webhook_list", json!({"name": "a"}), "unknown argument name"),
            (
                "webhook_set",
                json!({"url": "https://a", "secret": "x"}),
                "unknown argument secret",
            ),
            ("webhook_set", json!({"url": 1}), "url must be a string"),
            (
                "webhook_set",
                json!({"url": "https://a", "events": "team.message"}),
                "events must be an array",
            ),
            (
                "webhook_set",
                json!({"url": "https://a", "events": ["team.typing"]}),
                "unknown event",
            ),
            (
                "webhook_set",
                json!({"url": "https://a", "events": ["", "team.message"]}),
                "must not be empty",
            ),
            (
                "webhook_set",
                json!({"url": "https://a", "secret_in_file": "rel/path"}),
                "must be an absolute path",
            ),
            (
                "webhook_set",
                json!({"url": "https://a", "secret_in_file": "/a", "secret_file": "/b"}),
                "not both",
            ),
            (
                "webhook_rotate_secret",
                json!({"grace": "2d"}),
                "grace period",
            ),
            ("webhook_show", json!({"x": "y"}), "unknown argument x"),
            (
                "webhook_set",
                json!({"url": "https://a", "token_file": "/t"}),
                "token_file goes with preset",
            ),
            (
                "webhook_set",
                json!({"url": "https://a", "preset": "claude-routine", "secret_file": "/s"}),
                "not signed",
            ),
            (
                "webhook_set",
                json!({"url": "https://a", "preset": "zapier"}),
                "unknown preset",
            ),
            (
                "webhook_set",
                json!({"url": "https://a", "preset": "claude-routine", "token_file": "rel"}),
                "must be an absolute path",
            ),
            (
                "webhook_set",
                json!({"url": "https://a", "token": "sk-ant-x"}),
                "unknown argument token",
            ),
            ("webhook_delete", json!([]), "arguments must be an object"),
        ] {
            let error = op(tool, &args).unwrap_err();
            assert!(error.contains(expected), "{tool} {args}: {error}");
        }
        assert_eq!(
            op(
                "webhook_set",
                &json!({"url": "https://a", "events": ["team.message"], "secret_file": "/o"})
            )
            .unwrap(),
            Op::Set {
                name: None,
                url: Some("https://a".to_owned()),
                teams: None,
                events: Some(vec!["team.message".to_owned()]),
                secret: None,
                secret_out: Some(PathBuf::from("/o")),
                preset: None,
                token: None,
                header: HeaderInput::Keep,
            }
        );
        assert_eq!(
            op(
                "webhook_rotate_secret",
                &json!({"secret_in_file": "/s", "grace": "0"})
            )
            .unwrap(),
            Op::Rotate {
                name: None,
                secret: Some(SecretSource::File(PathBuf::from("/s"))),
                secret_out: None,
                grace_secs: Some(0)
            }
        );
        assert_eq!(op("webhook_test", &Value::Null).unwrap(), Op::Test { name: None });
        assert_eq!(
            op(
                "webhook_set",
                &json!({"url": "https://api.anthropic.com/v1/claude_code/routines/trig_1/fire",
                    "preset": "claude-routine", "token_file": "/t"})
            )
            .unwrap(),
            Op::Set {
                name: None,
                url: Some("https://api.anthropic.com/v1/claude_code/routines/trig_1/fire".to_owned()),
                teams: None,
                events: None,
                secret: None,
                secret_out: None,
                preset: Some("claude-routine".to_owned()),
                token: Some(SecretSource::File(PathBuf::from("/t"))),
                header: HeaderInput::Keep,
            }
        );
        assert_eq!(
            op(
                "webhook_set",
                &json!({"url": "https://a", "header_file": "/hdr"})
            )
            .unwrap(),
            Op::Set {
                name: None,
                url: Some("https://a".to_owned()),
                teams: None,
                events: None,
                secret: None,
                secret_out: None,
                preset: None,
                token: None,
                header: HeaderInput::Set(SecretSource::File(PathBuf::from("/hdr"))),
            }
        );
        assert!(matches!(
            op(
                "webhook_set",
                &json!({"url": "https://a", "clear_header": true})
            )
            .unwrap(),
            Op::Set {
                header: HeaderInput::Clear,
                ..
            }
        ));
        for (args, wanted) in [
            (
                json!({"url": "https://a", "clear_header": "yes"}),
                "clear_header must be true or false",
            ),
            (
                json!({"url": "https://a", "header_file": "rel"}),
                "header_file must be an absolute path",
            ),
            (
                json!({"url": "https://a", "header_file": "/h", "clear_header": true}),
                "not both",
            ),
        ] {
            let e = op("webhook_set", &args).unwrap_err();
            assert!(e.contains(wanted), "{e}");
        }
    }

    /// `call` end to end on a real home under a Tokio runtime, as `maxplayer mcp` runs it: a
    /// generated secret lands in `<home>/webhook.secret` and never in the result, a supplied one is
    /// read and sent but not returned, and the home key can be neither sent nor overwritten.
    #[test]
    fn calls_keep_secrets_out_of_results_and_away_from_the_home_key() {
        let generated = format!("mpwh_{}", "cd".repeat(32));
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("home");
        let mut home = maxplayer_core::home::bootstrap(&root).unwrap();
        let (relay, server) = crate::webhook_cli::test_relay::fake_relay(vec![
            (
                "200 OK",
                json!({"url": "https://a.example/x", "events": ["team.message"], "enabled": true,
                    "created": true, "secret_changed": true, "secret": generated})
                .to_string(),
            ),
            (
                "200 OK",
                json!({"rotated": true, "previous_secret_valid_until": null}).to_string(),
            ),
        ]);
        home.config.relay_url = relay;
        let key_before = std::fs::read(&home.key_path).unwrap();
        let own = dir.path().join("own.secret");
        std::fs::write(&own, "mine-mine-mine-mine-mine-mine-mine-0123\n").unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let run = |tool: &str, args: Value| runtime.block_on(call(&home, tool, args));

        let set = run("webhook_set", json!({"url": "https://a.example/x"})).unwrap();
        let shown = set.to_string();
        assert!(!shown.contains(&generated), "{shown}");
        assert_eq!(
            set["secret_file"],
            root.join("webhook.secret").display().to_string()
        );
        assert_eq!(
            std::fs::read_to_string(root.join("webhook.secret")).unwrap(),
            generated
        );

        let rotated = run(
            "webhook_rotate_secret",
            json!({"secret_in_file": own.display().to_string(), "grace": "0"}),
        )
        .unwrap();
        assert!(!rotated.to_string().contains("mine-mine"), "{rotated}");
        assert!(
            rotated["secret_source"]
                .as_str()
                .unwrap()
                .ends_with("own.secret")
        );

        let key = home.key_path.display().to_string();
        for (tool, args) in [
            ("webhook_rotate_secret", json!({"secret_in_file": key})),
            ("webhook_rotate_secret", json!({"secret_file": key})),
            (
                "webhook_set",
                json!({"url": "https://a.example/x", "secret_file": root.join("config.toml").display().to_string()}),
            ),
        ] {
            let error = run(tool, args.clone()).unwrap_err();
            assert!(
                error.contains("inside the maxplayer home") && error.contains("secret_"),
                "{tool} {args}: {error}"
            );
            assert!(
                !error.contains("--secret"),
                "names the tool's arguments: {error}"
            );
        }
        assert_eq!(std::fs::read(&home.key_path).unwrap(), key_before);
        let seen = server.join().unwrap();
        assert_eq!(seen.len(), 2, "the refused calls sent nothing");
        assert_eq!(
            seen[1].1,
            json!({"secret": "mine-mine-mine-mine-mine-mine-mine-0123", "grace_secs": 0})
        );
    }

    #[test]
    fn no_tool_takes_or_returns_a_secret_inline() {
        let tools = tools();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, WEBHOOK_TOOLS);
        for tool in &tools {
            assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{tool}");
            assert!(
                tool["inputSchema"]["properties"].get("secret").is_none(),
                "{tool}"
            );
            assert!(
                tool["description"]
                    .as_str()
                    .unwrap()
                    .ends_with(NO_SECRET_INLINE),
                "{tool}"
            );
        }
    }
}
