/**
 * stable-docs/: the copy of the latest stable release's skill pages that the website serves
 * (scripts/stable-docs.mjs).
 *
 *   node --test web/app/test/stable-docs.test.mjs
 *
 * Node builtins only.
 */
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, extname, join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import { checkCopy, writeCopy } from "../scripts/stable-docs.mjs";
import { siteVersion } from "./site-version.mjs";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");   // web/app
const REPO = resolve(root, "..", "..");                             // repository root
const COPY = join(root, "stable-docs");

test("the copy is of the latest stable release", () => {
  assert.equal(readFileSync(join(COPY, "VERSION"), "utf8").trim(), siteVersion(REPO),
    "a stable bump runs `node web/app/scripts/stable-docs.mjs` (RELEASE.md, Website docs)");
});

test("the copy holds exactly the pages its index lists", () => {
  const index = JSON.parse(readFileSync(join(COPY, "skills", "index.json"), "utf8"));
  const pages = readdirSync(join(COPY, "skills"), { recursive: true }).filter((f) => extname(f) === ".md");
  assert.deepEqual(pages.map((f) => `/.well-known/skills/${f}`).sort(), index.skills.map(({ path }) => path).sort());
});

test("every skill link on the site leads to a released page", () => {
  const { redirects } = JSON.parse(readFileSync(join(root, "vercel.json"), "utf8"));
  const redirected = new Set(redirects.map(({ source }) => source));
  let links = 0;
  const broken = [];
  for (const dir of ["public", "src"]) {
    for (const rel of readdirSync(join(root, dir), { recursive: true })) {
      if (![".html", ".md", ".txt", ".ts", ".js", ".mjs", ".json"].includes(extname(rel)) || rel === "snapshot.json") continue;
      for (const [path] of readFileSync(join(root, dir, rel), "utf8").matchAll(/\/\.well-known\/skills\/[\w-]+\/skill\.md/g)) {
        links += 1;
        if (!redirected.has(path) && !existsSync(join(COPY, path.replace("/.well-known/", "")))) broken.push(`${dir}/${rel}: ${path}`);
      }
    }
  }
  assert.ok(links > 20, `only ${links} links found; the scan is broken`);
  assert.deepEqual(broken, [], "link a new skill page from the site in the stable release that ships it");
});

// --- the script, on a small repository of its own -----------------------------

function fixture(t, version) {
  const repo = mkdtempSync(join(tmpdir(), "stable-docs-"));
  t.after(() => rmSync(repo, { recursive: true, force: true }));
  const put = (rel, text) => {
    mkdirSync(dirname(join(repo, rel)), { recursive: true });
    writeFileSync(join(repo, rel), text);
  };
  const git = (...args) => execFileSync("git", ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgSign=false", "-c", "tag.gpgSign=false", ...args], { cwd: repo, stdio: "pipe" });
  put("Cargo.toml", `version = "${version}"\n`);
  put("web/app/.well-known/skills/index.json", "{}\n");
  put("web/app/.well-known/skills/a/skill.md", "one\n");
  const copied = (rel) => readFileSync(join(repo, "web/app/stable-docs", rel), "utf8");
  return { repo, put, git, copied };
}

test("a stable tree copies its pages, and the check then passes until either side changes", (t) => {
  const { repo, put, copied } = fixture(t, "1.2.0");
  put("web/app/stable-docs/skills/gone/skill.md", "a page the release no longer has\n");
  assert.equal(writeCopy(repo), "1.2.0");
  assert.equal(copied("VERSION"), "1.2.0\n");
  assert.equal(copied("skills/a/skill.md"), "one\n");
  assert.deepEqual(checkCopy(repo), [], "the removed page is gone from the copy");

  put("web/app/.well-known/skills/a/skill.md", "two\n");
  assert.deepEqual(checkCopy(repo), ["a/skill.md differs"], "a page edited after the copy");
  writeCopy(repo);
  put("web/app/.well-known/skills/b/skill.md", "new\n");
  assert.deepEqual(checkCopy(repo), ["b/skill.md is missing from the copy"]);
  writeCopy(repo);
  put("web/app/stable-docs/skills/c/skill.md", "by hand\n");
  assert.deepEqual(checkCopy(repo), ["c/skill.md is in the copy but not in the source"]);
  writeCopy(repo);
  put("Cargo.toml", 'version = "1.2.1"\n');
  assert.deepEqual(checkCopy(repo), ["VERSION is 1.2.0, Cargo.toml is 1.2.1"]);
});

test("--from copies the tag's pages, not the working tree's", (t) => {
  const { repo, put, git, copied } = fixture(t, "1.2.0");
  git("init", "-q");
  git("add", "-A");
  git("commit", "-qm", "release");
  git("tag", "v1.2.0");
  put("web/app/.well-known/skills/a/skill.md", "unreleased\n");
  put("Cargo.toml", 'version = "1.3.0-rc1"\n');
  assert.equal(writeCopy(repo, "v1.2.0"), "1.2.0");
  assert.equal(copied("VERSION"), "1.2.0\n");
  assert.equal(copied("skills/a/skill.md"), "one\n");
});

test("a prerelease, or a tag that does not exist, writes nothing", (t) => {
  const { repo, git } = fixture(t, "1.3.0-rc1");
  git("init", "-q");
  assert.throws(() => writeCopy(repo), /not a stable release/);
  for (const tag of ["v1.3.0-rc1", "1.2.0", "main"]) assert.throws(() => writeCopy(repo, tag), /not a (stable release|version)/, tag);
  assert.throws(() => writeCopy(repo, "v9.9.9"));
  assert.ok(!existsSync(join(repo, "web/app/stable-docs")));
});
