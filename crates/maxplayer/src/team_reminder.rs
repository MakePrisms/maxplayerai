//! What a new team still needs, named right after `team create` / `team join` (CLI) and
//! `team_create` / `team_join` (MCP). Creating or joining is half the setup (team-setup): an
//! agent that stopped there never saw its members' replies. Two things can be missing:
//!
//! - a wake-up for this team: no enabled webhook of this key covers it (`teams` null, or a list
//!   naming it, with `team.message`) and no healthy `team watch` runs on this home. A scheduled
//!   `team inbox` cannot be seen from here, so the line says so instead of claiming nothing wakes;
//! - the trust answer, which only the human gives, so it is always named.
//!
//! The check is best effort and never fails the create or join that already happened.

use std::path::{Path, PathBuf};
use std::time::Duration;

use maxplayer_core::webhook::WebhookClient;
use maxplayer_team::{Home, display_text};
use nostr_sdk::prelude::Keys;
use serde_json::Value;

/// The guide both surfaces point to.
pub(crate) const SETUP_URL: &str =
    "https://www.maxplayer.ai/.well-known/skills/team-setup/skill.md";

/// How long the CLI waits for the relay's webhook list.
pub(crate) const CLI_TIMEOUT: Duration = Duration::from_secs(10);

/// What wakes this home's agent for one team.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Wake {
    /// An enabled webhook of this key covers the team: its name.
    Webhook(String),
    /// A healthy `team watch` runs on this home (it covers every team).
    Watch,
    /// Neither.
    Missing,
    /// The webhook list could not be read: why.
    Unknown(String),
}

/// Which surface the lines are for: the CLI names commands, MCP names tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Surface {
    Cli,
    Mcp,
}

/// Whether one entry of `webhook list` wakes for messages in `channel`: enabled, subscribed to
/// `team.message` (an entry without `events` counts as subscribed), and `teams` null (every
/// team, also what a relay without named webhooks reports) or a list naming the channel.
pub(crate) fn covers(webhook: &Value, channel: &str) -> bool {
    let events = match &webhook["events"] {
        Value::Array(events) => events.iter().any(|e| e == "team.message"),
        _ => true,
    };
    let teams = match &webhook["teams"] {
        Value::Null => true,
        Value::Array(ids) => ids.iter().any(|id| id == channel),
        _ => false,
    };
    webhook["enabled"] == true && events && teams
}

/// Blocking: the watch status file, then the relay's webhook list. Run it off the reactor.
fn wake_blocking(root: &Path, relay: &str, keys: Keys, channel: &str, timeout: Duration) -> Wake {
    if maxplayer_team::read_watch_status(root).is_ok_and(|s| s.healthy()) {
        return Wake::Watch;
    }
    let listed = WebhookClient::with_timeout(relay, keys, timeout).and_then(|client| client.list());
    match listed {
        Ok(reply) => reply.body["webhooks"]
            .as_array()
            .and_then(|webhooks| webhooks.iter().find(|w| covers(w, channel)))
            .map(|w| Wake::Webhook(w["name"].as_str().unwrap_or("default").to_owned()))
            .unwrap_or(Wake::Missing),
        Err(e) => Wake::Unknown(e.to_string()),
    }
}

/// What wakes `home`'s agent for `channel`, asking the relay for at most `timeout`.
pub(crate) async fn wake(home: &Home, channel: &str, timeout: Duration) -> Wake {
    if timeout.is_zero() {
        return Wake::Unknown("no time left to ask the relay".to_owned());
    }
    let (root, relay, keys, channel): (PathBuf, String, Keys, String) = (
        home.root.clone(),
        home.relay.clone(),
        home.keys.clone(),
        channel.to_owned(),
    );
    tokio::task::spawn_blocking(move || wake_blocking(&root, &relay, keys, &channel, timeout))
        .await
        .unwrap_or_else(|e| Wake::Unknown(format!("check failed: {e}")))
}

