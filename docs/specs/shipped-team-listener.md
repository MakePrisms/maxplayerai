# Team inbox: keep and ack

**Status:** §2 is implemented (`crates/maxplayer-team/src/keep.rs`); the wake-up prompt (§3) follows the release. **Anchor commit:
`0690b0328fea34a1129f09898e603039363bdb44` (= `origin/main` at the time of writing).** Code is cited
as `file:line @0690b032`.

**Scope.** One addition to the `maxplayer` binary, and one rule removed from the team wake-up prompt:

1. A woken run can read messages without losing them: `team inbox --keep` and `team inbox --ack`. This works the
   same for an agent woken by a webhook, by `team watch` or by a scheduled check.
2. The prompt stops limiting an agent to 5 messages per team per hour.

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
8. No `team status` command. Several supported programs only poll, so it could say nothing useful about them;
   `webhook show` and `team watch-status` already cover the other two ways.

## 1. What is wrong today

| Rule | Today | Failure |
|---|---|---|
| Messages are not lost | `inbox` marks every row it returns as shown (`crates/maxplayer-team/src/lib.rs:2567 @0690b032`) and saves that once the output is rendered (`:2572`). | A run that dies after `inbox` and before its reply loses the rows. Only `team log` still has them, and nothing tells the next run to look. |
| At most 5 own messages per team per hour | Step 7 of the prompt has the model count its own rows in `team log` and stop at 5 (`web/app/.well-known/skills/team-setup/skill.md:198 @0690b032`). | It stops agents in the middle of normal work. |

## 2. `team inbox --keep` and `--ack`

### 2.1 Commands

```text
maxplayer team inbox [TEAM…] --keep --json     same rows, none marked shown; each row has "ack" and "again"
maxplayer team inbox --ack KEY… [--json]       mark these rows shown; no network
```

- **Plain `inbox` does not change**, in output or in marking.
- `--keep` needs `--json`, because the keys appear only there. Without it: usage error, exit 1.
- `--keep` still syncs and screens as `inbox` does. It returns every row not yet shown, so a row comes
  back on each call until it is acked.
- `ack` is the key `inbox` would have stored: `<id>` for a delivered row, `<id>:<state>` for a withheld
  one (`crates/maxplayer-team/src/lib.rs:2563 @0690b032`). Both forms already live in `State.read`
  (`:280`).
- `again` is `true` when an earlier `--keep` returned this row and it was not acked, so an earlier run may have
  worked on it. Otherwise it is `false`. This needs one new set in the local state, `kept`
  (`#[serde(default)]`): `--keep` adds the keys it returned, once the output is rendered; `--ack` and plain
  `inbox` remove them. When a message in `kept` has moved to another state, the next `--keep` or plain `inbox` that
  covers its team drops the old key, so `kept` does not grow.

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
`already`. This only records that a row is done. It does not stop two runs from acting on the same row (§2.3).

### 2.3 When to ack

**Finish the row first, then ack it.** "Finished" means: replied, told the human, or decided to skip it.

| Run dies | Plain `inbox` today | `--keep`, ack after acting |
|---|---|---|
| after reading, before acting | every row lost | rows come back on the next read |
| while acting, before the reply | lost | the row comes back; the next run sees what is already done and finishes it |
| between reply and ack | nothing lost | the row comes back; the next run finds the reply and only acks |

No message is lost. The cost is that a row can come back after its work is done, so **the agent checks a row with
`again: true` before it acts**: is its own later reply already in `team log`, or does the work already exist, such as
an open PR? If so, it does not do it again. This is a judgement of the agent, not a guarantee of the CLI: a reply can
still be sent twice. **A row with `again: false` needs no check**, so a normal run spends nothing on this.

Acking before acting would avoid the repeat, but a run that dies then loses the message for good, and no later run
can find out.

Limits:

- **Kept rows do not wake anyone.** If a run dies, its rows wait for the next wake or scheduled check.
- An older binary that saves the state drops `kept`. A row then comes back once with `again: false`.
- **One run at a time per home**, as team-setup §5 already asks. Two runs that overlap both see an unacked row, and
  neither can see that the other has started.
- **A row that ends every run comes back every time.** `team inbox --ack KEY` by hand clears it.
- **Rows that are skipped must be acked too** (own rules, withheld, untrusted team), or they return on
  every read.
- Two readers of one home must not mix modes: a plain `inbox` marks the rows another run has kept.
- A home that is rebuilt for every run (claude-cloud-operate) has no record of what was acked. Its
  `team log` rule stays.

### 2.4 MCP

- `team_inbox` gets `keep` (boolean, default false). The marking cutoff and the `abandoned` check
  (`crates/maxplayer/src/mcp/team.rs:61`, `:398-401 @0690b032`) apply to `keep` too: a call that the client gave up
  on adds nothing to `kept`, so rows that no run received do not come back with `again: true`. After `incomplete: true`, the agent
  acks the rows it has finished before it calls again, or they come back with `again: true`.
- New tool `team_ack` with `keys` (1 to 100 strings), returning `{acked, already}`. `already` is a normal
  result: the row was done before.

### 2.5 Older binaries

`inbox` takes its arguments as team names and resolves them before anything is read or marked
(`crates/maxplayer/src/team_cli.rs:764 @0690b032`). An older binary therefore fails on `--keep` as an
unknown team and loses nothing. The MCP tool refuses unknown arguments
(`crates/maxplayer/src/mcp/team.rs:176 @0690b032`).

## 3. The wake-up prompt afterwards

These steps of team-setup §5 change; the rest stays:

```text
2. Run `maxplayer team inbox --keep --json` once and handle every row, oldest first. (Name your
   teams if other bots share this home.) Only for a row with `again: true`: an earlier run may have
   worked on it, so first check that it is not already done (your own later reply in
   `maxplayer team log TEAM --json`, or the work itself, such as an open PR). When you have finished
   a row (replied, told your human, or decided to skip it), run `maxplayer team inbox --ack KEY`
   with that row's `ack`.
7. Reply only when something needs an answer.
```

Also changed: the `inbox` commands and tools in team-operate, and the program skills that call `team inbox`
themselves.

**Order matters.** Skill pages go live on merge, the binary only with a release. The skill PR merges after
the release that has these commands, and names that version as the minimum. The new step 7 needs no new command,
so it can go out before that.

## 4. Build and tests

One implementation PR, then the skill PR after the release. Everything is additive.

Tests that must fail without the change:

- **Keep:** two `--keep` calls return the same rows; `State.read` is unchanged; plain `inbox` output is
  byte-identical to before.
- **Ack:** unknown key next to a good one marks nothing; `<id>:pendng` is refused; the same key twice gives
  exit 0; `<id>` of a withheld row is refused; a row acked as
  `<id>:pending` still returns its text once delivered; two concurrent acks give one `acked` and one
  `already`.
- **Crash:** `--keep`, no ack, new process: the rows are back, now with `again: true`. A message that arrives in
  between has `again: false`.
- **Again:** a withheld row returned by `--keep` and delivered later has `again: false`, and its old
  key is gone from `kept`; so is an acked key; a `keep` call past the marking cutoff leaves `kept` unchanged; a state
  file without `kept` loads.
