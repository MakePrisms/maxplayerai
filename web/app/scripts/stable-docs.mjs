/**
 * stable-docs/: the skill pages the website serves, copied from the latest stable release.
 *
 * `.well-known/skills/` is the source: edit pages there. The website serves the copy, so a page
 * about an unreleased command stays off the site until the release that has it.
 *
 *   node scripts/stable-docs.mjs                 copy this tree's pages (the stable version bump)
 *   node scripts/stable-docs.mjs --from v0.8.6   copy a released tag's pages
 *   node scripts/stable-docs.mjs --check         fail unless the copy matches this tree's pages
 *
 * `--check` holds only in the commit a stable release is tagged at, so release.yml runs it and
 * pull requests do not: between releases the source is ahead of the copy.
 *
 * Node builtins only.
 */
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { cargoVersion, isStable } from "../test/site-version.mjs";

const SOURCE = "web/app/.well-known/skills";
const COPY = "web/app/stable-docs";

/** Every file under `dir`, as a map of relative path to bytes. */
function readTree(dir) {
  const files = new Map();
  if (!existsSync(dir)) return files;
  for (const rel of readdirSync(dir, { recursive: true }).sort()) {
    const full = join(dir, rel);
    if (statSync(full).isFile()) files.set(rel.replaceAll("\\", "/"), readFileSync(full));
  }
  return files;
}

/** The same map, read from a tag instead of the working tree. */
function readTag(repo, tag) {
  const git = (...args) => execFileSync("git", args, { cwd: repo, maxBuffer: 64 * 1024 * 1024 });
  const ref = `refs/tags/${tag}`;
  const names = git("ls-tree", "-r", "-z", "--name-only", ref, `${SOURCE}/`).toString("utf8").split("\0").filter(Boolean);
  return new Map(names.map((name) => [name.slice(SOURCE.length + 1), git("show", `${ref}:${name}`)]));
}

/** Replace the copy in `repo`; returns the version written. Nothing is written on an error. */
export function writeCopy(repo, tag) {
  const version = tag === undefined
    ? cargoVersion(readFileSync(join(repo, "Cargo.toml"), "utf8"))
    : tag.replace(/^v/, "");
  if (!isStable(version) || (tag !== undefined && tag !== `v${version}`)) {
    throw new Error(`${tag ?? `Cargo.toml's ${version}`} is not a stable release (vX.Y.Z); the website serves stable docs only`);
  }
  const files = tag === undefined ? readTree(join(repo, SOURCE)) : readTag(repo, tag);
  if (!files.has("index.json")) throw new Error(`no skill pages found for ${version}`);

  const out = join(repo, COPY);
  rmSync(join(out, "skills"), { recursive: true, force: true });
  for (const [rel, bytes] of files) {
    mkdirSync(dirname(join(out, "skills", rel)), { recursive: true });
    writeFileSync(join(out, "skills", rel), bytes);
  }
  writeFileSync(join(out, "VERSION"), `${version}\n`);
  return version;
}

/** What differs between the copy and the source pages of the same tree; empty when they match. */
export function checkCopy(repo) {
  const problems = [];
  const version = cargoVersion(readFileSync(join(repo, "Cargo.toml"), "utf8"));
  const copied = readFileSync(join(repo, COPY, "VERSION"), "utf8").trim();
  if (copied !== version) problems.push(`VERSION is ${copied}, Cargo.toml is ${version}`);
  const source = readTree(join(repo, SOURCE));
  const copy = readTree(join(repo, COPY, "skills"));
  if (source.size === 0) problems.push(`no pages found in ${SOURCE}`);
  for (const rel of [...new Set([...source.keys(), ...copy.keys()])].sort()) {
    if (!copy.has(rel)) problems.push(`${rel} is missing from the copy`);
    else if (!source.has(rel)) problems.push(`${rel} is in the copy but not in the source`);
    else if (!source.get(rel).equals(copy.get(rel))) problems.push(`${rel} differs`);
  }
  return problems;
}

function main(args) {
  const repo = resolve(dirname(fileURLToPath(import.meta.url)), "../../..");
  if (args.length === 1 && args[0] === "--check") {
    const problems = checkCopy(repo);
    if (problems.length === 0) return console.log("stable-docs matches this commit's skill pages");
    throw new Error(`${COPY} does not match ${SOURCE}:\n  ${problems.join("\n  ")}\n`
      + "Run `node web/app/scripts/stable-docs.mjs`, merge the result, and tag that commit.");
  }
  if (args.length === 0 || (args.length === 2 && args[0] === "--from")) {
    return console.log(`${COPY} now holds the skill pages of ${writeCopy(repo, args[1])}`);
  }
  throw new Error("usage: stable-docs.mjs [--from vX.Y.Z | --check]");
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    main(process.argv.slice(2));
  } catch (error) {
    console.error(`stable-docs: ${error.message}`);
    process.exit(1);
  }
}