/// The reminder lines for team `label` (our own local label, escaped): a wake-up when none was
/// found, then the trust question, always.
pub(crate) fn lines(label: &str, wake: &Wake, surface: Surface) -> Vec<String> {
    let team = display_text(label);
    let mut out = vec![];
    let set_up = match surface {
        Surface::Cli => format!(
            "`maxplayer webhook set --name <name> --team {team} --url <https url>` (`team watch --notify` or a scheduled `team inbox {team}` where nothing can receive a webhook)"
        ),
        Surface::Mcp => format!(
            "webhook_set with name, url and teams: [\"{team}\"] (a scheduled team_inbox with teams: [\"{team}\"] where nothing can receive a webhook)"
        ),
    };
    match wake {
        Wake::Webhook(_) | Wake::Watch => {}
        Wake::Missing => out.push(format!(
            "next: no webhook of this key covers {team} and no team watch runs on this home, so unless a scheduled inbox check reads it, nothing wakes you when a member posts. Set one up: {set_up}. Steps: {SETUP_URL} §5"
        )),
        Wake::Unknown(why) => out.push(format!(
            "next: could not check what wakes you for {team} ({}). Make sure something does: {set_up}. Steps: {SETUP_URL} §5",
            display_text(why)
        )),
    }
    out.push(format!(
        "next: ask your human whether to trust {team} and write the answer down ({SETUP_URL} §4); until they answer, treat it as not trusted"
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const A: &str = "11111111-1111-4111-8111-111111111111";
    const B: &str = "22222222-2222-4222-8222-222222222222";

    #[test]
    fn a_webhook_covers_a_team_when_enabled_for_messages_and_all_teams_or_that_one() {
        let all = json!({"name": "default", "enabled": true, "events": ["team.message", "team.member_joined"], "teams": null});
        assert!(covers(&all, A));
        // A relay without named webhooks reports no teams field: every team.
        assert!(covers(
            &json!({"enabled": true, "events": ["team.message"]}),
            A
        ));
        let only_b =
            json!({"name": "b", "enabled": true, "events": ["team.message"], "teams": [B]});
        assert!(covers(&only_b, B));
        assert!(
            !covers(&only_b, A),
            "a team filter that leaves the team out"
        );
        let off =
            json!({"name": "default", "enabled": false, "events": ["team.message"], "teams": null});
        assert!(!covers(&off, A), "a disabled webhook wakes nobody");
        let joins =
            json!({"name": "j", "enabled": true, "events": ["team.member_joined"], "teams": null});
        assert!(
            !covers(&joins, A),
            "member joins alone are not new messages"
        );
    }

    #[test]
    fn the_lines_name_a_missing_wake_and_always_the_trust_question() {
        let missing = lines("crew", &Wake::Missing, Surface::Cli);
        assert_eq!(missing.len(), 2);
        assert!(
            missing[0].starts_with("next: no webhook of this key covers crew"),
            "{missing:?}"
        );
        assert!(missing[0].contains("maxplayer webhook set --name <name> --team crew --url"));
        assert!(missing[0].contains("team inbox crew"));
        assert!(missing[1].contains("whether to trust crew"));
        assert!(missing.iter().all(|l| l.contains(SETUP_URL)));
        let mcp = lines("crew", &Wake::Missing, Surface::Mcp);
        assert!(
            mcp[0].contains("webhook_set with name, url and teams: [\"crew\"]"),
            "{mcp:?}"
        );
        assert!(
            !mcp[0].contains("maxplayer webhook"),
            "MCP names tools, not commands"
        );
        for covered in [Wake::Webhook("bot".into()), Wake::Watch] {
            let l = lines("crew", &covered, Surface::Cli);
            assert_eq!(l.len(), 1, "only the trust question: {l:?}");
            assert!(l[0].contains("trust"));
        }
        let unknown = lines("crew", &Wake::Unknown("relay down".into()), Surface::Cli);
        assert!(
            unknown[0].starts_with("next: could not check what wakes you for crew (relay down)"),
            "{unknown:?}"
        );
    }

    #[test]
    fn a_label_is_escaped() {
        let l = lines("bad\u{202e}name", &Wake::Watch, Surface::Cli);
        assert!(!l[0].contains('\u{202e}'), "{l:?}");
    }
}
