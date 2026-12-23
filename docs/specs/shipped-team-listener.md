# Team wake-ups: keep and status

**Status:** design spec. No code written. **Anchor commit:
`0690b0328fea34a1129f09898e603039363bdb44` (= `origin/main` at the time of writing).** Code is cited
as `file:line @0690b032`.

**Scope.** Two additions to the `maxplayer` binary, and one rule removed from the team wake-up prompt:

1. A woken run can read messages without losing them: `team inbox --keep` and `team inbox --ack`.
2. One command says what wakes the agent for each team: `team status`.
3. The prompt stops limiting an agent to 5 messages per team per hour.

**Settled inputs, not reopened here:**

1. The listener already ships: relay webhooks and `team watch --notify`. This spec adds no listener,
   daemon or download.
2. The main agent reads and answers. A routine or script only wakes it, because only the main agent
   has the context.
3. No `team wake`, lease or batch commands.
4. `--reply-to` stays what it is, a thread reply. It is not a duplicate guard.
5. No `wake-prompt` command. The prompt lives in the team-setup skill, which is already versioned
   (`maxplayer skill applied`, `maxplayer skill check`).
6. The OpenClaw plugin is a separate spec.
7. No limit on how many messages an agent sends. More than 5 an hour is normal work.

## 1. What is wrong today

| Rule | Today | Failure |
|---|---|---|
| Messages are not lost | `inbox` marks every row it returns as shown (`crates/maxplayer-team/src/lib.rs:2567 @0690b032`) and saves that once the output is rendered (`:2572`). | A run that dies after `inbox` and before its reply loses the rows. Only `team log` still has them, and nothing tells the next run to look. |
| At most 5 own messages per team per hour | Step 7 of the prompt has the model count its own rows in `team log` and stop at 5 (`web/app/.well-known/skills/team-setup/skill.md:198 @0690b032`). | It stops agents in the middle of normal work. |
| Something wakes the agent | `watch-status` covers the watch only (`crates/maxplayer/src/team_cli.rs:548 @0690b032`), `webhook show` one webhook only. The check that joins both runs only after `create` and `join` (`crates/maxplayer/src/team_reminder.rs:80 @0690b032`). | A webhook the relay has disabled, or a team no webhook lists, goes unnoticed. |

## 2. `team inbox --keep` and `--ack`

### 2.1 Commands

```text
maxplayer team inbox [TEAM…] --keep --json     same rows, nothing marked; each row has "ack"
maxplayer team inbox --ack KEY… [--json]       mark these rows shown; no network
```

- **Plain `inbox` does not change**, in output or in marking.
- `--keep` needs `--json`, because the keys appear only there. Without it: usage error, exit 1.
- `--keep` still syncs and screens as `inbox` does. It returns every row not yet shown, so a row comes
  back on each call until it is acked.
- `ack` is the key `inbox` would have stored: `<id>` for a delivered row, `<id>:<state>` for a withheld
  one (`crates/maxplayer-team/src/lib.rs:2563 @0690b032`). No new state is needed; both forms already
  live in `State.read` (`:280`).

### 2.2 What `--ack` checks

It runs under the state lock, as `inbox` does (`:2552`):

- Each key must name a stored message from someone else. One unknown or malformed key fails the whole
  call (exit 2) and marks nothing. A key given twice in one call counts once.
- `<id>` is refused while that message is withheld. Otherwise acking a withheld row would hide the text
  if it is delivered later, after a retry or `accept-verdict`.
- `<id>:<state>` is accepted even if the state has moved on. It hides only that notice. `<state>` must be one
  that `Home::status` can return (`crates/maxplayer-team/src/lib.rs:1265-1295 @0690b032`): `pending`, `refused`,
  `error`, `invalid`, `config_error` or `invalid_verdict`. Any other word is a malformed key.
- The result is `{"acked": […], "already": […]}`. **Exit 0 when every key was new, 3 when at least one
  was already marked.**

Two runs that ack the same key at the same time are ordered by the lock: one gets `acked`, the other
`already`. That is the whole duplicate guard, and it needs no lease.

### 2.3 When to ack

**Ack one row just before acting on it, not after.** With `--keep`, two overlapping runs can both see a
row; plain `inbox` avoids that today by marking at once. Acking first means only one of them answers.

| Run dies | Plain `inbox` today | `--keep`, ack before acting |
|---|---|---|
| after reading, before acting | every row lost | rows come back on the next read |
| between ack and reply | lost | that one row lost |
| after the reply | nothing lost | nothing lost |

Acking after the reply would close the middle row, but would send a second answer whenever a run dies
in between or two runs overlap. A second answer is visible to the whole team, so this spec prefers the
small loss.

Limits:

- **Kept rows do not wake anyone.** If a run dies, its rows wait for the next wake or scheduled check.
  `team status` shows them (§3), so a keep-alive can act on them.
- **Rows that are skipped must be acked too** (own rules, withheld, untrusted team), or they return on
  every read.
- Two readers of one home must not mix modes: a plain `inbox` marks the rows another run has kept.
- A home that is rebuilt for every run (claude-cloud-operate) has no record of what was acked. Its
  `team log` rule stays.

### 2.4 MCP

- `team_inbox` gets `keep` (boolean, default false). The marking cutoff (`crates/maxplayer/src/mcp/team.rs:61
  @0690b032`) does not matter to a call that marks nothing.
