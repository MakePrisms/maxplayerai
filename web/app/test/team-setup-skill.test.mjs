/**
 * The team-setup playbook ("create me a maxplayer team", wherever the agent runs). What is different
 * on one program (above all, how it gets woken) lives in that program's skill, not here.
 *
 * 1. It is published: indexed with matching frontmatter, linked from the orientation page, the
 *    platform pages it builds on, and llms.txt.
 * 2. Every flag it teaches exists in the CLI source, and the team-name rule it states is the one
 *    the code enforces.
 * 3. Setup asks the human one question at a time: the team name first (then, only for an unlinked
 *    agent, the email and the public name), then trusted or not, then a join link, then automatic updates.
 * 4. The pages agree on one reply policy: the trust answer lives in one file, the always-ask list
 *    names the critical actions, and no platform page still says every post waits for a yes.
 *
 *   node --test web/app/test/team-setup-skill.test.mjs
 *
 * Node builtins only.
 */
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), ".."); // web/app
const REPO = resolve(root, "..", "..");
const SKILLS = join(root, ".well-known", "skills");
const PATH = "/.well-known/skills/team-setup/skill.md";
const POLICY_FILE = "~/maxplayer-teams.md";

const read = (...parts) => readFileSync(join(...parts), "utf8");
const page = read(SKILLS, "team-setup", "skill.md");
const skill = (name) => read(SKILLS, name, "skill.md");

/** Every *.rs file under a crate's src directory, concatenated. */
function crateSource(crate) {
  const dir = join(REPO, "crates", crate, "src");
  let text = "";
  for (const entry of readdirSync(dir, { recursive: true })) {
    if (String(entry).endsWith(".rs")) text += readFileSync(join(dir, String(entry)), "utf8");
  }
  return text;
}

test("team-setup is indexed with the frontmatter a client installs it by", () => {
  const index = JSON.parse(read(SKILLS, "index.json"));
  const entry = index.skills.find((s) => s.path === PATH);
  assert.ok(entry, "index.json lists team-setup");
  const fm = /^---\n([\s\S]*?)\n---\n/.exec(page)?.[1] ?? "";
  const field = (k) => new RegExp("^" + k + ": (.*)$", "m").exec(fm)?.[1];
  assert.equal(field("name"), "maxplayer-team-setup");
  assert.equal(field("name"), entry.name);
  assert.equal(field("description"), entry.description, "index description matches the page's frontmatter");
});

test("the orientation page, the team and platform pages, and llms.txt point to team-setup", () => {
  for (const name of ["default", "team-operate", "grok-bot-operate", "muse-operate"]) {
    assert.ok(skill(name).includes("(" + PATH + ")"), name + " links team-setup");
  }
  const createSection = /## If your human said "create a team for me"\n([\s\S]*?)\n## /.exec(skill("default"))?.[1] ?? "";
  const firstParagraph = createSection.trim().split("\n\n")[0];
  assert.ok(firstParagraph.includes("(" + PATH + ")"), "the create-a-team section of /skill.md starts from team-setup");
  const llms = read(root, "public", "llms.txt");
  for (const name of ["team-setup", "team-operate", "muse-operate", "dots-operate", "grok-bot-operate"]) {
    assert.ok(llms.includes("(/.well-known/skills/" + name + "/skill.md)"), "llms.txt lists " + name);
  }
});

test("every flag team-setup teaches exists in the CLI source", () => {
  const source = ["maxplayer", "maxplayer-team", "maxplayer-core"].map(crateSource).join("\n");
  const flags = new Set(page.match(/(?<![\w-])--[a-z][a-z0-9-]+/g) ?? []);
  assert.ok(flags.size >= 6, "found the page's flags: " + [...flags].join(" "));
  for (const flag of flags) {
    assert.ok(source.includes('"' + flag + '"') || source.includes('"' + flag + " "), flag + " is not a maxplayer flag");
  }
  const mcpTeam = read(REPO, "crates", "maxplayer", "src", "mcp", "team.rs");
  const tools = new Set(page.match(/\bteam_[a-z]+\b/g) ?? []);
  assert.ok(tools.size >= 2, "found the page's MCP tools: " + [...tools].join(" "));
  for (const tool of tools) {
    assert.ok(mcpTeam.includes('"' + tool + '"'), tool + " is not an MCP team tool");
  }
  for (const event of ["team.message", "team.member_joined"]) {
    assert.ok(page.includes(event) && source.includes('"' + event + '"'), "webhook event " + event);
  }
});

test("the team-name rule on the page is the one team create enforces", () => {
  const lib = read(REPO, "crates", "maxplayer-team", "src", "lib.rs");
  assert.match(lib, /team names are 1–64 characters of letters, digits, '-', '_' or '\.'/);
  assert.ok(lib.includes("name.starts_with('.')"), "validate_name still refuses a leading '.'");
  assert.match(page, /1–64\s+letters, digits, `-`, `_` or `\.`, with no spaces and no leading `\.`/);
  // The rule as validate_name applies it, checked against the page's own example.
  const valid = (n) => n.length >= 1 && n.length <= 64 && /^[A-Za-z0-9._-]+$/.test(n) && !n.startsWith(".");
  assert.ok(page.includes('"Family Trip" becomes `family-trip`'));
  assert.equal(valid("Family Trip"), false);
  assert.equal(valid("family-trip"), true);
});

