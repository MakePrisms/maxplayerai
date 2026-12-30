#!/usr/bin/env bash
#
# Assert the release workflow cannot publish by accident.
#
# The properties below are the reason the workflow is safe to merge before any trusted publisher is
# configured, and every one of them is a single edit away from being lost — moving a gate, adding a
# trigger, or copying an `npm publish` into another job. None of that breaks anything visibly: the
# workflow keeps working, and the next release is simply published from somewhere it should not have
# been. This script is what makes such an edit fail.
#
# ★ This checks the workflow's STRUCTURE, which is what can be checked without GitHub. It cannot
#   evaluate the `if:` expressions the way Actions does — observing the publish job actually skip on
#   a `workflow_dispatch` run is a separate, live confirmation, and RELEASE.md records it as the
#   remaining step before the first real tag.
#
# Usage:
#   ./scripts/verify-release-workflow.sh [path-to-workflow]

set -euo pipefail

WORKFLOW="${1:-.github/workflows/release.yml}"

die() { echo "verify-release-workflow: $*" >&2; exit 1; }

[ -f "$WORKFLOW" ] || die "no workflow at $WORKFLOW"
command -v node >/dev/null 2>&1 || die "node not found"

# ── No trigger a pull request can reach ─────────────────────────────────────────────────────────
# A `pull_request` trigger would let any fork's branch start the release workflow.
if grep -Eq '^\s*pull_request(_target)?\s*:' "$WORKFLOW"; then
    die "$WORKFLOW has a pull_request trigger — a pull request must not be able to start a release"
fi
echo "ok: no pull_request trigger"

# ── No credential in the tree ───────────────────────────────────────────────────────────────────
# The token belongs in repository secrets. `npm_` followed by a long token body is the shape of a
# real npm automation token; `//registry` with an auth line is the shape of a committed .npmrc.
if grep -Eq 'npm_[A-Za-z0-9]{30,}|_authToken\s*=' "$WORKFLOW"; then
    die "$WORKFLOW looks like it contains a literal npm credential"
fi
echo "ok: no credential literal in the workflow"