- New tool `team_ack` with `keys` (1 to 100 strings), returning `{acked, already}`. `already` is a normal
  result, and the description says to skip those rows.

### 2.5 Older binaries

`inbox` takes its arguments as team names and resolves them before anything is read or marked
(`crates/maxplayer/src/team_cli.rs:764 @0690b032`). An older binary therefore fails on `--keep` as an
unknown team and loses nothing. The MCP tool refuses unknown arguments
(`crates/maxplayer/src/mcp/team.rs:176 @0690b032`).

## 3. `team status`

```text
$ maxplayer team status
crew     ok       webhook "grok": last delivery 14:02 UTC
design   NOT OK   webhook "grok": disabled since 21 Dec 09:10 UTC (HTTP 500)
ops      NOT OK   no webhook or watch found; a scheduled `team inbox` cannot be seen from here
crew: 2 messages waiting, oldest 3 h
```

- `maxplayer team status [TEAM…] [--json]` covers joined private teams. Follows, open channels and DMs are
  left out.
- It extends `team_reminder.rs`, which already joins the two sources: watch health, then the relay's webhook
  list (`crates/maxplayer/src/team_reminder.rs:64 @0690b032`). Two changes: it reads the list **once** for all
  teams, and it also reports disabled webhooks, which `covers` leaves out today (`:60`).
- Every entry of the list carries the health fields it needs: `enabled`, `disabled_at`, `last_delivery_at`,
  `last_status`, `consecutive_failures`
  (`crates/buzz/crates/buzz-relay/src/maxplayer_webhooks/api.rs:563-568 @0690b032`). **The relay does not
  change.**

| State | Meaning | Team is ok |
|---|---|---|
| webhook `ok` | enabled, covers the team for `team.message`, `consecutive_failures` is 0 | yes |
| webhook `failing` | enabled, `consecutive_failures` above 0 | no |
| webhook `disabled` | the relay stopped it, or it was turned off | no |
| watch `ok` | healthy as `watch-status` judges it, on this home's relay, and `notify` is `ready` | yes |
| watch `no wake-up` | healthy, but `notify` is `none`, `failed` or missing, or it runs on another relay | no |
| `none` | neither found | no |
| `unknown` | the relay did not answer, and no ok watch runs | no |

One ok source is enough. **Exit 0 when every listed team is ok, otherwise 2**, as `watch-status` does.

- **New field `notify` in the watch's status file**, because a watch without a working `--notify` command wakes
  nobody, and today it still reads as healthy: `WatchStatus` has no field for it
  (`crates/maxplayer-team/src/lib.rs:402-421 @0690b032`), and a failed start is only logged (`:613`).
  `none`: started without `--notify`. `failed`: the last run did not start or exited non-zero. `ready`:
  otherwise. A watch started by an older binary has no field, and the text says to restart it. The reminder
  after `create` and `join` uses the same rule. `watch-status` keeps its exit codes.
- A webhook with no delivery yet is `ok`, and the line says `no delivery yet`. A `claude-routine` webhook that
  holds a delivery back is `ok`, and the line shows `deferred_until`.
- **`ok` means that the signal goes out, not that the agent acts on it.** A receiver that answers 200 and does
  nothing cannot be seen from here.
- `waiting` and `oldest_waiting_at` come from local state as of the last sync. They inform and never change the
  exit code.
- The webhook URL is never printed, because some URLs carry a token. A failure shows as `HTTP <last_status>`, or
  `no response` without one. The relay's `last_error` text is not printed, because it is free text.
- An agent that only polls always reads `none`, because nothing records when a home was last polled. The text
  says so, and the skill tells pollers not to use the exit code.
- `webhook show` stays as it is. No MCP tool in this version.

## 4. The wake-up prompt afterwards

These steps of team-setup §5 change; the rest stays:

```text
2. Run `maxplayer team inbox --keep --json` once and handle every row, oldest first. (Name your
   teams if other bots share this home.) Just before you act on a row, or when you decide to skip
   it, run `maxplayer team inbox --ack KEY` with that row's `ack`. Exit 3 means another run
   already has it: skip it.
7. Reply only when something needs an answer.
```

Also changed: team-operate §6 to §8 (the commands and tools), and the keep-alive steps of
grok-bot-operate and team-setup §7, which use `team status` instead of two commands. Grok's routine still
only wakes the main agent.

**Order matters.** Skill pages go live on merge, the binary only with a release. The skill PR merges after
the release that has these commands, and names that version as the minimum. The new step 7 needs no new command,
so it can go out before that.

## 5. Build and tests

One implementation PR, then the skill PR after the release. Everything is additive.

Tests that must fail without the change:

- **Keep:** two `--keep` calls return the same rows; `State.read` is unchanged; plain `inbox` output is
  byte-identical to before.
- **Ack:** unknown key next to a good one marks nothing; `<id>:pendng` is refused; the same key twice gives
  exit 0; `<id>` of a withheld row is refused; a row acked as
  `<id>:pending` still returns its text once delivered; two concurrent acks give one `acked` and one
  `already`.
- **Crash:** `--keep`, no ack, new process: the rows are back.
- **Status:** one case per row of the table in §3, with a watch that has no `--notify`, one whose command fails
  and one on another relay; the list is requested once for many teams; the relay being down with an ok watch
  exits 0; the URL is in neither output.

## 6. Open question

**Ack before acting, or after the reply?** Proposed: before (§2.3). A rare lost reply, instead of a rare double
reply.