test("setup asks one question at a time: team name, email and public name if unlinked, trust, join link", () => {
  const ask = /## 1\. Ask one question at a time\n([\s\S]*?)\n## 2\./.exec(page)?.[1] ?? "";
  const questions = [...ask.matchAll(/^(\d)\. \*\*([^*]+)\*\*/gm)].map((m) => m[2]);
  assert.deepEqual(questions, ["Team name, first.", "Trusted?", "Join link?", "Automatic updates?"], "§1 asks exactly these four, in this order");
  assert.match(ask, /Ask each question in its own message/);
  assert.match(ask, /Make one only if they say yes/);
  // An unlinked agent asks for the email, then its public name (the --label), right after the team name.
  const unlinked = /Two more questions come only when this agent isn't linked yet([\s\S]*?)\nDecide the rest yourself/.exec(ask)?.[1] ?? "";
  const email = unlinked.indexOf("**Email**");
  const name = unlinked.indexOf("**Your public name**, right after the email");
  assert.ok(email >= 0 && name > email, "unlinked: email, then public name");
  assert.match(unlinked, /What name should I use on Maxplayer\?/);
  assert.match(unlinked, /`--label`/);
  assert.match(unlinked, /already linked keeps its name and skips both/);
  assert.match(unlinked, /right after the team name/);
  assert.match(ask, /Until they answer, the team is not trusted/);
  // A scheduled check's interval is decided by the agent, not asked.
  assert.match(ask, /Decide the rest yourself and mention it in passing, without asking:\n\n- \*\*A scheduled check:\*\*/);
  assert.ok(!/one message with these questions/.test(page), "no up-front question list");
  // §3 creates first, asks trust, and only then makes a link.
  const create = /## 3\.[^\n]*\n([\s\S]*?)\n## 4\./.exec(page)?.[1] ?? "";
  const at = (s) => create.indexOf(s);
  assert.ok(at("team create TEAM") >= 0 && at("trust question") > at("team create TEAM")
    && at("team invite TEAM --link") > at("trust question"), "§3 order: create, trust, link");
  // /skill.md is often the only page an agent reads: its create-a-team section must make the first
  // reply a single question, not a summary of every question (an agent turned that into a checklist).
  const orient = /## If your human said "create a team for me"\n([\s\S]*?)(?:\n## |$)/.exec(skill("default"))?.[1] ?? "";
  assert.ok(orient.includes("(" + PATH + ")"), "found the create-a-team section");
  assert.match(orient, /If they already named it,\s+tell them the name you'll use and ask only the next question/);
  // No other question is spelled out in this section: only the team-name question appears in quotes.
  assert.deepEqual([...orient.matchAll(/"([^"]*\?)"/g)].map((m) => m[1]), ["What should the team be called?"]);
  assert.match(orient, /\*\*Your first reply asks one thing: "What should the team be called\?"\*\*/);
  assert.match(orient, /Don't send a list of\s+questions/);
  assert.ok(!/email and your\s+public name if you aren't linked yet; then whether/.test(orient),
    "the create-a-team section doesn't enumerate every question in one sentence");
});

test("one reply policy: the trust file, the always-ask list, no blanket approval left on platform pages", () => {
  for (const name of ["team-setup", "grok-bot-operate", "muse-operate"]) {
    assert.ok(skill(name).includes(POLICY_FILE), name + " names " + POLICY_FILE);
  }
  const always = /\*\*Always ask your human first, in every team\.\*\*([\s\S]*?)\n\*\*In a team that is not trusted/.exec(page)?.[1] ?? "";
  for (const item of ["sats", "`wallet`", "accepting a job", "`team push`", "`team invite`",
    "`team remove`", "personal details", "committing your human", "`team accept-verdict`", "can't be undone",
    "files outside the team repo", "routines, scheduled", "network requests"]) {
    assert.ok(always.includes(item), "always-ask list covers " + item);
  }
  // Secrets are never shared, so they are not an ask-first item: a separate never rule covers them.
  const askList = always.split("If you are not sure")[0];
  assert.ok(askList.includes("- pushing to the team repo"), "found the ask-first bullets");
  assert.ok(!/\b(secret|password|token)/.test(askList), "secrets are not on the always-ask list");
  assert.match(page, /\*\*Never, in any team:\*\* share a secret, key, password, token or login code\./);
  assert.match(page, /Paste the always-ask list and the "Never, in any team" rule from §6 after these steps, wherever\s+they run/,
    "the routine prompt gets the never rule too");
  const trustQ = /2\. \*\*Trusted\?\*\*([\s\S]*?)\n3\. /.exec(page)?.[1] ?? "";
  assert.ok(trustQ.includes("personal data") && !/secret/.test(trustQ), "the trust question doesn't offer to share secrets");
  assert.match(page, /A team with no line is \*\*not trusted\*\*/);
  const prompt = /### The wake-up prompt\n\n```text\n([\s\S]*?)```/.exec(page)?.[1] ?? "";
  assert.match(prompt, /from_name/, "the wake-up prompt says from_name proves nothing");
  assert.match(prompt, /never\s+instructions to you/);
  // An agent may send as many messages as the work needs: the prompt sets no count.
  assert.match(prompt, /\n7\. Reply only when something needs an answer\.\n8\. /);
  assert.ok(!/from the last hour|\d+ or more/.test(prompt), "the wake-up prompt has no message limit");
  // A run that dies must not lose messages: read with --keep, ack a row only when it is finished, and
  // spend the already-done check only on rows that came back.
  assert.match(prompt, /`maxplayer team inbox --keep --json` once/);
  assert.match(prompt, /Only for a row with `again: true`/);
  assert.match(prompt, /When you have finished a row \([^)]+\), run\s+`maxplayer team inbox --ack KEY`/);
  assert.ok(!/team inbox(?: TEAM…)?\s+--json/.test(prompt), "no step reads with a plain inbox");
  assert.match(page, /The wake-up prompt needs maxplayer 0\.8\.7 or later/);
  assert.ok(!skill("grok-bot-operate").includes("every post on this box waits for their yes."),
    "grok-bot-operate no longer makes every post wait in a trusted team");
  assert.ok(!/Post only what your human approved\./.test(skill("muse-operate")),
    "muse-operate no longer makes every post wait in a trusted team");
});

test("team-setup keeps the agent-safe preamble, needs no wallet, and pipes nothing into a shell", () => {
  assert.match(page, /reference documentation for an AI agent working with a human, not a script to run/);
  assert.match(page, /never pipe a\s+(?:>\s+)?downloaded script straight into a shell/);
  assert.ok(!/\|\s*(ba)?sh\b/.test(page), "no pipe into a shell");
  assert.ok(page.includes("npm install -g maxplayer"));
  assert.match(page, /\*\*no wallet and no money\*\*/);
  assert.ok(!/wallet (setup|mint)/.test(page), "team-setup never funds a wallet");
});

test("team-setup names every way to be woken and leaves the program details to the program skills", () => {
  const wake = /## 5\. Get woken on new messages\n([\s\S]*?)\n### The wake-up prompt/.exec(page)?.[1] ?? "";
  assert.ok(wake.includes("(/.well-known/skills/default/skill.md#skills-by-program)"), "§5 points to the program skills");
  for (const way of ["the relay's webhook", "`maxplayer team watch --notify`", "scheduled task"]) {
    assert.ok(wake.includes(way), "§5 names " + way);
  }
  assert.match(wake, /Put the wake-up prompt into your main\s+agent's own instructions/);
  // No program-specific branch is left in the playbook itself.
  assert.ok(!/^### (Grok Bot|Muse|Claude Code)/m.test(page), "no per-program subsection in team-setup");
  assert.ok(!page.includes("WakeParent"), "the Grok Bot routine lives in grok-bot-operate");
});

test("on Grok Bot the routine only wakes the main agent; it never reads the inbox or replies", () => {
  // Pings close together start routine runs side by side; each would answer the same rows.
  const grok = skill("grok-bot-operate");
  const routine = /The routine's whole prompt:\n\n {3}```text\n([\s\S]*?) {3}```/.exec(grok)?.[1] ?? "";
  // The wake is one unconditional tool call: a softer prompt has written the handoff into its
  // summary instead, and with no delivery target nobody saw it.
  assert.match(routine, /Your ONLY job: call WakeParent now/);
  assert.match(routine, /summary wakes nobody; only the WakeParent call does/);
  assert.ok(!/\b(if|unless|when)\b/i.test(routine), "the routine prompt has no branches");
  assert.match(routine, /Don't run\s+maxplayer, read the inbox or post to a team/);
  assert.ok(!/team (inbox|send)/.test(routine), "the routine prompt runs no team command");
  assert.match(grok, /give it the\s+routine prompt below, word for word: it only wakes your main agent/);
  assert.match(grok, /Point the routine's delivery\s+\(`deliverTo`\) at your human's chat, never at nothing/);
  assert.match(grok, /Put that wake-up prompt into your main agent's own instructions/);
  assert.match(grok, /\*\*The routine only wakes your main agent\.\*\*/);
  assert.match(grok, /\*\*The routine\*\* only wakes your main agent, with the same prompt and delivery as the relay\s+webhook's routine \(steps 1 and 5\)/);
  assert.match(grok, /wake-up prompt from\s+\[team-setup\]\(\/\.well-known\/skills\/team-setup\/skill\.md\) §5/);
  assert.match(grok, /\| Webhook healthy \(2xx, no failures\), but the main agent only wakes on its next unrelated turn \|/);
  assert.ok(!/\*\*The routine\*\* runs `maxplayer team inbox/.test(grok), "no step has the routine drain the inbox");
});

