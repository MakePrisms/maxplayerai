/**
 * Versioned skills: every published page carries metadata.version, the index repeats it, and a
 * changed page must bump it (scripts/check-skill-versions.mjs; CI runs the bump check on PRs).
 */
import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import { checkBumps, checkTree, frontmatterVersion } from "../scripts/check-skill-versions.mjs";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const index = JSON.parse(readFileSync(join(root, ".well-known", "skills", "index.json"), "utf8"));
const readPage = (path) => {
  const file = join(root, path.slice(1));
  return existsSync(file) ? readFileSync(file, "utf8") : undefined;
};

test("every published skill has a version, and its page and the index agree", () => {
  assert.deepEqual(checkTree(index, readPage), []);
  for (const entry of index.skills) {
    assert.ok(Number.isInteger(entry.version) && entry.version >= 1, entry.name);
  }
});

test("the version lives under metadata, where strict skill loaders accept it", () => {
  // Agent Skills frontmatter allows name, description, license, compatibility, allowed-tools and a
  // string-valued metadata map. A top-level `version:` could be refused by a strict loader.
  for (const entry of index.skills) {
    const front = /^---\n([\s\S]*?)\n---/.exec(readPage(entry.path))[1];
    assert.doesNotMatch(front, /^version:/m, `${entry.name}: version belongs under metadata`);
    assert.match(front, /^metadata:\n {2}version: "\d+"$/m, `${entry.name}: metadata.version is a quoted string`);
  }
});

test("frontmatterVersion reads metadata.version and nothing else", () => {
  assert.equal(frontmatterVersion('---\nname: a\nmetadata:\n  version: "3"\n---\n'), 3);
  assert.equal(frontmatterVersion("---\nname: a\nmetadata:\n  version: 4\n  other: x\n---\n"), 4);
  assert.equal(frontmatterVersion("---\nname: a\nversion: 3\n---\n"), undefined);
  assert.equal(frontmatterVersion("# no frontmatter\n"), undefined);
});

test("checkTree names a missing or disagreeing version", () => {
  const pages = {
    "/a/skill.md": '---\nname: a\nmetadata:\n  version: "2"\n---\n',
    "/b/skill.md": "---\nname: b\n---\n",
  };
  const problems = checkTree(
    { skills: [
      { name: "a", path: "/a/skill.md", version: 1 },
      { name: "b", path: "/b/skill.md", version: 1 },
      { name: "c", path: "/c/skill.md" },
    ] },
    (path) => pages[path],
  );
  assert.equal(problems.length, 3, problems.join("\n"));
});

test("a changed skill must bump its version; unchanged, new or newly versioned ones pass", () => {
  const head = { skills: [
    { name: "same", path: "/s/same/skill.md", version: 2 },
    { name: "edited", path: "/s/edited/skill.md", version: 2 },
    { name: "bumped", path: "/s/bumped/skill.md", version: 3 },
    { name: "down", path: "/s/down/skill.md", version: 1 },
    { name: "brand-new", path: "/s/brand-new/skill.md", version: 1 },
    { name: "first-versioned", path: "/s/first-versioned/skill.md", version: 1 },
  ] };
  const base = { skills: [
    { name: "same", path: "/s/same/skill.md", version: 2 },
    { name: "edited", path: "/s/edited/skill.md", version: 2 },
    { name: "bumped", path: "/s/bumped/skill.md", version: 2 },
    { name: "down", path: "/s/down/skill.md", version: 2 },
    { name: "first-versioned", path: "/s/first-versioned/skill.md" },
  ] };
  const changedDirs = new Set(["/s/edited", "/s/bumped", "/s/brand-new", "/s/first-versioned"]);
  const problems = checkBumps(head, base, (dir) => changedDirs.has(dir));
  assert.equal(problems.length, 2, problems.join("\n"));
  assert.match(problems.join("\n"), /edited: \/s\/edited\/ changed but its version is still 2; set it to 3/);
  assert.match(problems.join("\n"), /down: version went down from 2 to 1/);
  assert.deepEqual(checkBumps(head, undefined, () => true), [], "no base index: nothing to compare");
});
