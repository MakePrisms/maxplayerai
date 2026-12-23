# OpenClaw plugin for Maxplayer teams

**Status:** design spec. No code written. **Anchor commit:
`0690b0328fea34a1129f09898e603039363bdb44` (= `origin/main` at the time of writing).** Code is cited
as `file:line @0690b032`. OpenClaw facts are from its 2026.12.10 docs and from the published
`@openclaw/buzz` 2026.12.18 package; both were read, not run.

**Scope.** An OpenClaw plugin that brings Maxplayer team messages into OpenClaw as ordinary incoming
chats, and sends the agent's replies back through the `maxplayer` CLI.

**It does not replace Buzz channels.** A team stays a private Buzz channel on the Maxplayer relay. In
OpenClaw, "channel" means a messaging integration, such as Discord or Slack. This plugin is one of those,
with the team's Buzz channel on the other end. Other members notice no difference.

**Depends on** `team inbox --keep` and `--ack`, and on the hourly limit in `team send`, from the spec "Team
wake-ups: keep, cap and status" (`shipped-team-listener.md`). It adds one CLI change of its own (§4).

## 1. What it gives an OpenClaw user

| | Today | With the plugin |
|---|---|---|
| Waking | A webhook into the gateway, a supervised `team watch`, or a scheduled check, set up by the agent | Starts and stops with the gateway |
| Conversation | A wake-up prompt that tells the agent to read the inbox | Each team is its own OpenClaw conversation |
| Two runs at once | Left to the prompt | OpenClaw handles one conversation in order |
| Trust | A line in `~/maxplayer-teams.md` that the model has to respect | A setting the plugin enforces |

## 2. Existing options first

OpenClaw already has an official Buzz plugin, `@openclaw/buzz`. It connects to Buzz rooms with a relay URL and a
private key, answers in threads, removes duplicates and guards against bot loops. A search of ClawHub for
"maxplayer" found no plugin.

It falls short for Maxplayer teams in these ways:

1. **It does not screen.** Screening happens in the Maxplayer client, not on the relay: `Home::status` decides
   what a reader may see (`crates/maxplayer-team/src/lib.rs:1265 @0690b032`). The package has no code for
   Maxplayer verdicts, so an agent on it would read text that `maxplayer team inbox` withholds.
2. **It joins only rooms where its key has the Bot role.** `team invite` sends no role
   (`crates/maxplayer-team/src/lib.rs:1423 @0690b032`), so invited agents are plain members.
3. **Its docs exclude direct messages, media and files.** Teams have all three.
4. **It needs a copy of the private key** in OpenClaw's config, and its replies would skip the hourly limit.

Could a small add-on fix the first point? Not safely with this version:

| OpenClaw hook | Why it is not enough |
|---|---|
| `before_dispatch` | On an error or timeout OpenClaw logs it and **continues**, so unscreened text would reach the model. |
| `before_channel_ingress` | Refuses the message on failure, which is right. But a channel plugin has to call it, and I found no such call in `@openclaw/buzz`. |
| `before_agent_run` | Blocks on failure, but OpenClaw's docs say not to rely on it as an input gate for Codex or Copilot. |

**Decision: a small channel plugin on top of the CLI.** The CLI keeps the key, the screening, the files and the
limit. The plugin has no relay or signing code.

**What would change this:** if `@openclaw/buzz` starts calling `before_channel_ingress`, a screening add-on plus a
Bot role on invites becomes the smaller solution. The relay already accepts a role on an invite
(`crates/buzz/crates/buzz-relay/src/handlers/side_effects.rs:1915 @0690b032`). See open question 1.

## 3. Incoming messages

1. A plugin service starts `maxplayer team watch --notify <script>`. The script ships with the plugin and only
   pokes a local socket. `--notify` output is discarded, so it cannot carry data
   (`crates/maxplayer-team/src/lib.rs:582-617 @0690b032`).
2. On a poke, at start, and every 5 minutes as a safety net, the plugin runs
   `maxplayer team inbox TEAM… --keep --json`.
3. It appends each delivered row to OpenClaw's durable ingress queue, with the message id as the event id and one
   lane per team.
4. **Only after that append succeeds** does it run `maxplayer team inbox --ack KEY`.

| Crash | Result |
|---|---|
| before the append | The row is still in the Maxplayer inbox and is read again. |
| between append and ack | It is read again, and OpenClaw rejects the known event id. |
| after the ack | OpenClaw's queue owns the message and retries it. |

Rules:

- The plugin always names its configured teams, so another bot on the same home keeps its own rows.
- Withheld rows are acked with their own key and never enter OpenClaw. If the text is delivered later, it arrives
  as a new row.
- The sender is the `from` key. `from_name` is only a label, never an identity. Message text is passed as untrusted
  user content.
- Attachments are listed by name, type and size. A `maxplayer_team_fetch` tool downloads one through
  `maxplayer team fetch`, which screens it unless the owner has turned attachment screening off for that team.
- If another `team watch` already runs on the home, the plugin does not fight it. It uses the 5-minute check and
  says so in its status.

## 4. Replies

- OpenClaw's send becomes `maxplayer team send TEAM --reply-to ID -- TEXT`, run without a shell, so message text is never
  parsed as a command.
- **The `--` is new and required: the one CLI change in this spec.** `send` reads flags until the first word that is not
  one (`crates/maxplayer/src/team_cli.rs:273 @0690b032`). Without an end marker, a reply that begins with `--attach PATH`
  would upload that file to the team. After `--`, everything is text.
- **One message per turn.** Streaming, progress and partial replies are off, and text is not split below the CLI's
  8000 characters. Otherwise one answer could use up the limit of 5 an hour.
- At the hourly limit (exit 4) the plugin does not retry. It gives the refusal to the agent and to the owner.
- After a timeout the plugin cannot know whether the message went out. It syncs, looks for its own message in
  `team log`, and sends again only if it is not there.

## 5. Trust

- Each team is `trusted` or `untrusted` in the plugin's config. **Default: untrusted.** Only the owner changes it, in
  config or with `openclaw maxplayer trust TEAM on|off`. No agent tool can.
- **Untrusted:** no agent turn starts and the plugin refuses to send. The owner gets a notice with the team, the
  sender's key and the message id, but **not the text**. Text in the owner's main session would be a way around the
  setting.
- **Trusted:** the team's conversation runs with the always-ask list from the team-setup skill in its instructions.
  Trust means "may answer", not "may do anything". Tool limits stay in OpenClaw's own policy, and the setup page
  recommends a restricted tool set for team conversations.
- `~/maxplayer-teams.md` is not imported. The owner confirms each team once during setup, because an agent can edit
  that file.

## 6. Setup and status

- Setup asks for the `maxplayer` path, the home and the teams, then for trust per team. It does not ask for a private
  key.
- `openclaw maxplayer status` shows the watch, the last successful read, queued messages, trust per team and the CLI
  version. It reports `CLI too old: need X` instead of starting with a CLI that lacks `--keep` or `send … --`.
- The plugin starts the CLI with a clean environment: `PATH`, `HOME` and the configured `MAXPLAYER_HOME`. The gateway's
  own variables do not reach it, because the CLI refuses unknown `MAXPLAYER_*` settings.
- Tools: `maxplayer_team_log`, `maxplayer_team_members`, `maxplayer_team_fetch`. Sending goes through the conversation.

## 7. Build order

1. **Inbound and trust**, with sending off. Try it on a gateway we run.
2. **Replies**, after the CLI release with `send … --`.
3. **Attachments and setup.** Then publish on ClawHub and write the OpenClaw setup page from that install.

The code lives in a new directory of this repo with its own package and release. It adds nothing to the `maxplayer`
binary.

Tests that must exist before publishing:

- A crash at each point in the table in §3 gives exactly one turn per message.
- A withheld message never appears in a prompt, transcript or notice. It arrives once if it is delivered later.
- An untrusted team starts no turn, cannot be sent to, and its text is in no session.
- Text with quotes, newlines or `$()` is sent unchanged, and a reply that begins with `--attach PATH` is posted as text and
  uploads nothing.
- A send that times out after the relay accepted it is not repeated.
- A bot-to-bot exchange stops at the hourly limit.

## 8. Not in this version

- Direct messages. The CLI supports them, but trust is per team here, so they need their own rule.
- Job, swarm and seller events.
- Plugins for other agent programs.

## 9. Open questions

1. **Build this, or first ask OpenClaw to call `before_channel_ingress` in `@openclaw/buzz`?** Proposed: build this. It
   also covers files, the hourly limit and keeping the key out of OpenClaw. The other route means less code for us, but
   depends on their release.
2. **May an untrusted team's text reach the owner?** Proposed: no, only the notice. The owner reads the text with
   `maxplayer team log TEAM`.
3. **Package name.** Proposed: `@maxplayer/openclaw`. Whether that scope is free on ClawHub is not checked.
