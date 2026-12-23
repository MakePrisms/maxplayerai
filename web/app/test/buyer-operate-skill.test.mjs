/**
 * The maxplayer-buyer-operate skill's money rules and published tool calls: every JSON
 * tool-call example it publishes validates against the MCP schema in THIS tree's source,
 * the funding, target-mode, free-job and award rules match what this tree enforces, and
 * the approval and settlement wording does not promise more than the code does.
 *
 *   node --test web/app/test/buyer-operate-skill.test.mjs
 *
 * Node builtins only. No network, no relay, no mint, no daemon, no sats: a text-and-schema
 * check, never an acceptance run. (Most of it moved here from the retired muse-buyer test.)
 */
import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");   // web/app
const REPO = resolve(root, "..", "..");                             // repository root
const SKILLS_DIR = join(root, ".well-known", "skills");
const SKILL_FILE = join(SKILLS_DIR, "buyer-operate", "skill.md");
const MCP_SOURCE = join(REPO, "crates", "maxplayer", "src", "mcp.rs");
const BUYER_SOURCE = join(REPO, "crates", "maxplayer-core", "src", "buyer", "mod.rs");

const skillText = () => readFileSync(SKILL_FILE, "utf8");
const flat = () => skillText().replace(/\s+/g, " ");

// --- funding -------------------------------------------------------------------

/** Funding-instruction problems in a piece of prose, per wallet_cli.rs's real CLI. */
function fundingProblems(text) {
  const problems = [];
  for (const match of text.matchAll(/maxplayer wallet mint-complete([^\n]*)/g)) {
    const rest = match[1];
    // The first token after the subcommand must be the positional quote id, not a flag.
    const first = rest.trim().split(/\s+/)[0] || "";
    if (!first || first.startsWith("--")) {
      problems.push(`mint-complete shown without its positional quote id: ${match[0].trim()}`);
    }
  }
  if (!/quote_id/.test(text)) problems.push("the printed quote_id is never named");
  return problems;
}

test("the funding check rejects a bare mint-complete and accepts the correct one", () => {
  assert.equal(fundingProblems(
    'maxplayer wallet mint-complete --home "$MAXPLAYER_HOME"\nquote_id\n').length, 1,
    "a mint-complete with only flags exits USAGE_ERROR and must be caught");
  assert.equal(fundingProblems("maxplayer wallet mint-complete\nquote_id\n").length, 1,
    "a mint-complete with no argument at all must be caught");
  assert.equal(fundingProblems("maxplayer wallet setup 500\n").length, 1,
    "prose that never names the printed quote_id must be caught");
  assert.deepEqual(fundingProblems(
    'maxplayer wallet mint-complete <quote_id> --home "$H"\n'), [],
    "the correct positional form must pass");
});

test("the funding completion command carries the quote id the setup output prints", () => {
  const problems = fundingProblems(skillText());
  assert.deepEqual(problems, [], `shipped funding instructions: ${problems.join("; ")}`);
  const wallet = readFileSync(join(REPO, "crates", "maxplayer", "src", "wallet_cli.rs"), "utf8");
  // The file carries a feature-gated stub of the same name; the real implementation is
  // the one compiled with the wallet feature, so take the last definition.
  const at = wallet.lastIndexOf("fn cmd_mint_complete");
  assert.notEqual(at, -1, "mint-complete is gone from this tree; the skill is stale");
  const command = wallet.slice(at, wallet.indexOf("\n}", at) + 2);
  assert.match(command, /\[quote_id\]\s*=>/,
    "this tree no longer requires exactly one positional quote id; revisit the instruction");
  assert.match(command, /USAGE_ERROR/,
    "this tree no longer refuses mint-complete without its quote id; revisit the instruction");
  assert.match(wallet, /quote_id=\{\}/,
    "setup no longer prints the quote id the skill tells the reader to keep");
});