# ── No `run:` continues a plain scalar with a backslash ─────────────────────────────────────────
# A `run:` written as a plain scalar folds its newline into a space, so a trailing `\` reaches the
# shell as `\ ` — an escaped space, which joins onto the following word instead of continuing the
# line. The next argument silently gains a leading space. Nothing about the YAML looks wrong and the
# step runs; it just receives a path that cannot exist. That cost a full three-platform dry-run
# (30476367671), where the argument arrived as ` target/x86_64-unknown-linux-musl/release/maxplayer`.
# Every such command belongs in a `run: |` block.
#
# ★ actionlint is silent on this shape — it reports zero findings on the exact file that failed — so
#   this is not covered by the linting already in CI.
#
# Checked across every workflow, not only the release one: the mistake is not release-specific, and a
# guard that watches one file while the class recurs next door is a guard in name only.
#
# `- run:` on one line is as common as `run:` under its own `- name:`, so both forms are anchored. An
# expression that only allowed the second passed a broken workflow written in the first.
folded=$(grep -nE '^[[:space:]]*(-[[:space:]]+)?run:[[:space:]]*[^|>[:space:]].*\\[[:space:]]*$' \
    "$(dirname "$WORKFLOW")"/*.yml "$(dirname "$WORKFLOW")"/*.yaml 2>/dev/null || true)
if [ -n "$folded" ]; then
    echo "$folded" >&2
    die "a plain-scalar 'run:' is continued with a backslash (see above) — use 'run: |'"
fi
echo "ok: every backslash-continued run: is a block scalar"

# ── The one shipped artifact carries the whole surface, and it is asserted ──────────────────────
# Since #510 a release ships ONE binary per platform, built with `acp` so that the same artifact
# buys and sells. Both halves of that are checked, because losing either is invisible: a build that
# quietly dropped `acp` still compiles, packages, checksums and installs, and the first report is a
# seller whose `maxplayer seller` does not exist — on someone else's award.
#
# `--features wallet,acp` is the request; the verifier is the proof. Asserting only the first would
# pass a workflow whose verify step had been deleted, and asserting only the second would pass one
# that verifies a different build than it packages.
grep -qF -- '--features wallet,acp' "$WORKFLOW" \
    || die "$WORKFLOW does not build with 'wallet,acp' — the shipped binary would not carry the seller surface"

# The verifier script is checked for existence too. A workflow naming a script that is not there
# fails at the tag, after every build — and the `if:`-free step would be the last thing to run
# before packaging, so the artifact would already exist.
verifier="scripts/verify-seller-surface.sh"
grep -qF -- "$verifier" "$WORKFLOW" \
    || die "$WORKFLOW does not run $verifier — the shipped artifact would go out with its feature set unasserted"
[ -x "$verifier" ] \
    || die "$WORKFLOW runs $verifier, which is missing or not executable"

# The surface verifier — the #249 gate that holds every platform list (built, npm payloads, launcher
# pins and resolver) to one source. Named and executable for the same reason as the seller-surface
# one: a workflow calling a script that is not there fails at the tag, after every build.
surface_verifier="scripts/verify-release-surface.sh"
grep -qF -- "$surface_verifier" "$WORKFLOW" \
    || die "$WORKFLOW does not run $surface_verifier — a matrix↔published-set drift would be seen only at publish, after the release exists (#249)"
[ -x "$surface_verifier" ] \
    || die "$WORKFLOW runs $surface_verifier, which is missing or not executable"

# The website serves a copy of the stable release's skill pages. Without this step a release can ship
# pages that the site does not have, and nothing else notices.
grep -qF -- 'node web/app/scripts/stable-docs.mjs --check' "$WORKFLOW" \
    || die "$WORKFLOW does not run web/app/scripts/stable-docs.mjs --check — a stale docs copy would be released unnoticed"
[ -f web/app/scripts/stable-docs.mjs ] \
    || die "$WORKFLOW runs web/app/scripts/stable-docs.mjs, which is missing"

# The publish job's own helpers. Missing or not executable, the publish job would fail at the tag,
# after the release exists.
for helper in scripts/npm-publish-once.sh scripts/wait-npm-published.sh; do
    grep -qF -- "$helper" "$WORKFLOW" \
        || die "$WORKFLOW does not run $helper — this check is out of date with the publish job"
    [ -x "$helper" ] || die "$WORKFLOW runs $helper, which is missing or not executable"
done

# The release completeness gate names the asset stem. It is what stops a release publishing with a
# platform missing, and a stem that drifted from `maxplayer` would break every install URL and every
# npm payload extraction at once.
grep -qF -- 'maxplayer-$VERSION-$platform.tar.gz' "$WORKFLOW" \
    || die "$WORKFLOW's completeness gate does not name maxplayer-\$VERSION-\$platform.tar.gz — the asset stem every install and npm payload resolves"

# The retired second asset, asserted GONE rather than assumed. `install.sh` no longer constructs a
# `maxplayer-seller-*` name, so a workflow that started building one again would publish assets
# nothing installs — and the reverse mistake, a workflow still naming it while nothing builds it,
# is how the completeness gate above would fail every release.
if grep -q 'maxplayer-seller' "$WORKFLOW"; then
    die "$WORKFLOW still names a 'maxplayer-seller' asset — #510 collapsed the release to one binary named maxplayer"
fi
echo "ok: one artifact, built with wallet,acp and verified by $verifier"

# ── The privileged jobs are gated, and nothing else publishes ───────────────────────────────────
# Job boundaries are found by their two-space-indented keys rather than parsed as YAML, so that this
# check needs nothing installed. It fails closed: if the jobs cannot be located, it does not pass.
node - "$WORKFLOW" <<'NODE'
const fs = require("fs");
const nodePath = require("path");
const path = process.argv[2];
const lines = fs.readFileSync(path, "utf8").split("\n");

const jobsStart = lines.findIndex((l) => /^jobs:\s*$/.test(l));
if (jobsStart < 0) { console.error("could not find the jobs: block"); process.exit(1); }

// Collect each job's own lines, keyed by name.
const collectJobs = (jobLines) => {
  const found = new Map();
  let current = null;
  for (const line of jobLines) {
    const header = line.match(/^ {2}([A-Za-z][\w-]*):\s*$/);
    if (header) { current = header[1]; found.set(current, []); continue; }
    if (current) found.get(current).push(line);
  }
  return found;
};
const jobs = collectJobs(lines.slice(jobsStart + 1));
if (jobs.size === 0) { console.error("no jobs found — the file's shape is not what this check understands"); process.exit(1); }

const fail = (msg) => { console.error(msg); process.exit(1); };

// Anything that writes to the outside world has to be gated on a tag PUSH. Both halves matter: a
// workflow_dispatch can be aimed at a tag ref, so the ref type alone does not imply a push.
//
// `publish-images` is here because it pushes to GHCR: it is a third write to the outside world, and
// it arrived after this list was written. A publish path the list does not name is a publish path
// with no assertion that it is gated at all — which is the single edit this whole script exists to
// catch. Add any future one here in the same commit that adds the job.
for (const name of ["release", "publish", "build-images", "publish-images"]) {
  const body = jobs.get(name);
  if (!body) fail(`expected a '${name}' job — this check is out of date with the workflow`);
  const text = body.join("\n");
  const gate = text.match(/^ {4}if:(.*)$/m);
  if (!gate) fail(`job '${name}' has no if: gate, so it would run on every trigger`);
  const expr = gate[1];
  if (!expr.includes("github.event_name == 'push'")) {
    fail(`job '${name}' is not gated on a push event: a workflow_dispatch aimed at a tag would reach it`);
  }
  if (!expr.includes("github.ref_type == 'tag'")) {
    fail(`job '${name}' is not gated on a tag ref`);
  }
}

// `npm publish` may appear in exactly two jobs, and the second one is a deliberate exception whose
// fences are checked below. A copy in any THIRD job would be covered by no gate at all.
// A publish is `npm publish` itself or the release's wrapper around it (scripts/npm-publish-once.sh),
// on a line that runs something: comments and step names do not publish.
const isPublishCmd = (l) => !/^\s*(#|-?\s*name:)/.test(l) && /\bnpm publish\b|npm-publish-once\.sh/.test(l);
const PUBLISHING_JOBS = ["publish", "npm-probe"];
for (const [name, body] of jobs) {
  if (PUBLISHING_JOBS.includes(name)) continue;
  if (body.some(isPublishCmd)) fail(`job '${name}' publishes to npm — only the gated publish job and the fenced npm-probe job may publish`);
}
if (!jobs.get("publish").some(isPublishCmd)) {
  fail("the publish job does not publish to npm — this check is out of date with the workflow");
}

// ── The probe may publish, so what it CANNOT publish is the property ────────────────────────────
// The probe exists because npm scopes a trusted publisher to a workflow FILENAME: a credential probe
// living in its own workflow would exercise a publisher entry for that file, which is not the entry
// a release depends on. So it publishes from here, and every fence that keeps it from reaching a
// real version is asserted rather than trusted — an edit that removes one leaves a dispatch-triggered
// path to the registry that looks exactly like the one that was safe.
const probeBody = jobs.get("npm-probe");
if (probeBody) {
  const probeText = probeBody.join("\n");
  const probeGate = probeText.match(/^ {4}if:(.*)$/m);
  if (!probeGate) fail("job 'npm-probe' has no if: gate — it would run on a tag push, publishing a probe version during a real release");
  if (!probeGate[1].includes("github.event_name == 'workflow_dispatch'")) {
    fail("job 'npm-probe' is not gated on a workflow_dispatch — a tag push must never reach it");
  }
  // Without this half, an ordinary dry run — the thing this workflow is dispatched for most often —
  // would publish to the registry every time somebody exercised the build.
  if (!probeGate[1].includes("inputs.npm_probe_package != ''")) {
    fail("job 'npm-probe' does not require an explicitly named package — an ordinary dry run would publish");
  }

  const probeCode = probeBody.filter((l) => !/^\s*#/.test(l)).join("\n");

  // The version fence. `0.0.<n>` is a shape no release can name, which is what makes it safe rather
  // than a blocklist that has to keep up with what looks dangerous.
  if (!/0\.0\.\[0-9\]/.test(probeCode) || !probeCode.includes("may only publish 0.0.")) {
    fail("job 'npm-probe' has lost its 0.0.<n> version fence — it could publish over a version a release wants");
  }
  // The package fence. `type: choice` constrains the dispatch form, not the REST API.
  if (!probeCode.includes("only the @maxplayerai payload packages may be probed")) {
    fail("job 'npm-probe' has lost its package allow-list — a dispatch sent through the API names any package it likes");
  }
  // The launcher is the package users type. It must not be probeable at all: its dist-tags are how
  // `npx maxplayer` resolves, and the allow-list arm is what keeps it out.
  // Parsed, not matched against spellings (#1339 review L1): every admitting arm (`) ;;`) of the
  // `case "$PACKAGE"` may name only an exact '@maxplayerai/<p>' for a release platform — no
  // launcher, no glob, no other quoting, and no mint package (the mint ships only as release
  // archives; there is no npm package of it to probe).
  const platformNames = JSON.parse(fs.readFileSync(nodePath.join(nodePath.dirname(path), "..", "release-platforms.json"), "utf8")).map((e) => e.platform);
  const allowed = new Set(platformNames.map((p) => `'@maxplayerai/${p}'`));
  const caseBlock = probeCode.match(/case "\$PACKAGE" in([\s\S]*?)\besac\b/);
  if (!caseBlock) fail("job 'npm-probe' has no case \"$PACKAGE\" allow-list");
  const admitting = caseBlock[1].split("\n").filter((l) => /\)\s*;;\s*$/.test(l));
  if (admitting.length === 0) fail("job 'npm-probe' allow-list admits nothing — this check is out of date with the workflow");
  for (const arm of admitting) {
    for (const pat of arm.replace(/\)\s*;;\s*$/, "").split("|").map((x) => x.trim()).filter(Boolean)) {
      if (!allowed.has(pat)) fail(`job 'npm-probe' admits ${pat} — only the scoped payload packages of release platforms may be probed (never a launcher, never a glob)`);
    }
  }
  // Publishing under `latest` would repoint what a bare install of a payload package resolves.
  if (!probeCode.includes("--tag probe")) {
    fail("job 'npm-probe' does not publish under the 'probe' dist-tag — it would move 'latest'");
  }
  // No checkout: with no repository content in the job there is no path by which a real payload
  // package or the launcher could be published from it, whatever the inputs say.
  if (probeCode.includes("actions/checkout")) {
    fail("job 'npm-probe' checks out the repository — the probe must have no tree to publish from");
  }
}

// A probe in a workflow of its own would prove a DIFFERENT credential (npm matches the workflow
// filename), so a green run there would say nothing about the release path while looking like it
// did. Nothing else in .github/workflows may publish.
const workflowDir = nodePath.dirname(path);
for (const entry of fs.readdirSync(workflowDir)) {
  if (!/\.ya?ml$/.test(entry) || entry === nodePath.basename(path)) continue;
  const text = fs.readFileSync(nodePath.join(workflowDir, entry), "utf8");
  if (text.split("\n").some(isPublishCmd)) {
    fail(`${entry} publishes to npm — npm scopes a trusted publisher to a workflow filename, so publishing from any file but ${nodePath.basename(path)} exercises a credential no release uses`);
  }
}

// ── The publish job cannot skip quietly ─────────────────────────────────────────────────────────
// Authentication is npm trusted publishing (OIDC), so there is no secret to be empty and nothing to
// check for emptiness. The property that guard existed to protect is unchanged and still checked
// here: a publish that cannot happen must FAIL, never pass quietly. A silent skip is
// indistinguishable from a successful release, and stays that way until somebody tries to install
// what was never published.
//
// Under OIDC that property has two halves — the job must be able to authenticate at all, and
// nothing may swallow the failure when it cannot.
const publishBody = jobs.get("publish");

// Half one. Without `id-token: write` no OIDC token is minted, npm falls back to looking for a
// credential that no longer exists, and the job fails for a reason that reads like a registry
// problem. The permissions block is matched at its own indentation so that a permissions block
// belonging to some other job cannot satisfy this.
if (!/^ {4}permissions:\s*$/m.test(publishBody.join("\n")) ||
    !/^ {6}id-token:\s*write\s*$/m.test(publishBody.join("\n"))) {
  fail("the publish job does not request 'id-token: write' — trusted publishing has no token to exchange");
}

// Half two. Comment-only lines are dropped first: this half searches for shapes that would suppress
// a failure, and the prose around them necessarily describes those same shapes. A check that reads
// its own explanation is a check that fails on documentation.
const publishCode = publishBody.filter((l) => !/^\s*#/.test(l)).join("\n");

// An early return reports success for a job that published nothing — the exact shape the deleted
// token guard was careful NOT to have (it exited 1, not 0).
if (/\bexit\s+0\b/.test(publishCode)) {
  fail("the publish job can 'exit 0' early — a job that returns success without publishing is the silent skip");
}
// A step-level `if:` conditionally skips its step, and a skipped step is reported green. The job's
// one legitimate gate is the job-level `if:` checked above, at four spaces; step keys sit at eight.
if (/^ {8}if:/m.test(publishCode)) {
  fail("a step in the publish job carries an 'if:' — a skipped publish step is green, which is the silent skip");
}
// `continue-on-error` turns a failed publish into a passing job, which is the same failure wearing
// a different hat.
if (/continue-on-error/.test(publishCode)) {
  fail("the publish job uses 'continue-on-error' — a failed publish would be reported as a success");
}
// Nothing should be reaching for the retired token. Its presence means auth quietly went back to a
// secret, and with it the expiry that trusted publishing was adopted to remove.
if (/NODE_AUTH_TOKEN|secrets\.NPM_TOKEN/.test(publishCode)) {
  fail("the publish job still references an npm token — authentication is trusted publishing (OIDC)");
}

// ── #249: the surface gate runs in dry runs, and gates the release ──────────────────────────────
// The built-vs-published cross-check used to live only in the publish job — tag-gated, and reached
// after the release was already created — so a matrix↔published-set drift passed every dry run and
// was first seen on an un-createable release. It now lives in verify-surface, which release and
// publish depend on. Two properties keep that true: the job must NOT be gated back onto a tag (or it
// stops running in the dry run, which is the whole point), and the jobs that CREATE things must
// depend on it (or a red there stops nothing).
const surface = jobs.get("verify-surface");
if (!surface) {
  fail("no 'verify-surface' job — the built-vs-published cross-check would run only in publish (tag-only, after the release is created), which is #249");
}
const surfaceGate = surface.join("\n").match(/^ {4}if:(.*)$/m);
if (surfaceGate && (surfaceGate[1].includes("github.ref_type == 'tag'") || surfaceGate[1].includes("github.event_name == 'push'"))) {
  fail("job 'verify-surface' is gated on a tag/push — it must run on a workflow_dispatch dry run, or the drift it catches stays invisible until a real release");
}
for (const name of ["release", "publish"]) {
  const needs = jobs.get(name).join("\n").match(/^ {4}needs:(.*)$/m);
  if (!needs || !needs[1].includes("verify-surface")) {
    fail(`job '${name}' does not depend on verify-surface (needs:) — a surface drift the gate catches would not stop the ${name}`);
  }
}
if (!surface.join("\n").includes("verify-release-surface.sh")) {
  fail("job 'verify-surface' does not run scripts/verify-release-surface.sh — it would gate on nothing");
}


// ── The mint sidecar ships from the same tag, and protoc stays in its build job ─────────────────
// Agreed design (#merge-binaries, 2026-11-16): `maxplayer-mint` is a separate binary released with
// `maxplayer` — its own archives in the same SHA256SUMS (and, since the follow-up to #1341, no npm
// packages: `maxplayer mint install` fetches the archive), the same version — and `protoc` is a CI
// build dependency only. Each property is one edit away from being
// lost without anything going red, so each is asserted.
const mint = jobs.get("build-mint");
if (!mint) fail("no 'build-mint' job — the release would ship without the maxplayer-mint sidecar");
const mintCode = mint.filter((l) => !/^\s*#/.test(l)).join("\n");
if (!mintCode.includes("--manifest-path crates/maxplayer-mint/Cargo.toml")) {
  fail("job 'build-mint' does not build crates/maxplayer-mint — it would package something else");
}
// The release marker (`maxplayer-mint <v> (<sha> release)`): `maxplayer mint upgrade` replaces
// only binaries that carry it, so a mint built without it could never be upgraded, and the version
// check must demand it.
if (!/^\s+MINT_SIDECAR_BUILD: \$\{\{ github\.sha \}\} release\s*$/m.test(mintCode)) {
  fail("job 'build-mint' does not stamp MINT_SIDECAR_BUILD='<sha> release' — released mints would look like source builds to `maxplayer mint upgrade`");
}
if (!/^\s+MINT_RELEASE_MARKER: '1'\s*$/m.test(mintCode)) {
  fail("job 'build-mint' does not run verify-release-version.sh with MINT_RELEASE_MARKER=1 — a mint without the release marker would ship");
}
if (!mintCode.includes("needs.plan.outputs.matrix")) {
  fail("job 'build-mint' does not take its matrix from the plan (.github/release-platforms.json) — the mint could ship to a different platform set than maxplayer");
}
// Each verifier on the MINT binary (possibly after a backslash continuation), so a step pointed at
// the wrong artifact fails (#1339 review L2).
for (const verifier of ["verify-release-version.sh", "verify-static-artifact.sh", "package-release-asset.sh"]) {
  const re = new RegExp(verifier.replace(/\./g, "\\.") + String.raw`(?:[^\n]*\\\n)*[^\n]*"crates/maxplayer-mint/target/`);
  if (!re.test(mintCode)) {
    fail(`job 'build-mint' does not run scripts/${verifier} on crates/maxplayer-mint/target/… — the mint artifact would ship unchecked`);
  }
}
if (!/cargo build --manifest-path crates\/maxplayer-mint\/Cargo\.toml[^\n]*--locked/.test(mintCode)) {
  fail("job 'build-mint' does not build with --locked — the mint could ship dependencies its Cargo.lock never pinned");
}
if (!/otool -L "\$BIN" \| grep -Eq '\/opt\/homebrew\|\/usr\/local'/.test(mintCode)) {
  fail("job 'build-mint' lost its darwin otool check — a mint linking Homebrew protobuf would ship and not start on a clean mac");
}
if (!/cmp "dist\/\$ASSET" "dist-recheck\/\$ASSET"/.test(mintCode)) {
  fail("job 'build-mint' lost its deterministic-archive check");
}
if (/continue-on-error|\|\|\s*true/.test(mintCode) || /^\s+if:\s*(false|\$\{\{\s*false)/m.test(mintCode)) {
  fail("job 'build-mint' can swallow a failed step (continue-on-error, '|| true' or a disabled step)");
}
// darwin: the pinned official release zip (Homebrew builds protobuf from source on Intel macs). Order
// matters: download, check that same zip against its pinned sha256, and only then unpack it. Trailing
// comments are stripped so a commented-out command cannot satisfy this.
const mintCmds = mintCode.split("\n").map((l) => l.replace(/\s#.*$/, "")).join("\n");
if (!/apt-get install[^\n]*\bprotobuf-compiler\b/.test(mintCmds) ||
    !/curl [^\n]*-o "\$RUNNER_TEMP\/\$zip" \\\n[^\n]*github\.com\/protocolbuffers\/protobuf\/releases\/download\//.test(mintCmds)) {
  fail("job 'build-mint' does not install protoc on both linux and darwin — cdk's mint signatory cannot build without it");
}
if (!/github\.com\/protocolbuffers\/protobuf\/releases\/download\/[^\n]*\n\s*echo "\$sha  \$RUNNER_TEMP\/\$zip" \| shasum -a 256 -c -\s*\n\s*unzip [^\n]*"\$RUNNER_TEMP\/\$zip"/.test(mintCmds)) {
  fail("job 'build-mint' does not check the darwin protoc zip against its sha256 between downloading and unpacking it");
}
// protoc belongs to the mint build only. Anywhere else it would be a sign the root graph (which builds
// `maxplayer`) started needing it — the very leak the mint's own workspace exists to prevent.
for (const [name, body] of jobs) {
  if (name === "build-mint") continue;
  // Whole tokens only, comments stripped: "protocol" in a step name is not protoc.
  const code = body.filter((l) => !/^\s*#/.test(l)).map((l) => l.replace(/\s#.*$/, ""));
  if (code.some((l) => /\bprotoc\b|\bprotobuf(-compiler)?\b|setup-protoc/i.test(l))) {
    fail(`job '${name}' names protoc — only build-mint may; the maxplayer build must stay protoc-free`);
  }
}
for (const name of ["verify-surface", "release"]) {
  const needs = jobs.get(name).join("\n").match(/^ {4}needs:(.*)$/m);
  if (!needs || !/\bbuild-mint\b/.test(needs[1])) {
    fail(`job '${name}' does not depend on build-mint (needs:) — a failed mint build would not stop the ${name}`);
  }
}
const releaseCode = jobs.get("release").filter((l) => !/^\s*#/.test(l)).join("\n");
// The gate itself, not just the name: the constructed path, then a test of it that exits non-zero.
// `true || …` or a dropped `exit 1` would let a release go out without a platform's mint.
if (!releaseCode.includes('mint_asset="maxplayer-mint-$VERSION-$platform.tar.gz"') ||
    !/^\s*\[ -f "\$mint_asset" \] \|\| \{[^\n]*exit 1; \}\s*$/m.test(releaseCode)) {
  fail("the release completeness gate does not require maxplayer-mint-$VERSION-$platform.tar.gz — a release could publish without the mint for a platform");
}
// SHA256SUMS is what `maxplayer mint install` verifies the mint archive against, so it must be
// computed over every archive in dist (the mint's included) and attached to the release.
if (!/sha256sum -- \*\.tar\.gz > SHA256SUMS/.test(releaseCode) || !/gh release create[^\n]*dist\/\*\.tar\.gz[^\n]*dist\/SHA256SUMS/.test(releaseCode)) {
  fail("the release job no longer checksums every archive into SHA256SUMS and attaches both — `maxplayer mint install` would have nothing to verify the mint against");
}
// The mint ships ONLY as release archives (no npm packages since the follow-up to #1341): neither npm
// job may name a mint package, so `maxplayer`'s npm publishing is exactly what it was before #1339.
for (const name of ["publish", "npm-probe"]) {
  const body = jobs.get(name);
  if (!body) continue;
  const code = body.filter((l) => !/^\s*#/.test(l)).join("\n");
  if (/maxplayer-mint|npm\/mint-|@maxplayerai\/mint-/.test(code)) {
    fail(`job '${name}' names a mint npm package — the mint ships only as release archives (maxplayer-mint-<version>-<platform>.tar.gz + SHA256SUMS)`);
  }
}
console.log("ok: build-mint builds the sidecar on the release platform set, verified, gates verify-surface and release, and ships only as release archives");
console.log("ok: no release job but build-mint names protoc");

console.log("ok: verify-surface runs in dry runs and gates release and publish (the #249 fix)");

// The images must exist BEFORE anything irreversible names the version that pulls them. A seat's
// sandbox image ref is compiled in from CARGO_PKG_VERSION, so a published npm version whose image is
// missing can never be repaired — npm refuses to republish or reuse a version, and the binary cannot
// be pointed at an older image. The reverse failure is harmless: an image for a release that never
// shipped is inert and deletable.
//
// Asserted here rather than left to the comments on the jobs, because the ordering is expressible in
// two lines of `needs:` and a future edit that drops one would look like tidying.
const images = jobs.get("publish-images");
if (!images) {
  fail("no 'publish-images' job — a release would ship binaries whose compiled-in sandbox image ref points at nothing");
}
const imagesNeeds = images.join("\n").match(/^ {4}needs:(.*)$/m);
if (imagesNeeds && /\brelease\b/.test(imagesNeeds[1])) {
  fail("job 'publish-images' depends on 'release' — that is the order that cannot be undone: the Release and npm publish would land before the images exist, and an npm version can never be republished");
}
for (const name of ["release", "publish"]) {
  const needs = jobs.get(name).join("\n").match(/^ {4}needs:(.*)$/m);
  if (!needs || !needs[1].includes("publish-images")) {
    fail(`job '${name}' does not depend on publish-images (needs:) — a failed image publish would still ${name === "publish" ? "publish an npm version that can never be replaced" : "create a Release whose install line leads to a seat that refuses to boot"}`);
  }
}

// The images are BUILT next to the binaries and TAGGED after the checks, through two calls of one
// workflow. That split is only safe while three things hold: the early call writes no tag, the late
// call waits for everything that can fail, and a late call that did nothing cannot look like success.
const codeOf = (body) => body.filter((l) => !/^\s*#/.test(l)).join("\n");
const stageOf = (name) => (codeOf(jobs.get(name)).match(/^ {6}stage:\s*(\S+)\s*$/m) || [])[1];
if (stageOf("build-images") !== "build") {
  fail("job 'build-images' does not pass 'stage: build' — it would tag images before the binaries and the surface check have passed");
}
if (stageOf("publish-images") !== "tag") {
  fail("job 'publish-images' does not pass 'stage: tag' — it would rebuild the images, or tag nothing");
}
const imagesNeedsList = imagesNeeds ? imagesNeeds[1].replace(/[\[\]\s]/g, "").split(",") : [];
for (const dep of ["build", "verify-surface", "build-images"]) {
  if (!imagesNeedsList.includes(dep)) {
    fail(`job 'publish-images' does not depend on ${dep} (needs:) — ':v<version>' and ':latest' could move for a release that then fails`);
  }
}
if (!/SANDBOX_DIGEST: \$\{\{ needs\.publish-images\.outputs\.digest \}\}/.test(releaseCode) ||
    !/NETFILTER_DIGEST: \$\{\{ needs\.publish-images\.outputs\.netfilter_digest \}\}/.test(releaseCode) ||
    !/for digest in "\$SANDBOX_DIGEST" "\$NETFILTER_DIGEST"; do\n\s*\[\[ "\$digest" =~ \^sha256:\[0-9a-f\]\{64\}\$ \]\] \|\| \{[^\n]*exit 1; \}/.test(releaseCode)) {
  fail("the release job does not require both image digests from publish-images — a called workflow whose jobs were skipped is green, so the Release could go out with no images");
}

// The digest gate must be the release job's first step, unconditional, and its failure must stop the job.
if (!/^ {4}steps:\n {6}- name: Require the tagged sandbox images\n {8}env:/m.test(releaseCode)) {
  fail("the release job's first step is not an unconditional 'Require the tagged sandbox images' — the Release could be created before, or without, the image check");
}
if (/continue-on-error/.test(releaseCode)) {
  fail("the release job uses 'continue-on-error' — a failed image or completeness check would not stop the Release");
}

const imagePath = nodePath.join(nodePath.dirname(path), "publish-sandbox-image.yml");
const imageLines = fs.readFileSync(imagePath, "utf8").split("\n");
const imageJobs = collectJobs(imageLines.slice(imageLines.findIndex((l) => /^jobs:\s*$/.test(l)) + 1));
for (const name of ["build", "merge"]) {
  if (!imageJobs.has(name)) fail(`${imagePath} has no '${name}' job — this check is out of date with it`);
}
for (const [name, body] of imageJobs) {
  if (name !== "merge" && /imagetools create|docker (?:image )?(?:tag|push)|^\s*tags:\s/m.test(codeOf(body).replace(/^ {6}tags: \$\{\{ steps\.meta\.outputs\.tags \}\}$/m, ""))) {
    fail(`${imagePath}: job '${name}' writes an image tag — only 'merge' may, because 'build' runs before the release's checks`);
  }
}
const imagePushes = codeOf(imageJobs.get("build")).match(/^\s*outputs: type=image.*$/gm) || [];
if (imagePushes.length !== 2 || !imagePushes.every((l) => l.includes("push-by-digest=true"))) {
  fail(`${imagePath}: the build job must push exactly two images, both with push-by-digest=true`);
}
const MERGE_IF = "if: ${{ !cancelled() && needs.plan.result == 'success' && inputs.stage != 'build' && (needs.build.result == 'success' || inputs.stage == 'tag') }}";
if (!imageJobs.get("merge").includes(`    ${MERGE_IF}`)) {
  fail(`${imagePath}: the merge job's condition changed. It must skip 'stage: build' calls, run in 'stage: tag' calls although build is skipped there, and need a successful build otherwise. Expected: ${MERGE_IF}`);
}

for (const output of ["digest", "netfilter_digest"]) {
  if (!imageLines.includes(`        value: \${{ jobs.merge.outputs.${output} }}`)) {
    fail(`${imagePath}: the '${output}' output does not come from the merge job — the release gate would test something other than the tagged image`);
  }
}

console.log("ok: sandbox images are built by digest next to the binaries, and tagged only after the release checks pass");
console.log("ok: sandbox images are published before the Release and before npm, and neither can proceed without them");
console.log("ok: release, publish, build-images and publish-images are gated on a tag push");
console.log("ok: 'npm publish' appears only in the publish job and the fenced npm-probe job");
console.log("ok: npm-probe is dispatch-only, needs a named package, and can publish 0.0.<n> of a payload package only");
console.log("ok: no other workflow publishes to npm");
console.log("ok: the publish job requests id-token: write and has no silent-skip path");
NODE

echo "PASS: $WORKFLOW publishes no RELEASE without a pushed tag, cannot skip publishing quietly, and its one dispatch-triggered publish reaches nothing a release can name"
