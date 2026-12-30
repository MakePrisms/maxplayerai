//! Contextual delivery diffs. The baseline comes only from the authenticated offer.
use super::*;
use std::io::Write;

struct Requests {
    context: Value,
    changes: Vec<Value>,
    file: std::fs::File,
    ranges: Vec<std::ops::Range<usize>>,
    offset: usize,
    model: String,
    deadline: std::time::Instant,
}
impl Requests {
    fn state(&self, changes: &[Value]) -> Result<Vec<u8>, String> {
        serde_json::to_vec(&json!({"format":"maxplayer-contextual-diff-v1", "context":self.context,
            "changes":changes, "scope":"Security screening of changes against the pinned baseline, not unchanged files. Requests are independent; cross-request interactions may be missed."}))
            .map_err(|_| "invalid_input".into())
    }
    fn flush(&mut self) -> Result<(), String> {
        if std::time::Instant::now() >= self.deadline {
            return Err("input_unavailable".into());
        }
        let body = provider_body(&self.state(&self.changes)?, &self.model)?;
        self.file
            .write_all(&body)
            .map_err(|_| "input_unavailable")?;
        self.ranges.push(self.offset..self.offset + body.len());
        self.offset += body.len();
        self.changes.clear();
        Ok(())
    }
    fn flush_rest(&mut self) -> Result<(), String> {
        if !self.changes.is_empty() || self.ranges.is_empty() {
            self.flush()?;
        }
        Ok(())
    }
    fn add(&mut self, value: Value) -> Result<(), String> {
        if std::time::Instant::now() >= self.deadline {
            return Err("input_unavailable".into());
        }
        self.changes.push(value.clone());
        if self.state(&self.changes)?.len() <= 24 * 1024 {
            return Ok(());
        }
        self.changes.pop();
        if !self.changes.is_empty() {
            self.flush()?;
        }
        if self.state(std::slice::from_ref(&value))?.len() <= 24 * 1024 {
            self.changes.push(value);
            return Ok(());
        }
        // Oversized hunks (including single long lines): retain paths, modes and hunk
        // coordinates on every piece. Prefer a line boundary, then a UTF-8 boundary.
        let text = value["patch"].as_str().ok_or("input_too_large")?;
        if text.len() < 2 {
            return Err("input_too_large".into());
        }
        let mut cut = text.len() / 2;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        if let Some(line) = text[..cut].rfind('\n') {
            if line > 0 {
                cut = line + 1;
            }
        }
        if cut == 0 {
            return Err("input_too_large".into());
        }
        let start = value["hunk_byte_offset"].as_u64().unwrap_or(0);
        for (offset, part) in [(0, &text[..cut]), (cut, &text[cut..])] {
            let mut piece = value.clone();
            piece["patch"] = json!(part);
            piece["hunk_byte_offset"] = json!(start + offset as u64);
            piece["partial_hunk"] = json!(true);
            self.add(piece)?;
        }
        Ok(())
    }
}

pub(super) fn plan(
    path: &Path,
    commit: &str,
    base: Option<&str>,
    task: &str,
    subject: &Subject,
    model: &str,
    deadline: std::time::Instant,
) -> Result<Plan, String> {
    plan_with_inputs(path, commit, base, &[], task, subject, model, deadline)
}

/// [`plan`] for a job whose authenticated task carries buyer input files. `inputs` comes only from
/// the buyer-authored task content bound to the signed offer (`resolve_offer`), never from the
/// delivery. A delivered file the buyer itself supplied, at the same path, byte for byte, is not the
/// seller's change and is left out of the diff (see [`unchanged_inputs`]); anything else, a changed
/// or re-moded input included, is reviewed as usual.
#[allow(clippy::too_many_arguments)]
pub(super) fn plan_with_inputs(
    path: &Path,
    commit: &str,
    base: Option<&str>,
    inputs: &[crate::private_content::Attachment],
    task: &str,
    subject: &Subject,
    model: &str,
    deadline: std::time::Instant,
) -> Result<Plan, String> {
    let repo = git2::Repository::open_bare(path).map_err(|_| "input_unavailable")?;
    let diff = verified_diff(&repo, commit, base)?;
    let skip = unchanged_inputs(&repo, &diff, inputs, deadline)?;
    let mut context =
        json!({"task":task,"subject":subject,"base_commit":base,"delivered_commit":commit});
    if !skip.is_empty() {
        context["unchanged_buyer_inputs"] = json!(skip.len());
    }
    let mut requests = Requests {
        context,
        changes: vec![],
        file: private_spool()?,
        ranges: vec![],
        offset: 0,
        model: model.into(),
        deadline,
    };
    if requests.state(&[])?.len() > 24 * 1024 {
        return Err("input_too_large".into());
    }
    let mut assets = GitAssets::default();
    add_changes(&repo, &diff, &mut requests, None, &skip, Some(&mut assets), deadline)?;
    if !requests.changes.is_empty() || requests.ranges.is_empty() {
        requests.flush()?;
    }
    let mut plan = Plan::prepared(requests.file, requests.ranges, model, deadline)?;
    if !assets.paths.is_empty() || assets.coverage != AssetCoverage::default() {
        plan.coverage = Some(assets.coverage);
        plan.media = assets.media;
        plan.unscreened_paths = assets.paths;
    }
    Ok(plan)
}

pub(super) fn verified_diff<'a>(
    repo: &'a git2::Repository,
    commit: &str,
    base: Option<&str>,
) -> Result<git2::Diff<'a>, String> {
    crate::private_content::repositories::check_object_quotas(repo)
        .map_err(|_| "input_too_large")?;
    let oid = git2::Oid::from_str(commit).map_err(|_| "invalid_subject")?;
    verify_object(repo, oid, git2::ObjectType::Commit)?;
    let tip = repo.find_commit(oid).map_err(|_| "input_unavailable")?;
    let tree = tip.tree().map_err(|_| "input_unavailable")?;
    verify_object(repo, tree.id(), git2::ObjectType::Tree)?;
    let baseline = match base {
        Some(base) => {
            let id = git2::Oid::from_str(base).map_err(|_| "invalid_subject")?;
            verify_object(repo, id, git2::ObjectType::Commit)?;
            if oid != id
                && !repo
                    .graph_descendant_of(oid, id)
                    .map_err(|_| "input_unavailable")?
            {
                return Err("input_integrity".into());
            }
            let tree = repo
                .find_commit(id)
                .and_then(|c| c.tree())
                .map_err(|_| "input_unavailable")?;
            verify_object(repo, tree.id(), git2::ObjectType::Tree)?;
            Some(tree)
        }
        None => None, // New artifact job: compare with the empty tree, never a seller-chosen parent.
    };
    let mut options = git2::DiffOptions::new();
    // Do not let repository attributes suppress text from the security review.
    // Inspect both sides before asking libgit2 for a text patch.
    options.context_lines(3).force_text(true);
    let diff = repo
        .diff_tree_to_tree(baseline.as_ref(), Some(&tree), Some(&mut options))
        .map_err(|_| "input_unavailable")?;
    Ok(diff)
}