test("the human names the funding amount, and the 21-sat default is stated", () => {
  const text = flat();
  assert.match(text, /human names the amount/i, "the amount is the human's decision");
  assert.match(text, /21 sats/, "omitting the amount silently requests 21 sats; say so");
  assert.match(text, /mint-complete/, "the second funding step must be shown");
  const source = readFileSync(join(REPO, "crates", "maxplayer", "src", "wallet_cli.rs"), "utf8");
  assert.match(source, /SETUP_FUND_SATS: u64 = 21/,
    "this tree's default funding amount is no longer 21 sats; the skill is stale");
});

test("the MCP registration sets MAXPLAYER_HOME on the server, and --home is refused", () => {
  const text = skillText();
  assert.match(text, /env MAXPLAYER_HOME=\S+ \S*maxplayer mcp/,
    "the registration must set the home in the server's own environment");
  assert.match(text, /refuse `--home`/, "the skill must say --home is refused, not ignored");
  const cli = readFileSync(join(REPO, "crates", "maxplayer", "src", "cli.rs"), "utf8");
  assert.match(cli, /buyer_serve_with_home_flag_refuses_instead_of_silently_ignoring_it/,
    "this tree no longer refuses --home; the skill is stale");
});

// --- money discipline ------------------------------------------------------------

test("every paid post needs a fresh yes, and approval is not a standing budget", () => {
  const text = flat();
  assert.match(text, /Ask your human before every paid post/);
  assert.match(text, /fresh spend/i, "a re-post must be named as a fresh spend");
  assert.match(text, /fresh yes/i, "a re-post must need a fresh approval");
  assert.match(text, /not a standing budget/i, "approval must be scoped to one post");
  assert.match(text, /who may take it/i, "the target choice belongs to the human");
  assert.match(text, /publishes the task text publicly/i,
    "an open offer publishes the task text, which needs its own yes");
  assert.match(text, /is not new authority/i,
    "a schema-permitted higher cap must not read as fresh human authority");
});

test("the skill never promises that a failed command cost nothing", () => {
  const text = flat();
  for (const forbidden of [
    /a refusal costs (?:you )?nothing\./i,
    /never charges twice/i,
    /no money (?:has )?moved/i,
    /guaranteed not to (?:charge|spend)/i,
    /is how you converge|always converges/i,
  ]) {
    assert.equal(forbidden.test(text), false,
      `buyer-operate must not carry a blanket assurance (${forbidden})`);
  }
  assert.match(text, /failed `collect` does not mean nothing was spent/i);
  assert.match(text, /same job/i, "recovery must stay on the same job rather than reposting");
  assert.match(text, /reconcil/i, "the recovery from a failed collect must be stated");
  assert.match(text, /prob(e|ed|es)/i, "the probe-only award retry must be stated");
  assert.match(text, /stay unresolved/i, "a retry can end unresolved");
  assert.match(text, /background/i, "money can move without a collect call");
  assert.match(readFileSync(BUYER_SOURCE, "utf8"), /watcher|settle/i,
    "this tree's buyer no longer shows a background settlement path; the skill is stale");
});

test("an unreachable relay is a blocker to report, not something to work around", () => {
  assert.match(flat(), /relay is not reachable/i);
});

test("the free collect shape is documented and not read as zero spend", () => {
  const text = flat();
  assert.match(text, /`?pay\.spent_total_sats`? is \*\*absent\*\*/,
    "a free collect omits spent_total_sats; say so");
  const buyer = readFileSync(BUYER_SOURCE, "utf8");
  assert.match(buyer, /PaymentMode::None\.as_wire\(\)/,
    "this tree no longer reports a free payment state; the skill is stale");
  assert.match(buyer, /"attempt_id": Value::Null/,
    "this tree no longer nulls attempt_id on a free collect; the skill is stale");
});

// --- published examples against this tree's schema ----------------------------

/** The text of the balanced `{ … }` block that starts at `open` in `text`. */
function braceBlock(text, open) {
  let depth = 0;
  for (let index = open; index < text.length; index += 1) {
    if (text[index] === "{") depth += 1;
    else if (text[index] === "}") {
      depth -= 1;
      if (depth === 0) return text.slice(open, index + 1);
    }
  }
  assert.fail("unbalanced schema block in mcp.rs");
}

