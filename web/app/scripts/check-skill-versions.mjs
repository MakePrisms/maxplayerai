// Versioned skills: every published skill page carries `metadata.version` in its frontmatter and
// the same `version` in .well-known/skills/index.json. Agents record the version they copied into
// their own instructions (`maxplayer skill applied`), and `maxplayer skill check`, `account status`
// and `doctor` compare it with the index. That only works if the number goes up whenever the page
// changes, so this script enforces it:
//
//   node scripts/check-skill-versions.mjs            # index and frontmatter agree (any checkout)
//   node scripts/check-skill-versions.mjs <base-ref> # also: a skill changed since <base-ref> was bumped
//
// CI runs the second form on pull requests against the target branch.
import { execFileSync } from "node:child_process";
import { readFileSync, existsSync } from "node:fs";
import { dirname, join, relative } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const APP = join(dirname(fileURLToPath(import.meta.url)), "..");

/** `metadata.version` from a skill page's frontmatter, as a number; `undefined` when absent. */
export function frontmatterVersion(text) {
  const front = /^---\n([\s\S]*?)\n---/.exec(text)?.[1];
  if (front === undefined) return undefined;
  const block = /^metadata:[ \t]*\n((?:[ \t]+.*(?:\n|$))*)/m.exec(front)?.[1];
  if (block === undefined) return undefined;
  const raw = /^[ \t]+version:[ \t]*["']?([^"'\s]*)["']?[ \t]*$/m.exec(block)?.[1];
  return raw === undefined ? undefined : Number(raw);
}

const isVersion = (v) => Number.isInteger(v) && v >= 1;

/**
 * Problems with one tree's index: every entry has a whole-number version from 1, and its page's
 * frontmatter says the same. `readPage(path)` returns a page's text by its site path.
 */
export function checkTree(index, readPage) {
  const problems = [];
  for (const entry of index.skills) {
    if (!isVersion(entry.version)) {
      problems.push(`${entry.name}: index.json needs "version": a whole number from 1`);
      continue;
    }
    const page = readPage(entry.path);
    const version = page === undefined ? undefined : frontmatterVersion(page);
    if (version !== entry.version) {
      problems.push(
        `${entry.name}: ${entry.path} has metadata.version ${JSON.stringify(version)} but ` +
          `index.json says ${entry.version}; they must match`,
      );
    }
  }
  return problems;
}

/**
 * Problems against a base tree: a skill whose files changed must have a higher version than the
 * base had, and no version may go down. A skill the base did not version (or did not have) is new
 * to versioning and passes. `changed(dir)` says whether anything under a skill's directory differs.
 */
export function checkBumps(index, baseIndex, changed) {
  const problems = [];
  for (const entry of index.skills) {
    const base = baseIndex?.skills?.find((s) => s.name === entry.name);
    if (!base || !isVersion(base.version) || !isVersion(entry.version)) continue;
    const dir = entry.path.replace(/\/[^/]+$/, "");
    if (entry.version < base.version) {
      problems.push(`${entry.name}: version went down from ${base.version} to ${entry.version}`);
    } else if (entry.version === base.version && changed(dir)) {
      problems.push(
        `${entry.name}: ${dir}/ changed but its version is still ${entry.version}; set it to ` +
          `${entry.version + 1} in index.json and in the page's metadata.version`,
      );
    }
  }
  return problems;
}

function main(baseRef) {
  const index = JSON.parse(readFileSync(join(APP, ".well-known/skills/index.json"), "utf8"));
  const readPage = (path) => {
    const file = join(APP, path.slice(1));
    return existsSync(file) ? readFileSync(file, "utf8") : undefined;
  };
  const problems = checkTree(index, readPage);

  if (baseRef) {
    const repo = execFileSync("git", ["rev-parse", "--show-toplevel"], { cwd: APP, encoding: "utf8" }).trim();
    const appInRepo = relative(repo, APP);
    let baseIndex;
    try {
      baseIndex = JSON.parse(
        execFileSync("git", ["show", `${baseRef}:${appInRepo}/.well-known/skills/index.json`], {
          cwd: repo,
          encoding: "utf8",
          stdio: ["ignore", "pipe", "ignore"],
        }),
      );
    } catch {
      baseIndex = undefined; // no index at the base: nothing to compare
    }
    const changed = (dir) =>
      execFileSync("git", ["diff", "--name-only", baseRef, "--", `${appInRepo}${dir}`], {
        cwd: repo,
        encoding: "utf8",
      }).trim() !== "";
    problems.push(...checkBumps(index, baseIndex, changed));
  }

  if (problems.length) {
    console.error("Skill versions need attention:\n- " + problems.join("\n- "));
    process.exit(1);
  }
  console.log(`skill versions OK (${index.skills.length} skills${baseRef ? `, against ${baseRef}` : ""})`);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main(process.argv[2]);
}