/// Indices of the deltas in `diff` that ADD a buyer input exactly as the buyer supplied it: the
/// path is a manifest path, the mode is a plain file (`0o100644`, what every input is snapshotted
/// as), and the blob's size and SHA-256 equal the manifest's. The manifest is authenticated buyer
/// content, so a seller cannot widen this set: hiding a file needs its exact bytes at its exact
/// path, which is the buyer's own input. A modified or deleted input, an input moved to another
/// path or made executable, and every other file stay in the diff.
pub(super) fn unchanged_inputs(
    repo: &git2::Repository,
    diff: &git2::Diff<'_>,
    inputs: &[crate::private_content::Attachment],
    deadline: std::time::Instant,
) -> Result<std::collections::BTreeSet<usize>, String> {
    use sha2::{Digest, Sha256};
    let mut skip = std::collections::BTreeSet::new();
    if inputs.is_empty() {
        return Ok(skip);
    }
    let odb = repo.odb().map_err(|_| "input_unavailable")?;
    for (i, delta) in diff.deltas().enumerate() {
        // Same deadline as `add_changes`: this pass hashes blobs too.
        if std::time::Instant::now() >= deadline {
            return Err("input_unavailable".into());
        }
        let new = delta.new_file();
        if delta.status() != git2::Delta::Added
            || new.mode() != git2::FileMode::Blob
            || new.id().is_zero()
        {
            continue;
        }
        let Some(path) = new.path().and_then(Path::to_str) else {
            continue;
        };
        let Some(input) = inputs.iter().find(|input| input.path == path) else {
            continue;
        };
        let (len, kind) = odb
            .read_header(new.id())
            .map_err(|_| "input_unavailable")?;
        if kind != git2::ObjectType::Blob || len as u64 != input.size_bytes {
            continue;
        }
        verify_object(repo, new.id(), git2::ObjectType::Blob)?;
        let blob = repo.find_blob(new.id()).map_err(|_| "input_unavailable")?;
        if hex::encode(Sha256::digest(blob.content())) == input.sha256 {
            skip.insert(i);
        }
    }
    Ok(skip)
}

#[derive(Default)]
struct GitAssets {
    coverage: AssetCoverage,
    paths: Vec<String>,
    media: Vec<assets::Media>,
    retained: usize,
}

impl GitAssets {
    fn add(&mut self, file: &git2::DiffFile<'_>, bytes: &[u8], side: &str, requests: &Requests) -> Result<Value, String> {
        let path = file.path().and_then(Path::to_str).ok_or("unsupported_input")?;
        self.add_bytes(path,file.mode()==git2::FileMode::BlobExecutable,file.id(),bytes,side,requests)
    }
    fn add_bytes(&mut self, path:&str, executable:bool, oid:git2::Oid, bytes:&[u8], side:&str, requests:&Requests)->Result<Value,String>{
        let side = if side == "old" { FileSide::Old } else { FileSide::New };
        let failure = |code: String, reason| match code.as_str() {
            "unsupported_input" => FileIssue::snapshot(path, side, reason),
            "pdf_encryption" => FileIssue::snapshot(path, side, FileReason::PdfEncryption),
            "input_too_large" => FileIssue::snapshot(path, side, FileReason::ReviewLimit),
            _ => code, // Never turn infrastructure failures into permanent input errors.
        };
        let mut info = json!({"oid":oid.to_string()});
        let paths = if let Some(mime) = assets::git_mime(bytes) {
            let context = json!({"git":requests.context, "path":path, "side":side, "mime":mime});
            let media = assets::Media::git(bytes, &mime, context, requests.deadline)
                .map_err(|code| failure(code, if mime == "application/pdf" {
                    FileReason::PdfUnreadable
                } else {
                    FileReason::ImageUnreadable
                }))?;
            self.retained += media.size();
            if self.retained > 32 * 1024 * 1024 {
                return Err(FileIssue::snapshot(path, side, FileReason::ReviewLimit));
            }
            info["screened"] = media.manifest();
            self.media.push(media);
            &mut self.coverage.screened
        } else if fonts::recognized(bytes) {
            fonts::validate(bytes, requests.deadline).map_err(|code| failure(code, FileReason::FontInvalid))?;
            info["validated"] = json!("ots");
            &mut self.coverage.validated
        } else {
            info["binary_unscreened"] = json!(true);
            &mut self.paths
        };
        if paths.last().map(String::as_str) != Some(path) {
            paths.push(path.to_owned());
        }
        if executable && self.paths.last().map(String::as_str) != Some(path) {
            info["executable_not_reviewed"] = json!(true);
            self.paths.push(path.to_owned());
        }
        if serde_json::to_vec(&(&self.coverage, &self.paths)).map_err(|_| "invalid_input")?.len()
            > crate::review::MAX_REVIEW_BYTES / 2
        {
            return Err(FileIssue::snapshot(path, side, FileReason::ReviewLimit));
        }
        Ok(info)
    }
}