/** The crate sources a named schema bound may be defined in. */
const CONSTANT_SOURCES = [
  join(REPO, "crates", "maxplayer-core", "src", "long_poll.rs"),
  join(REPO, "crates", "maxplayer-core", "src", "buyer", "mod.rs"),
  join(REPO, "crates", "maxplayer", "src", "mcp.rs"),
];

/**
 * A numeric schema bound, whether the source writes it as a literal or as a named
 * constant such as `long_poll::WAIT_FOR_CAP_SECS`. An unresolvable name FAILS the gate
 * instead of silently becoming null, because a dropped bound is how an example above the
 * real cap goes green.
 */
function resolveBound(tool, property, kind, token) {
  if (/^[0-9]+$/.test(token)) return Number(token);
  const constant = token.split("::").pop();
  for (const file of CONSTANT_SOURCES) {
    if (!existsSync(file)) continue;
    const found = new RegExp(`const\\s+${constant}\\s*:\\s*[a-z0-9]+\\s*=\\s*([0-9_]+)`)
      .exec(readFileSync(file, "utf8"));
    if (found) return Number(found[1].replace(/_/g, ""));
  }
  assert.fail(`${tool}.${property} declares ${kind} = ${token}, which this gate cannot `
    + "resolve to a number; resolve it or narrow the claim rather than ignoring the bound");
}

