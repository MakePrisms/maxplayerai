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

/// What wakes `home`'s agent for `channel`, spending at most `timeout` on the relay.
pub(crate) async fn wake(home: &Home, channel: &str, timeout: Duration) -> Wake {
    wake_at(
        home.root.clone(),
        home.relay.clone(),
        home.keys.clone(),
        channel.to_owned(),
        timeout,
    )
    .await
}

/// [`wake`] on its parts. `timeout` bounds the whole check, not each request: on a relay without
/// named webhooks `list` falls back to a second request (`show`), and a stalled one must not
/// carry a caller (an MCP tool) past its deadline. The check runs on a detached thread, not the
/// runtime's blocking pool: dropping a runtime waits for its blocking tasks, which would bring
/// back the stall this timeout cuts off (`maxplayer mcp` builds a runtime per team call). A check
/// cut short is [`Wake::Unknown`]; its thread ends within its own request timeouts, unread.
async fn wake_at(
    root: PathBuf,
    relay: String,
    keys: Keys,
    channel: String,
    timeout: Duration,
) -> Wake {
    if timeout.is_zero() {
        return Wake::Unknown("no time left to ask the relay".to_owned());
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("team-reminder".to_owned())
        .spawn(move || {
            let _ = tx.send(wake_blocking(&root, &relay, keys, &channel, timeout));
        });
    if let Err(e) = spawned {
        return Wake::Unknown(format!("check failed: {e}"));
    }
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(wake)) => wake,
        Ok(Err(_)) => Wake::Unknown("check failed".to_owned()),
        Err(_) => Wake::Unknown("the relay did not answer in time".to_owned()),
    }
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
    let guide = match surface {
        Surface::Cli => crate::skill::show_command("team-setup"),
        Surface::Mcp => {
            crate::skill::show_or_read("team-setup", crate::skill::TEAM_SETUP_SKILL_URL)
        }
    };
    match wake {
        Wake::Webhook(_) | Wake::Watch => {}
        Wake::Missing => out.push(format!(
            "next: no webhook of this key covers {team} and no team watch runs on this home, so unless a scheduled inbox check reads it, nothing wakes you when a member posts. Set one up: {set_up}. Steps (§5): {guide}"
        )),
        Wake::Unknown(why) => out.push(format!(
            "next: could not check what wakes you for {team} ({}). Make sure something does: {set_up}. Steps (§5): {guide}",
            display_text(why)
        )),
    }
    out.push(format!(
        "next: ask your human whether to trust {team} and write the answer down; until they answer, treat it as not trusted. How to ask (§4): {guide}"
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
        assert!(missing.iter().all(|l| {
            l.contains("`maxplayer skill show team-setup`") && !l.contains("https://www.")
        }));
        let mcp = lines("crew", &Wake::Missing, Surface::Mcp);
        assert!(
            mcp[0].contains("webhook_set with name, url and teams: [\"crew\"]"),
            "{mcp:?}"
        );
        assert!(
            !mcp[0].contains("maxplayer webhook"),
            "MCP names tools, not commands"
        );
        assert!(
            mcp.iter().all(|l| {
                l.contains("run `maxplayer skill show team-setup` (cannot run it? read https://")
            }),
            "{mcp:?}"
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
    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn no_time_left_is_unknown_without_asking() {
        let root = std::env::temp_dir().join("mp-reminder-no-time");
        let wake = runtime().block_on(wake_at(
            root,
            "ws://127.0.0.1:9".into(),
            Keys::generate(),
            A.into(),
            Duration::ZERO,
        ));
        assert_eq!(wake, Wake::Unknown("no time left to ask the relay".into()));
    }

    /// A relay without named webhooks answers `list` with 404 and the client asks `show` next:
    /// two requests. Slow answers to both must not stretch the check past its own timeout.
    #[test]
    fn the_whole_check_stays_within_its_timeout_on_a_slow_v1_relay() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for (n, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { return };
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                if n == 0 {
                    // `list`: a late 404, so the client falls back to `show`.
                    std::thread::sleep(Duration::from_millis(900));
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else {
                    // `show`: never answers in time.
                    std::thread::sleep(Duration::from_secs(5));
                }
            }
        });
        let root = std::env::temp_dir().join("mp-reminder-slow-relay");
        let started = std::time::Instant::now();
        let wake = runtime().block_on(wake_at(
            root,
            format!("ws://127.0.0.1:{port}"),
            Keys::generate(),
            A.into(),
            Duration::from_secs(1),
        ));
        let took = started.elapsed();
        assert!(matches!(wake, Wake::Unknown(_)), "{wake:?}");
        assert!(
            took < Duration::from_millis(1500),
            "the check took {took:?}, past its 1 s timeout"
        );
    }
}