/// Only job deliveries have a signed partial-review lane. Team roots also have
/// no parent, so never infer permission from the absence of a baseline.
fn add_changes(
    repo: &git2::Repository,
    diff: &git2::Diff<'_>,
    requests: &mut Requests,
    against: Option<&str>,
    skip: &std::collections::BTreeSet<usize>,
    mut assets: Option<&mut GitAssets>,
    deadline: std::time::Instant,
) -> Result<(), String> {
    for (i, delta) in diff.deltas().enumerate() {
        if std::time::Instant::now() >= deadline {
            return Err("input_unavailable".into());
        }
        if skip.contains(&i) {
            continue;
        }
        let mut binary = [false; 2];
        let files = [delta.old_file(), delta.new_file()];
        for (side, file) in files.iter().enumerate() {
            if file.id().is_zero() {
                continue;
            }
            let path = file
                .path()
                .and_then(Path::to_str)
                .ok_or("unsupported_input")?;
            crate::private_content::validate_path(path).map_err(|_| "unsupported_input")?;
            if path.len() > 4096 {
                return Err("unsupported_input".into());
            }
            let issue = |reason| FileIssue::snapshot(path, if side == 0 { FileSide::Old } else { FileSide::New }, reason);
            match file.mode() {
                git2::FileMode::Blob | git2::FileMode::BlobExecutable => {}
                git2::FileMode::Link if assets.is_some() => return Err(issue(FileReason::Symlink)),
                git2::FileMode::Commit if assets.is_some() => return Err(issue(FileReason::Submodule)),
                _ => return Err("unsupported_input".into()),
            }
            let (len, _) = repo
                .odb()
                .and_then(|o| o.read_header(file.id()))
                .map_err(|_| "input_unavailable")?;
            if len > crate::private_content::MAX_FILE_BYTES as usize {
                return Err(if assets.is_some() { issue(FileReason::ReviewLimit) } else { "input_too_large".into() });
            }
            verify_object(repo, file.id(), git2::ObjectType::Blob)?;
            let blob = repo.find_blob(file.id()).map_err(|_| "input_unavailable")?;
            if (assets.is_some() && (assets::git_mime(blob.content()).is_some() || fonts::recognized(blob.content())))
                || blob.is_binary()
                || blob.content().contains(&0)
                || std::str::from_utf8(blob.content()).is_err()
            {
                if assets.is_none() {
                    return Err("unsupported_input".into());
                }
                binary[side] = true;
            }
        }
        let mut header = json!({"status":format!("{:?}",delta.status()),"old_path":delta.old_file().path().and_then(Path::to_str),"new_path":delta.new_file().path().and_then(Path::to_str),"old_mode":i32::from(delta.old_file().mode()),"new_mode":i32::from(delta.new_file().mode())});
        if let Some(parent) = against {
            header["against_parent"] = json!(parent);
        }
        if binary.contains(&true) {
            let assets = assets.as_deref_mut().ok_or("unsupported_input")?;
            // Include verified IDs and omitted sides in the hashed provider state.
            // Never pass a binary through the forced-text patcher.
            for (side, file) in files.iter().enumerate() {
                if file.id().is_zero() {
                    continue;
                }
                let key = ["old", "new"][side];
                if binary[side] {
                    let blob = repo.find_blob(file.id()).map_err(|_| "input_unavailable")?;
                    header[key] = assets.add(file, blob.content(), key, requests)?;
                } else {
                    header[key] = json!({"oid":file.id().to_string()});
                    // A binary-to-text replacement (or vice versa) must still screen
                    // the entire text side.
                    let blob = repo.find_blob(file.id()).map_err(|_| "input_unavailable")?;
                    header["text_side"] = json!(key);
                    header["patch"] = json!(std::str::from_utf8(blob.content()).map_err(|_| "unsupported_input")?);
                }
            }
            requests.add(header)?;
            continue;
        }
        let patch = git2::Patch::from_diff(diff, i).map_err(|_| "input_unavailable")?;
        if let Some(patch) = patch {
            if patch.num_hunks() == 0 {
                requests.add(header.clone())?;
            }
            for h in 0..patch.num_hunks() {
                let (hunk, count) = patch.hunk(h).map_err(|_| "input_unavailable")?;
                let mut text = String::new();
                for n in 0..count {
                    let line = patch.line_in_hunk(h, n).map_err(|_| "input_unavailable")?;
                    if matches!(line.origin(), '+' | '-' | ' ') {
                        text.push(line.origin());
                    }
                    text.push_str(
                        std::str::from_utf8(line.content()).map_err(|_| "unsupported_input")?,
                    );
                }
                let mut change = header.clone();
                change["hunk"] =
                    json!(std::str::from_utf8(hunk.header()).map_err(|_| "unsupported_input")?);
                change["patch"] = json!(text);
                requests.add(change)?;
            }
        } else {
            requests.add(header)?;
        }
    }
    Ok(())
}

