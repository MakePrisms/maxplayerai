/**
 * Versioned skills: every published skill carries metadata.version (`YYYY-MM-DD.N`), the index
 * repeats it, and a changed skill must raise it (scripts/check-skill-versions.mjs; CI runs the
 * bump check on PRs).
 */
import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  checkBumps,
  checkTree,
  compareVersions,
  frontmatterVersion,
  nextVersion,
  parseVersion,
} from "../scripts/check-skill-versions.mjs";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const index = JSON.parse(readFileSync(join(root, ".well-known", "skills", "index.json"), "utf8"));
const readPage = (path) => {
  const file = join(root, path.slice(1));
  return existsSync(file) ? readFileSync(file, "utf8") : undefined;
};

test("every published skill has a version, and its page and the index agree", () => {
  assert.deepEqual(checkTree(index, readPage), []);
  for (const entry of index.skills) {
    assert.ok(parseVersion(entry.version), `${entry.name}: ${entry.version}`);
  }
});

test("the version lives under metadata, where strict skill loaders accept it", () => {
  // Agent Skills frontmatter allows name, description, license, compatibility, allowed-tools and a
  // string-valued metadata map. A top-level `version:` could be refused by a strict loader.
  for (const entry of index.skills) {
    const front = /^---\n([\s\S]*?)\n---/.exec(readPage(entry.path))[1];
    assert.doesNotMatch(front, /^version:/m, `${entry.name}: version belongs under metadata`);
    assert.match(front, /^metadata:\n {2}version: "\d{4}-\d{2}-\d{2}\.\d+"$/m,
      `${entry.name}: metadata.version is a quoted YYYY-MM-DD.N string`);
  }
});

test("versions are a date and a release number, ordered by both", () => {
  assert.deepEqual(parseVersion("2026-12-17.1"), [2026, 12, 17, 1]);
  for (const bad of [1, "1", "2026-12-17", "2026-12-17.0", "2026-12-17.01", "2026-13-01.1",
    "2026-12-32.1", "2026-1-07.1", "v2026-12-17.1", "2026-12-17.1.2"]) {
    assert.equal(parseVersion(bad), undefined, String(bad));
  }
  assert.ok(compareVersions("2026-12-17.10", "2026-12-17.9") > 0, "the release number is a number");
  assert.ok(compareVersions("2026-12-18.1", "2026-12-17.9") > 0);
  assert.equal(compareVersions("2026-12-17.2", "2026-12-17.2"), 0);
  assert.equal(nextVersion("2026-12-17.1", "2026-12-17"), "2026-12-17.2");
  assert.equal(nextVersion("2026-12-17.3", "2026-12-20"), "2026-12-20.1");
});

test("frontmatterVersion reads metadata.version and nothing else", () => {
  assert.equal(frontmatterVersion('---\nname: a\nmetadata:\n  version: "2026-12-17.3"\n---\n'), "2026-12-17.3");
  assert.equal(frontmatterVersion("---\nname: a\nmetadata:\n  version: 2026-12-17.4\n  other: x\n---\n"), "2026-12-17.4");
  assert.equal(frontmatterVersion("---\nname: a\nversion: 2026-12-17.1\n---\n"), undefined);
  assert.equal(frontmatterVersion("# no frontmatter\n"), undefined);
});

test("checkTree names a missing, malformed or disagreeing version", () => {
  const pages = {
    "/a/skill.md": '---\nname: a\nmetadata:\n  version: "2026-12-17.2"\n---\n',
    "/b/skill.md": "---\nname: b\n---\n",
    "/d/skill.md": '---\nname: d\nmetadata:\n  version: "1"\n---\n',
  };
  const problems = checkTree(
    { skills: [
      { name: "a", path: "/a/skill.md", version: "2026-12-17.1" },
      { name: "b", path: "/b/skill.md", version: "2026-12-17.1" },
      { name: "c", path: "/c/skill.md" },
      { name: "d", path: "/d/skill.md", version: 1 },
    ] },
    (path) => pages[path],
  );
  assert.equal(problems.length, 4, problems.join("\n"));
});

test("a changed skill must raise its version; unchanged, new or newly versioned ones pass", () => {
  const head = { skills: [
    { name: "same", path: "/s/same/skill.md", version: "2026-12-17.2" },
    { name: "edited", path: "/s/edited/skill.md", version: "2026-12-17.2" },
    { name: "bumped", path: "/s/bumped/skill.md", version: "2026-12-18.1" },
    { name: "down", path: "/s/down/skill.md", version: "2026-12-16.5" },
    { name: "brand-new", path: "/s/brand-new/skill.md", version: "2026-12-17.1" },
    { name: "first-versioned", path: "/s/first-versioned/skill.md", version: "2026-12-17.1" },
  ] };
  const base = { skills: [
    { name: "same", path: "/s/same/skill.md", version: "2026-12-17.2" },
    { name: "edited", path: "/s/edited/skill.md", version: "2026-12-17.2" },
    { name: "bumped", path: "/s/bumped/skill.md", version: "2026-12-17.2" },
    { name: "down", path: "/s/down/skill.md", version: "2026-12-17.1" },
    { name: "first-versioned", path: "/s/first-versioned/skill.md" },
  ] };
  const changedDirs = new Set(["/s/edited", "/s/bumped", "/s/brand-new", "/s/first-versioned"]);
  const problems = checkBumps(head, base, (dir) => changedDirs.has(dir));
  assert.equal(problems.length, 2, problems.join("\n"));
  assert.match(problems.join("\n"), /edited: \/s\/edited\/ changed but its version is still 2026-12-17\.2; set it to \d{4}-\d{2}-\d{2}\.\d+/);
  assert.match(problems.join("\n"), /down: version went down from 2026-12-17\.1 to 2026-12-16\.5/);
  assert.deepEqual(checkBumps(head, undefined, () => true), [], "no base index: nothing to compare");
});
