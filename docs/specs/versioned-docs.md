# Versioned docs: the CLI carries its own pages, the website shows the latest stable release

**Status:** Parts A (#1758) and B (#1763) are merged. Part C is implemented (`mcp/skill_show.rs`). **Anchor commit: `b3a5588277d21fe6e87e6fc7e31fdc77406f9f35`
(= `origin/main` at the time of writing).** Line numbers were derived by grep at that commit and are
written `file:line @b3a5588`.

**Scope.** The 18 skill pages under `web/app/.well-known/skills/`, how an agent reads the ones that
match its binary, and which ones the website serves.

## 0. The problem and the settled inputs

The website deploys from `main`, so a page goes live when its PR merges. The code it describes goes
live at the next stable release. Between the two, agents read about commands they do not have. This
is the case today: the live `/skill.md` describes `maxplayer update`, which the latest stable
release, 0.8.6, does not contain. The only way to avoid it now is to hold a docs PR open until the
release.

Settled, not reopened here:

1. **The CLI prints the pages of its own version.** Help and MCP text point at that command.
   Updating maxplayer updates the docs.
2. **The website serves the pages of the latest stable release**, not of `main`.
3. **Docs ship like code.** A docs PR merges with its code. An urgent docs fix needs a small stable
   release, as an urgent code fix does. There is no separate fast path.
4. **Keep it simple.** No per-version URLs and no version picker on the website.

## 1. Overview

| | Today | After |
|---|---|---|
| Source of the pages | `web/app/.well-known/skills/` on `main` | the same |
| Website serves | the source on `main` | `web/app/stable-docs/`, a copy of the latest stable release's pages |
| An installed agent reads | the website | `maxplayer skill show <name>` |
| `skill check`, `doctor`, `account status` compare with | the website's index, over the network | the index inside the binary |

Authors keep editing the same files. Parts A and B do not depend on each other; part C needs B:

- **Part A, website (§2).** Takes effect when it merges. From then on a docs PR no longer has to wait
  for a release.
- **Part B, CLI (§3).** Takes effect in the first release that contains it.
- **Part C, MCP (§3.6).** One MCP tool returns the same pages, for agents without a shell. It ships in
  the same release as part B.

## 2. Part A: the website serves the latest stable release

### 2.1 The copy

New folder `web/app/stable-docs/`:

- `VERSION`: one line, for example `0.8.6`.
- `skills/`: `index.json` and `<dir>/skill.md`, byte-identical to `web/app/.well-known/skills/` at tag
  `v<VERSION>`.

`web/app/scripts/build.mjs` reads that folder instead of `.well-known` in its three places: the copy
into `dist/.well-known` (`web/app/scripts/build.mjs:111 @b3a5588`), the index behind the discovery
digests (`web/app/scripts/build.mjs:118 @b3a5588`) and the `/skill.md` alias
(`web/app/scripts/build.mjs:142 @b3a5588`). All public URLs stay the same. `vercel.json` and the
Vercel project do not change.

**Why a copy in the repo.** The alternative is to fetch the stable tag during the site build. That
adds a network call to every deploy, and the site would still not change after a release until
something else triggered a deploy. A copy needs neither, and the release PR shows exactly which text
goes live. The cost is about 0.4 MB of duplicate text that a search will also find, so an edit can land
in the wrong folder (§2.3, accepted limit).

### 2.2 The release step

New script `web/app/scripts/stable-docs.mjs`, Node builtins only:

| Command | Does |
|---|---|
| `node scripts/stable-docs.mjs` | Copies the source pages and writes `VERSION` from `Cargo.toml`. Refuses a release-candidate version. |
| `node scripts/stable-docs.mjs --from v0.8.7` | The same, from a tag. Used for the first copy, and for a stable release not cut from `main`. |
| `node scripts/stable-docs.mjs --check` | Compares the copy with the source pages of the same commit (§2.3). |

`RELEASE.md` already has the rule this follows: a release-candidate bump leaves `web/app` alone, a
stable bump moves its pins (`RELEASE.md:173-177 @b3a5588`). The stable bump gains one step: run the
script after the pins have moved. A release-candidate bump does nothing new.

**Known window.** The site deploys when the bump PR merges, a little before npm has the new version.
If the release then fails, the website is ahead until it is fixed. The version pins behave this way
already, so v1 accepts it.

### 2.3 Checks

1. **Right version.** `VERSION` equals `siteVersion(repo)`, the existing function that computes the
   latest stable version (`web/app/test/site-version.mjs:68 @b3a5588`). A stable bump that forgets
   the copy fails its own PR.
2. **Right bytes** (`--check`, in the release workflow). In the tagged commit, the copy must equal the
   source pages. It compares two folders of one commit, with no network and no tag lookup. It runs in
   the `plan` job on the push of a stable tag, and every job that builds or publishes a release waits
   for `plan` (`.github/workflows/release.yml:57 @b3a5588`). It cannot run on every PR, because between
   releases the source is ahead of the copy.
3. **Links resolve.** Every `/.well-known/skills/<dir>/skill.md` link in `public/` and `src/` exists
   in the copy or is a redirect in `vercel.json`. Without this, a site page could link to a skill
   that has not been released. Measured at the anchor against the `v0.8.6` pages: all resolve.
4. **Stable only.** `stable-docs/` joins the folders scanned for release-candidate mentions
   (`web/app/test/stable-only-site.test.mjs:54 @b3a5588`). The `v0.8.6` pages contain none.

**`main` moves during a release.** A docs PR can merge after the bump branch made its copy, or between
the bump merge and the tag. Check 2 then stops the release before anything is published. To find it
earlier, `RELEASE.md` says to run `--check` on the commit before tagging it. To recover, run the script
in a small PR and tag that merge commit; delete the tag first if it was already pushed.

**Accepted limit.** No check stops a hand edit of the copy between releases. Review must catch it, and
the next stable bump overwrites it. The same is true for a copy made with `--from`: the first copy, and
the copy on `main` after a stable release cut from a release branch. Compare it with the tag by hand in
that PR.

The check that a changed page raises its version stays on the source pages
(`web/app/scripts/check-skill-versions.mjs @b3a5588`). In `build.test.mjs`, the tests of
`dist` compare it with `stable-docs/`; the test that the overview links every page stays on the source,
so a new page is checked in its own PR.

### 2.4 The first copy

Taken with `--from v0.8.6`, or from the newest stable tag when Part A merges. From `v0.8.6`, the live
site changes in two ways:

- The `maxplayer update` text goes away until the release that has the command. This is the goal.
- `team-setup` returns to its 0.8.6 text, which still has the limit of 5 messages per hour in the
  wake-up prompt. `main` removed that limit in `30d9f1a9`. It comes back with the next stable release.

Agents that recorded the newer `team-setup` version get no false message: only a higher index version
counts as newer.

### 2.5 Not covered

`public/llms.txt`, `public/join.md` and the HTML pages still deploy from `main`. They describe how to
install and join, and they rarely name new commands. Rule for authors: do not name an unreleased
command there; add it in the stable bump. See open question 1.

## 3. Part B: the CLI carries its pages

### 3.1 `maxplayer skill show <name>`

- Prints the page to stdout, byte for byte. Needs no home, key, wallet or network, like
  `maxplayer skill` today.
- `<name>` is the folder name (`team-operate`) or the page's `name` (`maxplayer-team-operate`). The
  two differ in more than the prefix for one page: folder `default` is `maxplayer-overview`. So
  `default`, `overview` and `maxplayer-overview` all work.
- A page link pasted as the name (`/.well-known/skills/team-operate/skill.md#anchor`, with or without
  the site address) also works and prints the whole page. This is what an agent has in hand when it
  follows a link. The short address `https://www.maxplayer.ai/skill.md` prints `overview`.
- Prints two lines to stderr, so a redirected file stays clean:

  ```
  maxplayer 0.8.8 docs: team-operate, version 2026-12-18.2, 26 KB. If your tool cuts long output, redirect it to a file and read that.
  Links to /.well-known/skills/<dir>/skill.md in this page: run `maxplayer skill show <dir>`.
  ```

  The size matters: the longest page is 49,897 bytes, and some agent tools cut long command output.
- No name, or an unknown name: usage error (exit 1) that lists the valid names.

`maxplayer skill` with no arguments prints `maxplayer skill show overview` first, then the page names
with their descriptions, then the website address.

### 3.2 Embedding

A table in `crates/maxplayer/src/skill/` with one `include_str!` per page, plus `index.json`. It adds
about 0.4 MB to the binary. A test walks `index.json` and requires every entry to be in the table with
the same bytes, so a new page cannot be forgotten. All builds have it, including
`--no-default-features`.

**The Docker builds break without a change.** `.dockerignore:12 @b3a5588` excludes `web/`, and both
images that compile `maxplayer` use the repo root as context. Today only tests include files from
`web/`, so nothing fails. Re-include `web/app/.well-known` as the last rule in the
file, and correct the comment above `web/`.
The sandbox image is built at release time, not on PRs, so the PR would stay green and the release
would fail. The PR must therefore build both images' builder stages once outside CI, and add a unit test
that this rule is the last one in `.dockerignore`. The Nix build uses the full tree (`flake.nix:48 @b3a5588`).

### 3.3 Text that points at the docs

| Where | Now | After |
|---|---|---|
| `docs_pointer_line` (`crates/maxplayer/src/skill.rs:80 @b3a5588`), used by `--help`, `doctor`, seller first run | website URL, "or run `maxplayer skill`" | ``Docs for agents: run `maxplayer skill show overview` `` |
| MCP handshake, `post_job`, `collect`, swarm tools, error results (`crates/maxplayer/src/mcp.rs:322-383 @b3a5588`) | "read `<URL>`" | "run `maxplayer skill show buyer-operate` (cannot run it? read `<URL>`)" |
| `guides` on the first `post_job` result (`crates/maxplayer/src/mcp.rs:181 @b3a5588`) | two URLs | the two keys keep their URLs; two new keys hold the commands |
| `team_create` tool (`crates/maxplayer/src/mcp/team.rs:93 @b3a5588`) and team reminders on MCP (`crates/maxplayer/src/team_reminder.rs:125 @b3a5588`) | `team-setup` URL | the command, then the URL as fallback |
| The same reminders in the CLI; notes for unrecorded versions (`crates/maxplayer/src/doctor.rs:782 @b3a5588`, `crates/maxplayer/src/skill/versions.rs:485 @b3a5588`) | `team-setup` URL | the command |
| runsc fix text (`crates/maxplayer-core/src/session.rs:1190-1194 @b3a5588`) | website URL and a GitHub link to `main` | the command and the section heading |

**MCP keeps the URL as a fallback until part C replaces it (§3.6).** Some agents have the MCP server but no shell, and a server started
with `npx` may have no `maxplayer` on the PATH. The website is close to right for them. The command
comes first because clients cut long descriptions.

### 3.4 `skill check`, `doctor` and `account status`

They compare the recorded versions with the embedded index.

- **No network call.** The fetch code goes away, and with it the errors for "index unavailable",
  "check is off" and "no network client". The JSON field names stay. The tests in
  `crates/maxplayer/tests/account_cli.rs` that serve a fake index move to the embedded one.
- **The message appears after an update**, which is when the new text applies:
  `maxplayer-team-setup: version 2026-12-23.1 is in this maxplayer (you applied 2026-12-17.1). Run
  maxplayer skill show team-setup, …`
- **`unversioned` goes away.** This state said that the website's index gave no version for a page.
  The build of the embedded index requires one for every page, and a test holds that.
- **`skill applied` uses the page's own name.** `skill applied default VERSION` records
  `maxplayer-overview`, so the later comparison finds the page.
  A record under one of that page's old names (`maxplayer-marketplace`, `maxplayer-default`) counts
  as `maxplayer-overview` too. Without this, the agent would get a notice that it cannot clear.
- **`Unpublished` needs new words.** An agent can copy a page from the website that its older binary
  does not have. "No longer published" would be false. New text: "not in the docs of maxplayer
  `<version>`: the page was removed, or it is newer than this maxplayer". The state value in JSON
  stays `unpublished`.
- **A recorded version higher than the embedded one stays `current`**, as `compare` does today
  (`crates/maxplayer/src/skill/versions.rs:342 @b3a5588`).
- **`MAXPLAYER_SKILL_INDEX_URL` stops having an effect** but stays on the list of accepted variables
  (`crates/maxplayer-core/src/home.rs:2663 @b3a5588`). Removing it there would make every command fail
  for anyone who still sets it.
- `maxplayer update` ends with one more line: run `maxplayer skill check`.

### 3.5 Text in the pages

These edits ship in the pages of the same release:

- Every page, directly below its title: "Is maxplayer installed? Run `maxplayer skill show <dir>`. It
  prints this page for your version. The website has the latest stable version." An agent that arrives
  from a link, a search or an old note then learns about the command on any page, not only on `default`.
  Each page raises its version once for this, so an agent that recorded a page gets one update notice.
- `default`, *Keep what you copy* and *Upgrading* step 5, and the end of `team-setup`: use
  `maxplayer skill show` where they now say to fetch the page again.

**What this does not guarantee.** The first contact is always the website, because nothing is installed
yet. After that, an agent can still open a URL it has saved or follow a link in a page. It then reads
the latest stable docs, which are wrong for it only if its maxplayer is not the latest stable version.

Links between pages stay as they are; §3.1 says how to follow them. Links to other repo files on
GitHub `main` also stay (§6).

### 3.6 Part C: the MCP tool `skill_show`

After part B, an agent that has the MCP server but no shell still reads the website, so an old
maxplayer can send its agent to newer docs. The MCP server is the same binary and already holds the
pages. One tool closes the gap.

**The tool.** `skill_show`, with one optional argument `name`:

- With `name`: the page's text, byte for byte, as plain text content only. A copy in
  `structuredContent` would double a 50 KB page. It accepts what §3.1 accepts,
  including a pasted page link, through the same `pages::find`.
- Without `name`: the list of page names with their descriptions, `overview` first.
- An unknown name: a tool error that lists the valid names. It is returned directly, not through
  `live_tool_error`. That path keeps the error for bug reports, adds the debugging guide, and asks the
  relay about maintenance when the text contains a word such as `relay`.
- It runs inside the MCP process: no daemon, network, wallet or key. Every build lists it, including
  `--no-default-features`.
- It is the first tool in the list, with a short description: these are the docs of the installed
  version; pass a page link from another page as `name`.

**The pointers.** The MCP texts in §3.3 change from the command with a URL to the tool with the command:

> call `skill_show` with name `buyer-operate` (or run `maxplayer skill show buyer-operate`)

- The website URL goes away in these texts, so nothing in MCP sends an agent to docs of another version.
- The command stays for one case. `maxplayer mcp` restarts itself in place after an update, but the
  client keeps the tool list it already has, so the new tool appears only when the client reconnects.
  An agent without a shell cannot use either one until then. This happens once, at the update that
  brings the tool, and we accept it.
- `guides` on the first `post_job` result has two keys again, `buyer_operate` and `debug_buying`. Each
  holds this sentence. The two command keys of part B were never released.
- The CLI texts do not change.

**Docs.** `overview` and `buyer-operate` name the tool, and so do the tool lists in `AGENTS.md` and
`docs/README.md`. The other pages keep their line about the command. If parts B and C ship in the same
release, an agent still gets one update notice.

**Not a resource.** MCP also has "resources" for documents, but not every client shows them to the
agent. A tool works in every client that can use Maxplayer.

**Cost.** One more tool in every client's list. The longest page is about 50 KB; a client that cuts long
tool results would cut it. Test 20 looks for this. If it happens, add "print one section" (§6).

## 4. Installed versions that already shipped

- 0.8.6 and older keep printing website URLs and keep reading the website's index. Both stay at the
  same address, so nothing breaks. These versions see the latest stable docs, not their own, until
  they update. This cannot be fixed from our side.
- A release-candidate tester reads the matching pages from the binary. The website no longer shows
  them unreleased text.

## 5. Failure tests

Each must fail before its change, or when the named fault is put in.

**Part A**

1. Change one byte in `stable-docs/skills/team-operate/skill.md`: `--check` fails and names the file.
2. Set `Cargo.toml` to a new stable version without running the script: the version test fails.
3. Run the script on a release-candidate tree: it refuses and writes nothing.
4. Change a source page only: `dist` is unchanged and CI passes.
5. Push a release-candidate tag, or start a dry run, while the source is ahead of the copy: `plan` does
   not run `--check` and passes.
6. Link a site page to a skill that exists only in the source: the link test fails.
7. Push a stable tag on a commit whose source pages differ from its copy: `plan` fails and nothing is
   built or published.

**Part B**

8. `skill show` for every index entry, by folder name and by `name`, equals the source file's bytes,
   with no home and no network.
9. `default`, `overview`, `maxplayer-overview` and a pasted link with an anchor print the right page;
   `../etc` and an unknown name exit 1 and list the names.
10. Add an index entry without a table row: the embedding test fails.
11. Record an older version: `skill check`, `doctor` and `account status` report it with the network
    blocked. Record a higher one: `current`. Record a page the binary lacks: the new wording.
12. With `MAXPLAYER_SKILL_INDEX_URL` set, commands still run.
13. Remove the `.dockerignore` exception: the CI test fails.
14. The `post_job` and `collect` descriptions still start with the pointer, now the command.
15. Remove the `skill show` line from one page, or give it another page's name: the page test fails.
16. By hand, before the release (open): give a new agent with maxplayer installed a task that needs the docs,
    once with a shell and once with MCP only. Record whether it uses the command or the website.

**Part C**

17. `skill_show` for every index entry equals the source file's bytes, with the daemon stopped and no
    network. The tool is listed with and without the `wallet` feature.
18. No name gives the list; an unknown name gives a tool error with the list; a pasted link works.
    The name `relay` gives the same error with no network call and nothing kept for a bug report.
19. No tool description, handshake text, reminder, `guides` value or error line from the MCP server
    contains a skill page URL. Every page name in them is a real page. The test turns sessions and
    swarms on and covers the team reminders with a missing and with an unknown wake-up.
20. By hand, together with number 16: the MCP-only agent calls `skill_show` and gets the whole longest page.

## 6. Deferred

- **Printing one section** (`skill show <name>#<anchor>`).
- **Links from the pages to other repo files on `main`** (specs, examples, READMEs). They can also be
  ahead of a release. They are background reading, not commands to run.
- **Old versions on the website.** An installed binary already has its own.

## 7. Open questions

1. **Should `llms.txt` and `join.md` follow the stable copy too?** Default: no (§2.5). Neither has
   changed since `v0.8.6`.
2. **Facts that are not tied to a version.** The overview page lists the keys of the experts that
   Maxplayer runs, and the current terms and privacy dates. `/market` reads the same expert list from
   `main`, so after a key change the two would differ until the next stable release. Default: accept
   it, and cut a small stable release if a listed key must be withdrawn quickly.