/// A team commit (docs/specs/maxplayer-team.md §5): raw header and message first, then the
/// commit's tree against EVERY parent (empty tree for a root, or for a parent missing at the
/// shallow boundary), so a merge is never classified against one chosen side only.
pub(super) fn team_plan(
    path: &Path,
    commit: &str,
    subject: &Subject,
    model: &str,
    deadline: std::time::Instant,
) -> Result<Plan, String> {
    let repo = git2::Repository::open_bare(path).map_err(|_| "input_unavailable")?;
    crate::private_content::repositories::check_object_quotas(&repo)
        .map_err(|_| "input_too_large")?;
    let oid = git2::Oid::from_str(commit).map_err(|_| "invalid_subject")?;
    verify_object(&repo, oid, git2::ObjectType::Commit)?;
    let tip = repo.find_commit(oid).map_err(|_| "input_unavailable")?;
    let tree = tip.tree().map_err(|_| "input_unavailable")?;
    verify_object(&repo, tree.id(), git2::ObjectType::Tree)?;
    // The raw object, not the parsed message: libgit2 cuts a message at its first NUL.
    let odb = repo.odb().map_err(|_| "input_unavailable")?;
    let raw = odb.read(oid).map_err(|_| "input_unavailable")?;
    if raw.data().contains(&0) {
        return Err("unsupported_input".into());
    }
    let header = std::str::from_utf8(tip.raw_header_bytes()).map_err(|_| "unsupported_input")?;
    let message = std::str::from_utf8(tip.message_raw_bytes()).map_err(|_| "unsupported_input")?;
    let mut requests = Requests {
        context: json!({"subject":subject,"team_commit":commit}),
        changes: vec![],
        file: private_spool()?,
        ranges: vec![],
        offset: 0,
        model: model.into(),
        deadline,
    };
    if requests.state(&[])?.len() > 24 * 1024 {
        return Err("input_too_large".into());
    }
    requests.add(json!({"commit_header_and_message":true,"patch":format!("{header}\n{message}")}))?;
    let mut options = git2::DiffOptions::new();
    options.context_lines(3).force_text(true);
    let mut bases: Vec<(Option<git2::Tree<'_>>, Option<String>)> = Vec::new();
    for parent in tip.parent_ids() {
        // A parent outside the fetched depth is absent: review against the empty tree.
        let base = match repo.find_commit(parent) {
            Ok(p) => {
                verify_object(&repo, parent, git2::ObjectType::Commit)?;
                let t = p.tree().map_err(|_| "input_unavailable")?;
                verify_object(&repo, t.id(), git2::ObjectType::Tree)?;
                Some(t)
            }
            Err(_) => None,
        };
        bases.push((base, Some(parent.to_string())));
    }
    if bases.is_empty() {
        bases.push((None, None));
    }
    for (base, parent) in &bases {
        let diff = repo
            .diff_tree_to_tree(base.as_ref(), Some(&tree), Some(&mut options))
            .map_err(|_| "input_unavailable")?;
        add_changes(&repo, &diff, &mut requests, parent.as_deref(), &Default::default(), None, deadline)?;
    }
    requests.flush_rest()?;
    Plan::prepared(requests.file, requests.ranges, model, deadline)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn relay_plan(
    relay: &str,
    url: &str,
    branch: &str,
    commit: &str,
    base: Option<&str>,
    inputs: &[crate::private_content::Attachment],
    task: &str,
    subject: &Subject,
    model: &str,
    keys: &Keys,
    deadline: std::time::Instant,
) -> Result<Plan, String> {
    let scratch=fetch_delivery(relay,url,branch,commit,keys,deadline)?;
    plan_with_inputs(&scratch.0, commit, base, inputs, task, subject, model, deadline)
}

pub(super) fn fetch_delivery(
    relay: &str,
    url: &str,
    branch: &str,
    commit: &str,
    keys: &Keys,
    deadline: std::time::Instant,
) -> Result<ReviewScratch, String> {
    validate_git_destination(relay, url)?;
    let source = review_source_ref(branch)?;
    let scratch = ReviewScratch::new()?;
    let repo = git2::Repository::init_bare(&scratch.0).map_err(|_| "input_unavailable")?;
    let header = crate::git_transport::nip98_authorization_header_with_keys(url, keys, None, None)
        .map_err(|_| "input_unavailable")?;
    crate::git_transport::fetch_review_ref(
        &repo,
        url,
        &format!("+{source}:refs/review/delivery"),
        header,
        MAX_GIT_FETCH_BYTES,
        deadline,
    )
    .map_err(|_| "input_unavailable")?;
    verify_fetched_tip(&repo, commit)?;
    Ok(scratch)
}

// Never re-read a mutable repository after scanning. Only the retained,
// scanned new-side payloads can enter format decoding or provider input.
pub(super) fn scanned_plan<'a>(
    files: impl Iterator<Item = (&'a str, i32, &'a [u8])>,
    task: &str,
    subject: &Subject,
    model: &str,
    deadline: std::time::Instant,
) -> Result<Plan, String> {
    let mut requests = Requests {
        context: json!({"task":task,"subject":subject,"scope":"complete scanned new-side files only"}),
        changes: vec![],
        file: private_spool()?,
        ranges: vec![],
        offset: 0,
        model: model.into(),
        deadline,
    };
    if requests.state(&[])?.len() > 24 * 1024 {
        return Err("input_too_large".into());
    }
    let mut assets = GitAssets::default();
    for (path, mode, bytes) in files {
        if std::time::Instant::now() >= deadline {
            return Err("input_unavailable".into());
        }
        let mut entry = json!({"new_path":path,"new_mode":mode});
        if subject.commit.is_some()
            && (assets::git_mime(bytes).is_some()
                || fonts::recognized(bytes)
                || bytes.contains(&0)
                || std::str::from_utf8(bytes).is_err())
        {
            let oid = git2::Oid::hash_object(git2::ObjectType::Blob, bytes)
                .map_err(|_| "input_integrity")?;
            entry["new"] =
                assets.add_bytes(path, mode == 0o100755, oid, bytes, "new", &requests)?;
        } else {
            entry["patch"] = json!(std::str::from_utf8(bytes).map_err(|_| "unsupported_input")?);
        }
        requests.add(entry)?;
    }
    requests.flush_rest()?;
    let mut plan = Plan::prepared(requests.file, requests.ranges, model, deadline)?;
    if subject.commit.is_some() {
        plan.coverage = Some(assets.coverage);
    }
    plan.media = assets.media;
    plan.unscreened_paths = assets.paths;
    Ok(plan)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn commit(
        repo: &git2::Repository,
        files: &[(&str, &[u8], i32)],
        parent: Option<git2::Oid>,
    ) -> git2::Oid {
        let mut builder = repo.treebuilder(None).unwrap();
        for (name, bytes, mode) in files {
            builder
                .insert(name, repo.blob(bytes).unwrap(), *mode)
                .unwrap();
        }
        let tree = repo.find_tree(builder.write().unwrap()).unwrap();
        let sig = git2::Signature::now("test", "test@example.test").unwrap();
        let parent = parent.map(|p| repo.find_commit(p).unwrap());
        repo.commit(
            None,
            &sig,
            &sig,
            "test",
            &tree,
            &parent.iter().collect::<Vec<_>>(),
        )
        .unwrap()
    }
    fn states(plan: &Plan) -> Vec<Value> {
        (0..plan.batch_count())
            .map(|i| {
                let body: Value = serde_json::from_slice(&plan.body(i).unwrap()).unwrap();
                serde_json::from_str(body["state"].as_str().unwrap()).unwrap()
            })
            .collect()
    }
    fn input(path: &str, bytes: &[u8]) -> crate::private_content::Attachment {
        use sha2::{Digest, Sha256};
        crate::private_content::Attachment {
            repo_id: "a".repeat(64),
            commit_oid: "b".repeat(40),
            path: path.into(),
            size_bytes: bytes.len() as u64,
            sha256: hex::encode(Sha256::digest(bytes)),
        }
    }
    fn plan_inputs(
        dir: &Path,
        tip: git2::Oid,
        base: Option<git2::Oid>,
        inputs: &[crate::private_content::Attachment],
    ) -> Result<Plan, String> {
        plan_with_inputs(
            dir,
            &tip.to_string(),
            base.map(|b| b.to_string()).as_deref(),
            inputs,
            "task",
            &super::super::tests::subject(),
            "model",
            std::time::Instant::now() + WINDOW,
        )
    }
    const TAR: &[u8] = b"repo/\0\0\0binary tar bytes\xff";
    #[test]
    fn an_unchanged_binary_buyer_input_is_left_out_of_an_artifact_job_diff() {
        // The incident: an inputs-only job has no base, so the delivery is diffed against the empty
        // tree, and the buyer's own repo.tar used to fail the review as a "changed binary".
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let tip = commit(
            &repo,
            &[
                ("repo.tar", TAR, 0o100644),
                ("REPORT.md", b"SELLER_TEXT\n", 0o100644),
            ],
            None,
        );
        assert_eq!(plan_inputs(dir.path(), tip, None, &[]).unwrap().unscreened_paths, ["repo.tar"]);
        let p = plan_inputs(dir.path(), tip, None, &[input("repo.tar", TAR)]).unwrap();
        let text = serde_json::to_string(&states(&p)).unwrap();
        assert!(text.contains("+SELLER_TEXT"), "the seller's own file is still reviewed: {text}");
        assert!(!text.contains("repo.tar"), "{text}");
        assert_eq!(states(&p)[0]["context"]["unchanged_buyer_inputs"], 1);
    }
    #[test]
    fn a_buyer_input_the_seller_changed_moved_or_made_executable_is_still_reviewed() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let inputs = [input("repo.tar", TAR), input("notes.txt", b"BUYER_NOTE\n")];
        // Changed bytes at the input path: the seller's file, not the buyer's.
        let changed = commit(&repo, &[("repo.tar", b"\0tampered", 0o100644)], None);
        assert_eq!(plan_inputs(dir.path(), changed, None, &inputs).unwrap().unscreened_paths, ["repo.tar"]);
        // The buyer's exact bytes under another name.
        let moved = commit(&repo, &[("other.tar", TAR, 0o100644)], None);
        assert_eq!(plan_inputs(dir.path(), moved, None, &inputs).unwrap().unscreened_paths, ["other.tar"]);
        // The buyer's exact bytes, made executable.
        let exec = commit(&repo, &[("repo.tar", TAR, 0o100755)], None);
        assert_eq!(plan_inputs(dir.path(), exec, None, &inputs).unwrap().unscreened_paths, ["repo.tar"]);
        // A text input with one edited line shows up as the seller's addition.
        let edited = commit(&repo, &[("notes.txt", b"SELLER_EDIT\n", 0o100644)], None);
        let text =
            serde_json::to_string(&states(&plan_inputs(dir.path(), edited, None, &inputs).unwrap()))
                .unwrap();
        assert!(text.contains("+SELLER_EDIT"), "{text}");
    }
    /// A commit of `files` at nested paths (the treebuilder helper above takes names only).
    fn commit_paths(repo: &git2::Repository, files: &[(&str, &[u8], u32)]) -> git2::Oid {
        let mut index = git2::Index::new().unwrap();
        for (path, bytes, mode) in files {
            index
                .add(&git2::IndexEntry {
                    ctime: git2::IndexTime::new(0, 0),
                    mtime: git2::IndexTime::new(0, 0),
                    dev: 0,
                    ino: 0,
                    mode: *mode,
                    uid: 0,
                    gid: 0,
                    file_size: bytes.len() as u32,
                    id: repo.blob(bytes).unwrap(),
                    flags: 0,
                    flags_extended: 0,
                    path: path.as_bytes().to_vec(),
                })
                .unwrap();
        }
        let tree = repo.find_tree(index.write_tree_to(repo).unwrap()).unwrap();
        let sig = git2::Signature::now("test", "test@example.test").unwrap();
        repo.commit(None, &sig, &sig, "test", &tree, &[]).unwrap()
    }
    #[test]
    fn a_symlink_case_variant_or_replaced_base_file_at_an_input_path_is_still_reviewed() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let inputs = [input("repo.tar", TAR)];
        // A symlink whose target bytes equal the input: not a plain file, fails closed.
        let link = commit(&repo, &[("repo.tar", TAR, 0o120000)], None);
        assert_eq!(plan_inputs(dir.path(), link, None, &inputs).unwrap_err(), FileIssue::snapshot("repo.tar", FileSide::New, FileReason::Symlink));
        // The input's bytes under a case variant of its path: exact path match only.
        let case = commit(&repo, &[("Repo.tar", TAR, 0o100644)], None);
        assert_eq!(plan_inputs(dir.path(), case, None, &inputs).unwrap().unscreened_paths, ["Repo.tar"]);
        // Contribution base already holds a file at the input path and the seller replaces it with
        // the input's bytes: a Modified delta, never skipped.
        let base = commit(&repo, &[("repo.tar", b"BASE\n", 0o100644)], None);
        let replaced = commit(&repo, &[("repo.tar", TAR, 0o100644)], Some(base));
        assert_eq!(
            plan_inputs(dir.path(), replaced, Some(base), &inputs).unwrap().unscreened_paths,
            ["repo.tar"]
        );
    }
    #[test]
    fn a_delivery_of_only_unchanged_inputs_still_yields_one_reviewable_batch() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let tip = commit_paths(&repo, &[("repo.tar", TAR, 0o100644), ("dir/fixture.bin", TAR, 0o100644)]);
        let inputs = [input("repo.tar", TAR), input("dir/fixture.bin", TAR)];
        let p = plan_inputs(dir.path(), tip, None, &inputs).unwrap();
        let states = states(&p);
        assert_eq!(states.len(), 1);
        assert_eq!(states[0]["changes"], json!([]));
        assert_eq!(states[0]["context"]["unchanged_buyer_inputs"], 2);
        // A nested input path matches exactly too: the same bytes one directory over are reviewed.
        let moved = commit_paths(&repo, &[("other/fixture.bin", TAR, 0o100644)]);
        assert_eq!(plan_inputs(dir.path(), moved, None, &inputs).unwrap().unscreened_paths, ["other/fixture.bin"]);
    }
    #[test]
    fn an_unchanged_buyer_input_is_left_out_of_a_contribution_diff_too() {
        // Contribution + inputs: the seller's baseline is the pinned base plus the input files, a
        // commit the offer does not name, so the diff runs against the base and the inputs show up
        // as added. The manifest match drops them; the seller's edit to the base is reviewed.
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let base = commit(&repo, &[("src.rs", b"fn old() {}\n", 0o100644)], None);
        let tip = commit(
            &repo,
            &[
                ("src.rs", b"fn new() {}\n", 0o100644),
                ("fixture.bin", TAR, 0o100644),
            ],
            Some(base),
        );
        let p = plan_inputs(dir.path(), tip, Some(base), &[input("fixture.bin", TAR)]).unwrap();
        let text = serde_json::to_string(&states(&p)).unwrap();
        assert!(text.contains("+fn new() {}") && text.contains("-fn old() {}"), "{text}");
        assert!(!text.contains("fixture.bin"), "{text}");
    }
    #[test]
    fn diff_includes_add_edit_delete_modes_but_not_unchanged_files() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let base = commit(
            &repo,
            &[
                ("edit", b"old\n", 0o100644),
                ("delete", b"removed\n", 0o100644),
                ("unchanged", b"UNTOUCHED_CANARY\n", 0o100644),
                ("mode", b"mode\n", 0o100644),
            ],
            None,
        );
        let tip = commit(
            &repo,
            &[
                ("edit", b"new\n", 0o100644),
                ("add", b"added\n", 0o100644),
                ("unchanged", b"UNTOUCHED_CANARY\n", 0o100644),
                ("mode", b"mode\n", 0o100755),
            ],
            Some(base),
        );
        let subject = super::super::tests::subject();
        let plan = plan(
            dir.path(),
            &tip.to_string(),
            Some(&base.to_string()),
            "TASK",
            &subject,
            "model",
            std::time::Instant::now() + WINDOW,
        )
        .unwrap();
        assert_eq!(plan.batch_count(), 1);
        let states = states(&plan);
        let text = states[0].to_string();
        for expected in [
            "+new", "-old", "+added", "-removed", "Deleted", "Added", "old_mode", "TASK",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        assert!(!text.contains("UNTOUCHED_CANARY"));
        assert!(!text.contains("\"unchanged\""));
        assert_eq!(states[0]["context"]["base_commit"], base.to_string());
    }
    #[test]
    fn diff_uses_pinned_base_not_last_parent_and_rejects_missing_or_unrelated_base() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let base = commit(&repo, &[("file", b"original\n", 0o100644)], None);
        let mid = commit(
            &repo,
            &[("file", b"earlier seller change\n", 0o100644)],
            Some(base),
        );
        let tip = commit(
            &repo,
            &[
                ("file", b"earlier seller change\n", 0o100644),
                ("second", b"later\n", 0o100644),
            ],
            Some(mid),
        );
        let subject = super::super::tests::subject();
        let run = |base: Option<&str>| {
            plan(
                dir.path(),
                &tip.to_string(),
                base,
                "task",
                &subject,
                "model",
                std::time::Instant::now() + WINDOW,
            )
        };
        let p = run(Some(&base.to_string())).unwrap();
        assert!(
            serde_json::to_string(&states(&p))
                .unwrap()
                .contains("-original")
        );
        assert!(run(Some(&"f".repeat(40))).is_err());
        let unrelated = commit(&repo, &[("other", b"unrelated", 0o100644)], None);
        assert!(run(Some(&unrelated.to_string())).is_err());
        let empty = run(None).unwrap();
        assert!(
            serde_json::to_string(&states(&empty))
                .unwrap()
                .contains("+earlier seller change")
        );
        assert_ne!(p.digest, empty.digest);
    }
    #[test]
    fn large_hunk_keeps_task_paths_coordinates_and_every_byte_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let text = "🦀 quoted \\\" text\n".repeat(9000);
        let tip = commit(&repo, &[("large.txt", text.as_bytes(), 0o100644)], None);
        let p = plan(
            dir.path(),
            &tip.to_string(),
            None,
            "TASK_IN_EVERY_REQUEST",
            &super::super::tests::subject(),
            "model",
            std::time::Instant::now() + WINDOW,
        )
        .unwrap();
        assert!(p.batch_count() > 1);
        let mut reconstructed = String::new();
        for state in states(&p) {
            assert_eq!(state["context"]["task"], "TASK_IN_EVERY_REQUEST");
            assert!(serde_json::to_vec(&state).unwrap().len() <= 24 * 1024);
            for change in state["changes"].as_array().unwrap() {
                assert_eq!(change["new_path"], "large.txt");
                assert!(change["hunk"].as_str().unwrap().starts_with("@@"));
                reconstructed.push_str(change["patch"].as_str().unwrap());
            }
        }
        let expected: String = text
            .split_inclusive('\n')
            .map(|line| format!("+{line}"))
            .collect();
        assert_eq!(reconstructed, expected);
    }
    #[test]
    fn unchanged_binary_does_not_enter_diff() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let base = commit(&repo, &[("binary", b"\0bytes", 0o100644)], None);
        let tip = commit(
            &repo,
            &[
                ("binary", b"\0bytes", 0o100644),
                ("text", b"ok\n", 0o100644),
            ],
            Some(base),
        );
        let subject = super::super::tests::subject();
        let run = |base: Option<&str>| plan(
            dir.path(), &tip.to_string(), base, "task", &subject, "model",
            std::time::Instant::now() + WINDOW,
        ).unwrap();
        assert!(run(Some(&base.to_string())).unscreened_paths.is_empty());
        assert_eq!(run(None).unscreened_paths, ["binary"]);
    }

    #[test]
    fn partial_git_review_covers_binary_add_edit_delete_and_text_replacements() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let base = commit(&repo, &[
            ("del.png", b"\0private", 0o100644),
            ("edit.woff2", b"\xff", 0o100644),
            ("mixed", b"\0bytes", 0o100644),
            ("replace", b"old text", 0o100644),
        ], None);
        let tip = commit(&repo, &[
            ("add", b"\0private", 0o100644),
            ("edit.woff2", b"\0new", 0o100644),
            ("mixed", b"new text", 0o100644),
            ("replace", b"\xff", 0o100644),
            ("source", b"screen this", 0o100644),
        ], Some(base));
        let p = plan(dir.path(), &tip.to_string(), Some(&base.to_string()), "task",
            &super::super::tests::subject(), "model", std::time::Instant::now() + WINDOW).unwrap();
        assert_eq!(p.unscreened_paths, ["add", "del.png", "edit.woff2", "mixed", "replace"]);
        let text = states(&p)[0].to_string();
        for needle in ["old text", "new text", "+screen this", "binary_unscreened", "Deleted", "Added", "Modified"] {
            assert!(text.contains(needle), "{text}");
        }
        assert!(!text.contains("private"));
    }

    #[test]
    #[ignore = "requires Linux prlimit and ots-sanitize on PATH"]
    fn git_assets_validate_real_font_without_provider_media() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let font = std::fs::read("../../web/app/public/fonts/jetbrains-mono-normal-400.woff2").unwrap();
        let run = |bytes: &[u8], mode| {
            let id = commit(&repo, &[("asset.bin", bytes, mode)], None);
            plan(dir.path(), &id.to_string(), None, "task", &super::super::tests::subject(),
                "model", std::time::Instant::now() + WINDOW)
        };
        let p = run(&font, 0o100644).unwrap();
        assert_eq!(p.coverage.unwrap().validated, ["asset.bin"]);
        assert!(p.media.is_empty() && p.unscreened_paths.is_empty());
        assert!(run(&font[..64], 0o100644).is_err());
        assert_eq!(run(&font, 0o100755).unwrap().unscreened_paths, ["asset.bin"]);
    }

    #[tokio::test]
    async fn git_assets_use_shared_media_and_fail_closed() {
        use super::super::tests::{http_provider, response};
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let png = assets::tests::png(12, 12, false);
        let pdf = assets::tests::hidden_text_pdf(false);
        let tip = commit(&repo, &[("a.bin", &png, 0o100644), ("b", &pdf, 0o100644)], None);
        let mut subject = super::super::tests::subject();
        subject.kind = JOB_RESULT_KIND;
        subject.event = "b".repeat(64);
        subject.commit = Some(tip.to_string());
        let run = |id: git2::Oid| plan(dir.path(), &id.to_string(), None, "task",
            &subject, "model", std::time::Instant::now() + WINDOW);
        let p = run(tip).unwrap();
        assert_eq!(p.media.len(), 2);
        assert_eq!(p.digest, run(tip).unwrap().digest);
        let (provider, _, server) = http_provider(vec![
            (200, None, response(0.01)), (200, None, response(0.91)), (200, None, response(0.1)),
        ]).await;
        let (r, _) = p.classify(&provider, &subject, tokio::time::Instant::now() + WINDOW).await.unwrap();
        server.await.unwrap();
        assert_eq!(r.status, "ok");
        assert_eq!(r.asset_coverage.as_ref().unwrap().screened, ["a.bin", "b"]);
        assert_eq!(r.decision(&subject, 500_000).unwrap(), Decision::Refused { unsafe_ppm: 910_000 });
        let (provider, _, server) = http_provider(vec![(200, None, response(0.01)), (400, None, vec![])]).await;
        assert!(p.classify(&provider, &subject, tokio::time::Instant::now() + WINDOW).await.is_err());
        server.await.unwrap();
        for (bad, reason) in [
            (&png[..12], FileReason::ImageUnreadable),
            (b"%PDF-1.4 invalid", FileReason::PdfUnreadable),
            (b"%PDF-1.4 /Encrypt ", FileReason::PdfEncryption),
            (b"wOF2", FileReason::FontInvalid),
        ] {
            let error = run(commit(&repo, &[("bad", bad, 0o100644)], None)).unwrap_err();
            assert_eq!(error, FileIssue::snapshot("bad", FileSide::New, reason));
        }
    }

    #[test]
    fn file_issue_names_path_crossing_manifest_limit() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let names: Vec<_> = (0..90).map(|i| format!("{i:02}{}", "a".repeat(100))).collect();
        let files: Vec<_> = names.iter().map(|s| (s.as_str(), &b"\0x"[..], 0o100644)).collect();
        let tip = commit(&repo, &files, None);
        let error = plan(dir.path(), &tip.to_string(), None, "task", &super::super::tests::subject(),
            "model", std::time::Instant::now() + WINDOW).unwrap_err();
        let (code, issue) = FileIssue::from_snapshot(&error).unwrap();
        assert_eq!(code, "input_too_large");
        assert_eq!(issue.reason, FileReason::ReviewLimit);
        assert_eq!(issue.side, FileSide::New);
        assert!(names.contains(&issue.path));
    }

    #[test]
    fn partial_git_review_never_allows_symlinks_or_gitlinks() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        for mode in [0o120000, 0o160000] {
            let tip = commit(&repo, &[("link", b"target", mode)], None);
            assert_eq!(plan(dir.path(), &tip.to_string(), None, "task",
                &super::super::tests::subject(), "model", std::time::Instant::now() + WINDOW)
                .unwrap_err(), FileIssue::snapshot("link", FileSide::New,
                    if mode == 0o120000 { FileReason::Symlink } else { FileReason::Submodule }));
        }
    }
    #[test]
    fn long_line_splits_without_losing_utf8_or_task_and_oversized_context_fails() {
        let text = "🦀\\\"".repeat(12000);
        let mut requests = Requests {
            context: json!({"task":"TASK"}),
            changes: vec![],
            file: private_spool().unwrap(),
            ranges: vec![],
            offset: 0,
            model: "model".into(),
            deadline: std::time::Instant::now() + WINDOW,
        };
        requests
            .add(json!({"new_path":"long.txt", "hunk":"@@ -0,0 +1 @@", "patch":text}))
            .unwrap();
        requests.flush().unwrap();
        let p = Plan::prepared(
            requests.file,
            requests.ranges,
            "model",
            std::time::Instant::now() + WINDOW,
        )
        .unwrap();
        let mut result = String::new();
        for state in states(&p) {
            assert_eq!(state["context"]["task"], "TASK");
            for piece in state["changes"].as_array().unwrap() {
                assert_eq!(
                    piece["hunk_byte_offset"].as_u64().unwrap(),
                    result.len() as u64
                );
                result.push_str(piece["patch"].as_str().unwrap());
            }
        }
        assert_eq!(result, text);
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let tip = commit(&repo, &[("file", b"hello", 0o100644)], None);
        assert!(
            plan(
                dir.path(),
                &tip.to_string(),
                None,
                &"x".repeat(30000),
                &super::super::tests::subject(),
                "model",
                std::time::Instant::now() + WINDOW
            )
            .is_err()
        );
    }

    fn team(repo: &git2::Repository, dir: &Path, tip: git2::Oid) -> Result<Vec<Value>, String> {
        let _ = repo;
        team_plan(dir, &tip.to_string(), &super::super::tests::subject(), "model",
            std::time::Instant::now() + WINDOW).map(|p| states(&p))
    }
    fn merge(repo: &git2::Repository, files: &[(&str, &[u8])], parents: &[git2::Oid], msg: &str) -> git2::Oid {
        let mut builder = repo.treebuilder(None).unwrap();
        for (name, bytes) in files {
            builder.insert(name, repo.blob(bytes).unwrap(), 0o100644).unwrap();
        }
        let tree = repo.find_tree(builder.write().unwrap()).unwrap();
        let sig = git2::Signature::now("test", "test@example.test").unwrap();
        let parents: Vec<_> = parents.iter().map(|p| repo.find_commit(*p).unwrap()).collect();
        repo.commit(None, &sig, &sig, msg, &tree, &parents.iter().collect::<Vec<_>>()).unwrap()
    }
    #[test]
    fn team_merge_is_diffed_against_every_parent_with_message_first() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let base = merge(&repo, &[("f", b"base\n")], &[], "base");
        let main = merge(&repo, &[("f", b"main change\n")], &[base], "main");
        let side = merge(&repo, &[("f", b"base\n"), ("x", b"side canary\n")], &[base], "side");
        // Foxtrot: the side branch is the FIRST parent, so a first-parent-only review would
        // see only `main change` and miss nothing of side; a second-parent-only one would miss it.
        let tip = merge(&repo, &[("f", b"main change\n"), ("x", b"side canary\n")], &[side, main], "MERGE_MSG_CANARY");
        let states = team(&repo, dir.path(), tip).unwrap();
        let text = serde_json::to_string(&states).unwrap();
        let first = &states[0]["changes"][0];
        assert_eq!(first["commit_header_and_message"], true);
        assert!(first["patch"].as_str().unwrap().contains("MERGE_MSG_CANARY"));
        assert!(first["patch"].as_str().unwrap().contains(&format!("parent {main}")));
        for parent in [side, main] {
            assert!(text.contains(&format!("\"against_parent\":\"{parent}\"")), "{text}");
        }
        assert!(text.contains("+side canary"), "change against the second parent: {text}");
        assert!(text.contains("+main change"), "change against the first parent: {text}");
    }
    #[test]
    fn team_commit_message_over_24k_is_split_not_errored_and_root_is_full_tree() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let message = "long message line\n".repeat(2500);
        let tip = merge(&repo, &[("file", b"ROOT_CONTENT\n")], &[], &message);
        let states = team(&repo, dir.path(), tip).unwrap();
        assert!(states.len() > 1);
        let text = serde_json::to_string(&states).unwrap();
        assert!(text.contains("+ROOT_CONTENT"));
        let joined: String = states.iter().flat_map(|s| s["changes"].as_array().unwrap().clone())
            .filter(|c| c["commit_header_and_message"] == true)
            .map(|c| c["patch"].as_str().unwrap().to_owned()).collect();
        assert!(joined.ends_with(&message));
    }
    #[test]
    fn team_parent_missing_at_shallow_boundary_is_reviewed_as_full_tree() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let mut builder = repo.treebuilder(None).unwrap();
        builder.insert("file", repo.blob(b"UNSEEN_PARENT_CONTENT\n").unwrap(), 0o100644).unwrap();
        let tree = builder.write().unwrap();
        let raw = format!("tree {tree}\nparent {}\nauthor a <a@x> 1 +0000\ncommitter a <a@x> 1 +0000\n\nshallow\n", "f".repeat(40));
        let tip = repo.odb().unwrap().write(git2::ObjectType::Commit, raw.as_bytes()).unwrap();
        let text = serde_json::to_string(&team(&repo, dir.path(), tip).unwrap()).unwrap();
        assert!(text.contains("+UNSEEN_PARENT_CONTENT"), "{text}");
    }
    #[test]
    fn team_commit_refuses_binary_and_nul_message() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let tip = merge(&repo, &[("bin", b"\0bytes")], &[], "binary");
        assert_eq!(team(&repo, dir.path(), tip).unwrap_err(), "unsupported_input");
        // A text-only commit whose message holds a NUL.
        let mut builder = repo.treebuilder(None).unwrap();
        builder.insert("f", repo.blob(b"text\n").unwrap(), 0o100644).unwrap();
        let raw = format!("tree {}\nauthor a <a@x> 1 +0000\ncommitter a <a@x> 1 +0000\n\nmsg\0nul\n", builder.write().unwrap());
        let tip = repo.odb().unwrap().write(git2::ObjectType::Commit, raw.as_bytes()).unwrap();
        assert_eq!(team(&repo, dir.path(), tip).unwrap_err(), "unsupported_input");
    }

    #[tokio::test]
    async fn contextual_diff_failure_never_approves_partial_review() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init_bare(dir.path()).unwrap();
        let text = "line\n".repeat(9000);
        let tip = commit(&repo, &[("file", text.as_bytes(), 0o100644)], None);
        let subject = super::super::tests::subject();
        let p = plan(
            dir.path(),
            &tip.to_string(),
            None,
            "task",
            &subject,
            "model",
            std::time::Instant::now() + WINDOW,
        )
        .unwrap();
        let count = p.batch_count();
        assert!(count > 1 && count <= 4);
        let mut responses = vec![(200, None, super::super::tests::response(0.01)); count];
        responses[count - 1] = (400, None, vec![]);
        let (provider, _, server) = super::super::tests::http_provider(responses).await;
        assert_eq!(
            p.classify(&provider, &subject, tokio::time::Instant::now() + WINDOW)
                .await
                .unwrap_err(),
            "provider_rejected"
        );
        server.await.unwrap();
    }
}