/** One MCP tool's DECLARED schema, read out of the Rust source with its constraints. */
function toolSchema(name) {
  const source = readFileSync(MCP_SOURCE, "utf8");
  const start = source.indexOf(`"name": "${name}"`);
  assert.notEqual(start, -1, `${name} is not declared in mcp.rs`);
  const schemaAt = source.indexOf('"inputSchema"', start);
  assert.notEqual(schemaAt, -1, `${name} declares no inputSchema`);
  const schema = braceBlock(source, source.indexOf("{", schemaAt));
  const propertiesAt = schema.indexOf('"properties"');
  assert.notEqual(propertiesAt, -1, `${name} declares no properties`);
  const propertiesBlock = braceBlock(schema, schema.indexOf("{", propertiesAt));
  // Nested input objects have their own required fields. They are not required
  // top-level tool arguments; remove the whole properties subtree before reading.
  const propertiesStart = schema.indexOf("{", propertiesAt);
  const rootOnly = schema.slice(0, propertiesStart) + schema.slice(propertiesStart + propertiesBlock.length);
  const required = /"required":\s*\[([^\]]*)\]/.exec(rootOnly);
  const properties = new Map();
  const keyPattern = /"([a-z_]+)":\s*\{/g;
  let match;
  while ((match = keyPattern.exec(propertiesBlock)) !== null) {
    const body = braceBlock(propertiesBlock, propertiesBlock.indexOf("{", match.index + match[0].length - 1));
    // Only top-level keys: skip anything nested inside a body already consumed.
    if (keyPattern.lastIndex < match.index + body.length) {
      keyPattern.lastIndex = match.index + match[0].length - 1 + body.length;
    }
    const type = /"type":\s*"([a-z]+)"/.exec(body);
    const enumeration = /"enum":\s*\[([^\]]*)\]/.exec(body);
    const minimum = /"minimum":\s*([A-Za-z0-9_:]+)/.exec(body);
    const maximum = /"maximum":\s*([A-Za-z0-9_:]+)/.exec(body);
    const itemsAt = body.indexOf('"items"');
    const itemsType = itemsAt === -1
      ? null
      : /"type":\s*"([a-z]+)"/.exec(braceBlock(body, body.indexOf("{", itemsAt)));
    properties.set(match[1], {
      type: type ? type[1] : null,
      values: enumeration
        ? enumeration[1].split(",").map((part) => part.trim().replace(/"/g, "")).filter(Boolean)
        : null,
      minimum: minimum ? resolveBound(name, match[1], "minimum", minimum[1]) : null,
      maximum: maximum ? resolveBound(name, match[1], "maximum", maximum[1]) : null,
      items: itemsType ? itemsType[1] : (itemsAt === -1 ? null : "unresolved"),
    });
  }
  return {
    properties,
    required: required
      ? required[1].split(",").map((part) => part.trim().replace(/"/g, "")).filter(Boolean)
      : [],
  };
}

test("nested input manifest requirements do not become tool-level requirements", () => {
  const schema = toolSchema("post_job");
  assert(schema.required.includes("task"));
  assert(!schema.required.includes("source"));
  assert(!schema.required.includes("path"));
});

/** Check one argument object against a declared schema; returns a list of problems. */
function schemaProblems(tool, args) {
  const schema = toolSchema(tool);
  const problems = [];
  for (const key of schema.required) {
    if (!(key in args)) problems.push(`omits required argument ${key}`);
  }
  for (const [key, value] of Object.entries(args)) {
    const declared = schema.properties.get(key);
    if (!declared) {
      problems.push(`passes ${key}, which the schema does not declare`);
      continue;
    }
    const actual = Array.isArray(value) ? "array" : typeof value;
    if (declared.type === "integer") {
      if (!Number.isInteger(value)) problems.push(`${key} must be an integer, got ${actual}`);
    } else if (declared.type === "string" && actual !== "string") {
      problems.push(`${key} must be a string, got ${actual}`);
    } else if (declared.type === "boolean" && actual !== "boolean") {
      problems.push(`${key} must be a boolean, got ${actual}`);
    } else if (declared.type === "array" && actual !== "array") {
      problems.push(`${key} must be an array, got ${actual}`);
    } else if (declared.type === "array" && Array.isArray(value)) {
      assert.notEqual(declared.items, "unresolved",
        `${key} declares an items constraint this gate cannot read; resolve it or narrow the claim`);
      for (const element of value) {
        const elementType = Array.isArray(element) ? "array" : typeof element;
        if (declared.items === "string" && elementType !== "string") {
          problems.push(`${key} must contain strings, got ${elementType}`);
        } else if (declared.items === "integer" && !Number.isInteger(element)) {
          problems.push(`${key} must contain integers, got ${elementType}`);
        }
      }
    }
    if (declared.minimum !== null && typeof value === "number" && value < declared.minimum) {
      problems.push(`${key} is below the declared minimum ${declared.minimum}`);
    }
    if (declared.maximum !== null && typeof value === "number" && value > declared.maximum) {
      problems.push(`${key} is above the declared maximum ${declared.maximum}`);
    }
    if (declared.values && !declared.values.includes(value)) {
      problems.push(`${key}=${JSON.stringify(value)} is outside the declared enum ${declared.values.join("|")}`);
    }
  }
  return problems;
}

/** Every {"tool","arguments"} example the skill publishes. */
function publishedExamples() {
  const examples = [];
  for (const match of skillText().matchAll(/```json\n([\s\S]*?)```/g)) {
    let parsed;
    try {
      parsed = JSON.parse(match[1]);
    } catch {
      assert.fail(`the skill publishes a json block that does not parse: ${match[1].slice(0, 80)}`);
    }
    if (parsed && typeof parsed === "object" && parsed.tool) examples.push(parsed);
  }
  return examples;
}

test("every published example satisfies the declared types, bounds and enums, not just the names", () => {
  const examples = publishedExamples();
  const shown = new Set(examples.map((example) => example.tool));
  for (const tool of ["post_job", "get_job", "collect", "award_claim"]) {
    assert.ok(shown.has(tool), `${tool} is part of the buyer surface and must be shown`);
  }
  for (const example of examples) {
    const problems = schemaProblems(example.tool, example.arguments || {});
    assert.deepEqual(problems, [], `${example.tool} example: ${problems.join("; ")}`);
  }
});

test("the constraint checker itself rejects the shapes it is meant to catch", () => {
  const base = { task: "t", output: "text/plain", amount_sats: 100, untargeted: true };
  const cases = [
    ["post_job", { ...base, amount_sats: "100" }, /integer/],
    ["post_job", { ...base, payment: "free" }, /enum/],
    ["post_job", { ...base, untargeted: "yes" }, /boolean/],
    ["post_job", { ...base, nonsense_field: 1 }, /does not declare/],
    ["post_job", { output: "text/plain", amount_sats: 1, untargeted: true }, /required argument task/],
    ["post_job", { ...base, amount_sats: -1 }, /below the declared minimum 0/],
    ["get_job", { job_id: "abc", timeout_secs: 0 }, /below the declared minimum 1/],
    ["get_job", { job_id: "abc", timeout_secs: 11 }, /above the declared maximum 10/],
    ["get_job", { job_id: "abc", wait_for: "delivery" }, /enum/],
  ];
  for (const [tool, args, expected] of cases) {
    const problems = schemaProblems(tool, args).join("; ");
    assert.match(problems, expected,
      `the checker passed ${tool} ${JSON.stringify(args)}, which the declared schema forbids`);
  }
  assert.deepEqual(schemaProblems("post_job", base), [],
    "the checker must still accept a valid call");
  assert.deepEqual(schemaProblems("get_job", { job_id: "abc", timeout_secs: 10 }), [],
    "the value exactly at the resolved cap is legal and must not be flagged");
});

test("the long-poll cap is resolved from the constant the schema names, not dropped", () => {
  const cap = toolSchema("get_job").properties.get("timeout_secs").maximum;
  const longPoll = readFileSync(
    join(REPO, "crates", "maxplayer-core", "src", "long_poll.rs"), "utf8");
  const declared = /const\s+WAIT_FOR_CAP_SECS\s*:\s*[a-z0-9]+\s*=\s*([0-9_]+)/.exec(longPoll);
  assert.ok(declared, "WAIT_FOR_CAP_SECS is gone from this tree; the resolver is stale");
  assert.equal(cap, Number(declared[1].replace(/_/g, "")),
    "the gate's cap must equal the constant this tree defines");
  assert.throws(() => resolveBound("get_job", "timeout_secs", "maximum", "nope::NO_SUCH_CONST"),
    /cannot resolve/, "an unresolvable bound must fail the gate, not be ignored");
});

/** Target-mode problems with one post_job argument set, per job_lifecycle.rs's rule. */
function targetProblems(args) {
  const targeted = typeof args.seller_pubkey === "string" && args.seller_pubkey.length > 0;
  const open = args.untargeted === true;
  if (!targeted && !open) return ["neither seller_pubkey nor untargeted=true: refused"];
  if (targeted && open) return ["both target modes at once: refused"];
  return [];
}

test("the target-mode check rejects a post with no target, and one with both", () => {
  const base = { task: "t", output: "text/plain", amount_sats: 1 };
  assert.equal(targetProblems({ ...base }).length, 1);
  assert.equal(targetProblems({ ...base, seller_pubkey: "ab", untargeted: true }).length, 1);
  assert.deepEqual(targetProblems({ ...base, seller_pubkey: "ab" }), []);
  assert.deepEqual(targetProblems({ ...base, untargeted: true }), []);
  assert.equal(targetProblems({ ...base, seller_pubkey: "" }).length, 1,
    "a blank seller_pubkey is not a target mode");
});

test("every post_job example picks a target mode and carries output", () => {
  const posts = publishedExamples().filter((one) => one.tool === "post_job");
  assert.ok(posts.length >= 2, "both the paid and the free route must be shown");
  for (const post of posts) {
    const problems = targetProblems(post.arguments || {});
    assert.deepEqual(problems, [], `published post_job example: ${problems.join("; ")}`);
    assert.ok(typeof post.arguments.output === "string" && post.arguments.output.length > 0,
      "post_job requires output; an example without it teaches a refused call");
  }
  const lifecycle = readFileSync(
    join(REPO, "crates", "maxplayer-core", "src", "job_lifecycle.rs"), "utf8");
  assert.match(lifecycle, /post_job requires seller_pubkey \(targeted default\) or untargeted=true/,
    "this tree no longer refuses an untargeted-less post; the skill's rule is stale");
  assert.match(lifecycle, /untargeted=true cannot also set seller_pubkey/,
    "this tree no longer refuses both target modes at once; the skill's rule is stale");
  assert.match(flat(), /Exactly one target mode/,
    "the target rule belongs in the prose, since the required fields are not enough");
});

test("the free-job example obeys the enforcement this tree actually performs", () => {
  const free = publishedExamples().filter(
    (one) => one.tool === "post_job" && (one.arguments || {}).payment === "none");
  assert.ok(free.length >= 1, "the free route must be shown");
  for (const example of free) {
    assert.equal(example.arguments.amount_sats, 0,
      "payment=none with a non-zero amount is refused by the buyer path");
  }
  const source = readFileSync(BUYER_SOURCE, "utf8");
  assert.match(source, /payment=none requires amount_sats = 0/,
    "this tree no longer enforces the free-job rule the skill teaches");
  assert.match(source, /post_job payment must be/,
    "this tree no longer validates the payment vocabulary the skill teaches");
});

test("the skill separates the declared schema from what the server actually enforces", () => {
  const text = skillText();
  assert.match(text, /additionalProperties/);
  assert.match(text, /deny_unknown_fields/);
  assert.equal(/deny_unknown_fields/.test(readFileSync(BUYER_SOURCE, "utf8")), false,
    "this tree now denies unknown fields; the skill's caveat is stale and must be revisited");
});

test("the manual award example carries both required arguments and the write-once rule", () => {
  const awards = publishedExamples().filter((one) => one.tool === "award_claim");
  assert.ok(awards.length >= 1, "manual award is the fine-grained spend and must be shown");
  for (const award of awards) {
    for (const key of ["job_id", "claim_id"]) {
      assert.ok(key in (award.arguments || {}), `award_claim example omits ${key}`);
    }
  }
  assert.match(skillText(), /write-once/i);
});

// --- discovery ----------------------------------------------------------------

const index = JSON.parse(readFileSync(join(SKILLS_DIR, "index.json"), "utf8"));

test("the discovery index keeps the core skills and has no duplicates", () => {
  const names = index.skills.map((entry) => entry.name);
  // maxplayer-marketplace was renamed maxplayer-overview on 2026-12-18 (same page, /skill.md);
  // maxplayer-muse-buyer was retired the same day (folded into buyer-operate and muse-operate).
  for (const name of ["maxplayer-overview", "maxplayer-buyer-operate",
    "maxplayer-seller-operate", "maxplayer-multi-turn-buying", "maxplayer-debug-buying",
    "maxplayer-debug-selling", "maxplayer-grok-bot-operate", "maxplayer-muse-operate"]) {
    assert.ok(names.includes(name), `${name} must survive in the index`);
  }
  assert.equal(names.includes("maxplayer-muse-buyer"), false, "muse-buyer is retired");
  assert.equal(new Set(names).size, names.length, "no duplicate index entries");
});

test("every indexed skill resolves to a file whose frontmatter agrees with the index", () => {
  for (const entry of index.skills) {
    const file = join(root, entry.path.replace(/^\//, ""));
    assert.equal(existsSync(file), true, `${entry.name} points at a missing file`);
    const match = /^---\n([\s\S]*?)\n---/.exec(readFileSync(file, "utf8"));
    assert.ok(match, `${entry.name} has no YAML frontmatter for a client to install by`);
    const fields = {};
    for (const line of match[1].split("\n")) {
      const field = /^([a-z_]+):\s*(.*)$/.exec(line);
      if (field) fields[field[1]] = field[2].replace(/^["']|["']$/g, "");
    }
    assert.equal(fields.name, entry.name, `${entry.name} frontmatter disagrees with the index`);
    assert.ok(fields.description && fields.description.length > 20,
      `${entry.name} needs a description a client can match on`);
  }
});
