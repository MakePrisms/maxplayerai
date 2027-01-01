//! Protocol objects for per-project checks and their deterministic attestation.
//!
//! This module deliberately contains no runner or buyer/seller policy. It only defines the bytes
//! both sides parse from the pinned base and delivered trees.

use std::fmt;

use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const DECLARATION_PATH: &str = ".maxplayer/checks.toml";
pub const CHECKS_ATTESTATION_FILE: &str = "MAXPLAYER_CHECKS_ATTESTATION";
pub const CHECKS_ATTESTATION_MARKER: &str = "maxplayer-checks-attestation/v1";
pub const DECLARATION_SIZE_LIMIT: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvKind {
    NixFlake,
    ContainerImage,
}

impl EnvKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NixFlake => "nix-flake",
            Self::ContainerImage => "container-image",
        }
    }

    pub fn from_wire(text: &str) -> Option<Self> {
        match text {
            "nix-flake" => Some(Self::NixFlake),
            "container-image" => Some(Self::ContainerImage),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChecksDeclaration {
    pub schema: u32,
    pub env_kind: EnvKind,
    pub flake_path: String,
    pub devshell: Option<String>,
    pub image: Option<String>,
    pub prepare: Vec<Vec<String>>,
    pub commands: Vec<Vec<String>>,
    pub timeout_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttestedCheck {
    pub argv: Vec<String>,
    pub exit_code: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChecksAttestation {
    pub job_hash: String,
    pub raw_tree: String,
    pub declaration: String,
    pub env_kind: EnvKind,
    pub env_ref: String,
    pub net: String,
    pub checks: Vec<AttestedCheck>,
    pub verdict: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckRunOutcome {
    Pass,
    Fail { index: usize, exit_code: i32 },
    Indeterminate { cause: IndeterminateCause },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndeterminateCause {
    Timeout,
    SignalTerminated,
    LauncherFault,
    ProvisionFailed,
    ControlFailed,
    PostureMismatch,
    ResourceLimit,
    Io,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectReasonCode {
    VerifyNotDescendant,
    VerifyTipMismatch,
    VerifyContentRefused,
    VerifyNoSentinel,
    VerifyReservedPath,
    VerifyAttestationMissing,
    VerifyAttestationMismatch,
    ChecksFailed,
    /// The buyer's delivery review cannot read a file in the delivery.
    ReviewUnsupportedInput,
    /// The delivery is over the delivery review's size limit.
    ReviewInputTooLarge,
}

impl RejectReasonCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::VerifyNotDescendant => "verify_not_descendant",
            Self::VerifyTipMismatch => "verify_tip_mismatch",
            Self::VerifyContentRefused => "verify_content_refused",
            Self::VerifyNoSentinel => "verify_no_sentinel",
            Self::VerifyReservedPath => "verify_reserved_path",
            Self::VerifyAttestationMissing => "verify_attestation_missing",
            Self::VerifyAttestationMismatch => "verify_attestation_mismatch",
            Self::ChecksFailed => "checks_failed",
            Self::ReviewUnsupportedInput => "review_unsupported_input",
            Self::ReviewInputTooLarge => "review_input_too_large",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChecksError {
    TooLarge,
    Malformed(String),
    UnsupportedSchema(u32),
    InvalidFlakePath,
    InvalidImage,
    EmptyCommand,
    MissingEnvLock(String),
    MissingFlake(String),
    ReservedPath(String),
    TreeRead(String),
}

impl fmt::Display for ChecksError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => write!(f, "checks declaration exceeds 64 KiB"),
            Self::Malformed(error) => write!(f, "malformed checks protocol object: {error}"),
            Self::UnsupportedSchema(schema) => write!(f, "unsupported checks schema {schema}"),
            Self::InvalidFlakePath => {
                write!(f, "flake_path is not a clean repository-relative path")
            }
            Self::InvalidImage => write!(f, "container image is not digest-pinned"),
            Self::EmptyCommand => write!(f, "check argv arrays must be non-empty"),
            Self::MissingEnvLock(path) => write!(f, "required environment lock is absent: {path}"),
            Self::MissingFlake(path) => write!(f, "required flake is absent: {path}"),
            Self::ReservedPath(path) => write!(f, "reserved protocol path is occupied: {path}"),
            Self::TreeRead(error) => write!(f, "could not read base tree: {error}"),
        }
    }
}

impl std::error::Error for ChecksError {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDeclaration {
    schema: u32,
    env: RawEnv,
    checks: RawChecks,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
enum RawEnv {
    NixFlake {
        #[serde(default = "root_flake_path")]
        flake_path: String,
        #[serde(default)]
        devshell: Option<String>,
    },
    ContainerImage {
        image: String,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawChecks {
    prepare: Vec<Vec<String>>,
    commands: Vec<Vec<String>>,
    timeout_secs: u64,
}

fn root_flake_path() -> String {
    ".".to_owned()
}

pub fn parse_declaration(bytes: &[u8]) -> Result<Option<ChecksDeclaration>, ChecksError> {
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.len() > DECLARATION_SIZE_LIMIT {
        return Err(ChecksError::TooLarge);
    }
    let text = std::str::from_utf8(bytes).map_err(|e| ChecksError::Malformed(e.to_string()))?;
    let raw: RawDeclaration =
        toml::from_str(text).map_err(|e| ChecksError::Malformed(e.to_string()))?;
    if raw.schema != 1 {
        return Err(ChecksError::UnsupportedSchema(raw.schema));
    }
    if raw.checks.commands.is_empty()
        || raw.checks.commands.iter().any(Vec::is_empty)
        || raw.checks.prepare.iter().any(Vec::is_empty)
    {
        return Err(ChecksError::EmptyCommand);
    }
    let (env_kind, flake_path, devshell, image) = match raw.env {
        RawEnv::NixFlake {
            flake_path,
            devshell,
        } => {
            if !clean_relative_path(&flake_path) {
                return Err(ChecksError::InvalidFlakePath);
            }
            (EnvKind::NixFlake, flake_path, devshell, None)
        }
        RawEnv::ContainerImage { image } => {
            if !digest_pinned_image(&image) {
                return Err(ChecksError::InvalidImage);
            }
            (EnvKind::ContainerImage, ".".to_owned(), None, Some(image))
        }
    };
    Ok(Some(ChecksDeclaration {
        schema: raw.schema,
        env_kind,
        flake_path,
        devshell,
        image,
        prepare: raw.checks.prepare,
        commands: raw.checks.commands,
        timeout_secs: raw.checks.timeout_secs,
    }))
}

fn clean_relative_path(path: &str) -> bool {
    if path == "." {
        return true;
    }
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && path.as_bytes().get(1) != Some(&b':')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn digest_pinned_image(image: &str) -> bool {
    let Some((name, digest)) = image.split_once("@sha256:") else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-_/".contains(&b))
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && !digest.contains("@sha256:")
}

/// Minimal deterministic view of a pinned git tree. Implementations must return bytes only for
/// blobs; directories and missing paths are `None`.
pub trait BaseTree {
    fn blob_at(&self, path: &str) -> Result<Option<Vec<u8>>, ChecksError>;
}

/// The checks environment `.maxplayer/checks.toml` declares at `base_oid` in `repo`, read with pure
/// git object reads (nothing is executed). `Ok(None)` when the base declares nothing. A declaration
/// that is present but invalid is an error, the same fail-closed reading a seller applies (§9.1).
///
/// The buyer daemon calls this at post time on the base it already fetched, and states the result
/// on the offer as `["param","checks-env", …]` (#707), so the person posting never tags anything.
#[cfg(feature = "git-delivery")]
pub fn declared_env_kind(
    repo: &git2::Repository,
    base_oid: &str,
) -> Result<Option<EnvKind>, ChecksError> {
    let tree = git2::Oid::from_str(base_oid)
        .and_then(|oid| repo.find_commit(oid))
        .and_then(|commit| commit.tree())
        .map_err(|e| ChecksError::TreeRead(e.to_string()))?;
    let base = (repo, &tree);
    let Some(bytes) = base.blob_at(DECLARATION_PATH)? else {
        return Ok(None);
    };
    let Some(declaration) = parse_declaration(&bytes)? else {
        return Ok(None);
    };
    validate_against_base(&declaration, &base)?;
    Ok(Some(declaration.env_kind))
}

#[cfg(feature = "git-delivery")]
impl BaseTree for (&git2::Repository, &git2::Tree<'_>) {
    fn blob_at(&self, path: &str) -> Result<Option<Vec<u8>>, ChecksError> {
        let entry = match self.1.get_path(std::path::Path::new(path)) {
            Ok(entry) => entry,
            Err(error) if error.code() == git2::ErrorCode::NotFound => return Ok(None),
            Err(error) => return Err(ChecksError::TreeRead(error.to_string())),
        };
        if entry.kind() != Some(git2::ObjectType::Blob) {
            return Ok(None);
        }
        let blob = self
            .0
            .find_blob(entry.id())
            .map_err(|e| ChecksError::TreeRead(e.to_string()))?;
        Ok(Some(blob.content().to_vec()))
    }
}

pub fn validate_against_base<T: BaseTree + ?Sized>(
    declaration: &ChecksDeclaration,
    base_tree: &T,
) -> Result<(), ChecksError> {
    for path in [
        crate::delivery_sentinel::SENTINEL_FILE,
        CHECKS_ATTESTATION_FILE,
    ] {
        if base_tree.blob_at(path)?.is_some() {
            return Err(ChecksError::ReservedPath(path.to_owned()));
        }
    }
    if declaration.env_kind == EnvKind::NixFlake {
        let flake = joined_path(&declaration.flake_path, "flake.nix");
        if base_tree.blob_at(&flake)?.is_none() {
            return Err(ChecksError::MissingFlake(flake));
        }
    }
    env_lock_ref(declaration, base_tree).map(|_| ())
}

pub fn env_lock_ref<T: BaseTree + ?Sized>(
    declaration: &ChecksDeclaration,
    base_tree: &T,
) -> Result<String, ChecksError> {
    match declaration.env_kind {
        EnvKind::NixFlake => {
            let path = joined_path(&declaration.flake_path, "flake.lock");
            let bytes = base_tree
                .blob_at(&path)?
                .ok_or_else(|| ChecksError::MissingEnvLock(path))?;
            Ok(format!("sha256:{}", hex::encode(Sha256::digest(bytes))))
        }
        EnvKind::ContainerImage => declaration.image.clone().ok_or(ChecksError::InvalidImage),
    }
}

fn joined_path(parent: &str, leaf: &str) -> String {
    if parent == "." {
        leaf.to_owned()
    } else {
        format!("{parent}/{leaf}")
    }
}

pub fn render_attestation(attestation: &ChecksAttestation) -> String {
    let mut out = format!(
        "{CHECKS_ATTESTATION_MARKER} job-hash={}\nraw-tree: {}\ndeclaration: {}\nenv-kind: {}\nenv-ref: {}\nnet: {}\n",
        attestation.job_hash,
        attestation.raw_tree,
        attestation.declaration,
        attestation.env_kind.as_str(),
        attestation.env_ref,
        attestation.net,
    );
    for (index, check) in attestation.checks.iter().enumerate() {
        let argv =
            serde_json::to_string(&check.argv).expect("string argv is always JSON serializable");
        out.push_str(&format!(
            "check[{index}]: {argv} exit={}\n",
            check.exit_code
        ));
    }
    out.push_str(&format!("verdict: {}\n", attestation.verdict));
    out
}

pub fn parse_attestation(content: &str) -> Result<ChecksAttestation, ChecksError> {
    let lines: Vec<&str> = content.lines().collect();
    if lines.len() < 7 || !content.ends_with('\n') {
        return Err(ChecksError::Malformed(
            "attestation has missing lines".to_owned(),
        ));
    }
    let job_hash = prefixed(lines[0], &format!("{CHECKS_ATTESTATION_MARKER} job-hash="))?;
    let raw_tree = prefixed(lines[1], "raw-tree: ")?;
    let declaration = prefixed(lines[2], "declaration: ")?;
    let env_kind = EnvKind::from_wire(prefixed(lines[3], "env-kind: ")?)
        .ok_or_else(|| ChecksError::Malformed("unknown env-kind".to_owned()))?;
    let env_ref = prefixed(lines[4], "env-ref: ")?.to_owned();
    let net = prefixed(lines[5], "net: ")?.to_owned();
    if !matches!(net.as_str(), "denied" | "open") {
        return Err(ChecksError::Malformed("bad net posture".to_owned()));
    }
    if !hex_of_len(job_hash, 64)
        || !hex_of_len(raw_tree, 40)
        || !hex_of_len(declaration, 64)
        || env_ref.is_empty()
        || env_ref.chars().any(char::is_control)
    {
        return Err(ChecksError::Malformed(
            "invalid attestation binding".to_owned(),
        ));
    }
    let mut checks = Vec::new();
    for line in &lines[6..lines.len() - 1] {
        let prefix = format!("check[{}]: ", checks.len());
        let rest = prefixed(line, &prefix)?;
        let (json, exit) = rest
            .rsplit_once(" exit=")
            .ok_or_else(|| ChecksError::Malformed("bad check line".to_owned()))?;
        let argv: Vec<String> =
            serde_json::from_str(json).map_err(|e| ChecksError::Malformed(e.to_string()))?;
        if argv.is_empty() {
            return Err(ChecksError::EmptyCommand);
        }
        if serde_json::to_string(&argv).ok().as_deref() != Some(json) || exit != "0" {
            return Err(ChecksError::Malformed(
                "non-canonical or failed check line".to_owned(),
            ));
        }
        let exit_code = 0;
        checks.push(AttestedCheck { argv, exit_code });
    }
    if checks.is_empty() {
        return Err(ChecksError::Malformed(
            "attestation has no checks".to_owned(),
        ));
    }
    let verdict = prefixed(lines[lines.len() - 1], "verdict: ")?.to_owned();
    if verdict != "pass" {
        return Err(ChecksError::Malformed("unsupported verdict".to_owned()));
    }
    Ok(ChecksAttestation {
        job_hash: job_hash.to_owned(),
        raw_tree: raw_tree.to_owned(),
        declaration: declaration.to_owned(),
        env_kind,
        env_ref,
        net,
        checks,
        verdict,
    })
}

fn prefixed<'a>(line: &'a str, prefix: &str) -> Result<&'a str, ChecksError> {
    line.strip_prefix(prefix)
        .ok_or_else(|| ChecksError::Malformed(format!("expected {prefix}")))
}

fn hex_of_len(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn content_carries_attestation(content: &str, job_hash: &str, subtract_path: &str) -> bool {
    let token = format!("{CHECKS_ATTESTATION_MARKER} job-hash={job_hash}");
    if subtract_path.is_empty() {
        content.contains(&token)
    } else {
        content.replace(subtract_path, "").contains(&token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    const NIX: &str = r#"schema = 1
[env]
kind = "nix-flake"
[checks]
prepare = [["cargo", "fetch", "--locked"]]
commands = [["cargo", "build", "--locked"], ["cargo", "test", "--locked"]]
timeout_secs = 1200
"#;

    #[derive(Default)]
    struct FakeTree(BTreeMap<String, Vec<u8>>);
    impl BaseTree for FakeTree {
        fn blob_at(&self, path: &str) -> Result<Option<Vec<u8>>, ChecksError> {
            Ok(self.0.get(path).cloned())
        }
    }

    /// #707: the buyer's post-time read of a real git base. Absent ⇒ None, each kind ⇒ that kind,
    /// an invalid declaration ⇒ error (the post is refused rather than tagged wrong).
    #[cfg(feature = "git-delivery")]
    #[test]
    fn declared_env_kind_reads_the_pinned_base() {
        let dir = std::env::temp_dir().join(format!("maxplayer-707-declared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = git2::Repository::init_bare(&dir).unwrap();
        let commit = |files: &[(&str, &[u8])]| -> String {
            let mut index = git2::Index::new().unwrap();
            for (path, bytes) in files {
                let oid = repo.blob(bytes).unwrap();
                let mut entry = git2::IndexEntry {
                    ctime: git2::IndexTime::new(0, 0), mtime: git2::IndexTime::new(0, 0),
                    dev: 0, ino: 0, mode: 0o100644, uid: 0, gid: 0,
                    file_size: bytes.len() as u32, id: oid, flags: 0, flags_extended: 0,
                    path: path.as_bytes().to_vec(),
                };
                entry.flags = (path.len() as u16) & 0xfff;
                index.add(&entry).unwrap();
            }
            let tree = repo.find_tree(index.write_tree_to(&repo).unwrap()).unwrap();
            let sig = git2::Signature::now("t", "t@example.test").unwrap();
            repo.commit(None, &sig, &sig, "base", &tree, &[]).unwrap().to_string()
        };
        let image = format!(
            "schema = 1\n[env]\nkind = \"container-image\"\nimage = \"docker.io/library/alpine@sha256:{}\"\n[checks]\nprepare = []\ncommands = [[\"true\"]]\ntimeout_secs = 60\n",
            "a".repeat(64)
        );
        let none = commit(&[("README", b"x")]);
        let nix = commit(&[(DECLARATION_PATH, NIX.as_bytes()), ("flake.nix", b"{}"), ("flake.lock", b"{}")]);
        let img = commit(&[(DECLARATION_PATH, image.as_bytes())]);
        let bad = commit(&[(DECLARATION_PATH, b"not toml [[[")]);
        let no_lock = commit(&[(DECLARATION_PATH, NIX.as_bytes()), ("flake.nix", b"{}")]);
        assert_eq!(declared_env_kind(&repo, &none).unwrap(), None);
        assert_eq!(declared_env_kind(&repo, &nix).unwrap(), Some(EnvKind::NixFlake));
        assert_eq!(declared_env_kind(&repo, &img).unwrap(), Some(EnvKind::ContainerImage));
        assert!(declared_env_kind(&repo, &bad).is_err());
        assert!(declared_env_kind(&repo, &no_lock).is_err());
        assert!(declared_env_kind(&repo, &"00".repeat(20)).is_err(), "unknown base oid");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn declaration_accepts_nix_default_and_non_root_flake_path() {
        let root = parse_declaration(NIX.as_bytes()).unwrap().unwrap();
        assert_eq!(
            root.flake_path, ".",
            "omitted flake_path defaults to repository root"
        );
        let nested = NIX.replace(
            "kind = \"nix-flake\"",
            "kind = \"nix-flake\"\nflake_path = \".maxplayer\"",
        );
        assert_eq!(
            parse_declaration(nested.as_bytes())
                .unwrap()
                .unwrap()
                .flake_path,
            ".maxplayer",
            "a clean nested flake_path is accepted"
        );
    }

    #[test]
    fn declaration_refuses_absolute_and_parent_flake_paths() {
        for (path, label) in [
            ("/tmp/x", "absolute"),
            ("C:/tmp/x", "drive-absolute"),
            ("../x", "parent"),
            ("x/../y", "embedded parent"),
        ] {
            let input = NIX.replace(
                "kind = \"nix-flake\"",
                &format!("kind = \"nix-flake\"\nflake_path = \"{path}\""),
            );
            assert_eq!(
                parse_declaration(input.as_bytes()),
                Err(ChecksError::InvalidFlakePath),
                "{label} flake_path must be refused"
            );
        }
    }

    #[test]
    fn declaration_refuses_tagged_image_shell_unknown_schema_and_empty_argv() {
        let container = NIX.replace(
            "kind = \"nix-flake\"",
            "kind = \"container-image\"\nimage = \"docker.io/library/rust:latest\"",
        );
        assert_eq!(
            parse_declaration(container.as_bytes()),
            Err(ChecksError::InvalidImage),
            "tagged image must be refused"
        );
        let shell = NIX.replace(
            "[[\"cargo\", \"build\", \"--locked\"], [\"cargo\", \"test\", \"--locked\"]]",
            "[\"cargo build --locked\"]",
        );
        assert!(
            matches!(
                parse_declaration(shell.as_bytes()),
                Err(ChecksError::Malformed(_))
            ),
            "shell-string command must be refused"
        );
        assert!(
            matches!(
                parse_declaration(format!("{NIX}surprise = true\n").as_bytes()),
                Err(ChecksError::Malformed(_))
            ),
            "unknown field must be refused"
        );
        assert_eq!(
            parse_declaration(NIX.replace("schema = 1", "schema = 2").as_bytes()),
            Err(ChecksError::UnsupportedSchema(2)),
            "schema other than one must be refused"
        );
        let empty = NIX.replace(
            "[[\"cargo\", \"build\", \"--locked\"], [\"cargo\", \"test\", \"--locked\"]]",
            "[[]]",
        );
        assert_eq!(
            parse_declaration(empty.as_bytes()),
            Err(ChecksError::EmptyCommand),
            "empty argv must be refused"
        );
        assert_eq!(
            parse_declaration(b""),
            Ok(None),
            "absent declaration preserves v0.2.0 behavior"
        );
        assert_eq!(
            parse_declaration(&vec![b'x'; DECLARATION_SIZE_LIMIT + 1]),
            Err(ChecksError::TooLarge),
            "a declaration over 64 KiB is refused before parsing"
        );
    }

    #[test]
    fn container_digest_is_accepted_and_missing_digest_notation_refused() {
        let good = NIX.replace(
            "kind = \"nix-flake\"",
            &format!(
                "kind = \"container-image\"\nimage = \"docker.io/library/rust@sha256:{}\"",
                "a".repeat(64)
            ),
        );
        assert_eq!(
            parse_declaration(good.as_bytes())
                .unwrap()
                .unwrap()
                .env_kind,
            EnvKind::ContainerImage,
            "digest-pinned image is accepted"
        );
        let missing = good.replace("@sha256:", "@");
        assert_eq!(
            parse_declaration(missing.as_bytes()),
            Err(ChecksError::InvalidImage),
            "missing sha256 digest notation must be refused"
        );
    }

    #[test]
    fn base_validation_refuses_each_reserved_blob_and_nested_lock_is_hashed() {
        let nested = NIX.replace(
            "kind = \"nix-flake\"",
            "kind = \"nix-flake\"\nflake_path = \".maxplayer\"",
        );
        let declaration = parse_declaration(nested.as_bytes()).unwrap().unwrap();
        let mut tree = FakeTree::default();
        tree.0.insert(".maxplayer/flake.nix".into(), b"{}".to_vec());
        tree.0
            .insert(".maxplayer/flake.lock".into(), b"pinned".to_vec());
        assert_eq!(
            env_lock_ref(&declaration, &tree).unwrap(),
            format!("sha256:{}", hex::encode(Sha256::digest(b"pinned"))),
            "non-root declared lock bytes determine env-ref"
        );
        for path in [
            crate::delivery_sentinel::SENTINEL_FILE,
            CHECKS_ATTESTATION_FILE,
        ] {
            tree.0.insert(path.into(), b"occupied".to_vec());
            assert_eq!(
                validate_against_base(&declaration, &tree),
                Err(ChecksError::ReservedPath(path.into())),
                "declaring base must refuse occupied reserved path {path}"
            );
            tree.0.remove(path);
        }
        assert_eq!(
            validate_against_base(&declaration, &tree),
            Ok(()),
            "pinned clean nested flake validates"
        );
        tree.0.remove(".maxplayer/flake.lock");
        assert_eq!(
            env_lock_ref(&declaration, &tree),
            Err(ChecksError::MissingEnvLock(".maxplayer/flake.lock".into())),
            "a nix environment without its declared lock is refused"
        );
        tree.0
            .insert(".maxplayer/flake.lock".into(), b"pinned".to_vec());
        tree.0.remove(".maxplayer/flake.nix");
        assert_eq!(
            validate_against_base(&declaration, &tree),
            Err(ChecksError::MissingFlake(".maxplayer/flake.nix".into())),
            "the declared flake itself must exist at the pinned base"
        );
    }

    fn attestation() -> ChecksAttestation {
        ChecksAttestation {
            job_hash: "a".repeat(64),
            raw_tree: "b".repeat(40),
            declaration: "c".repeat(64),
            env_kind: EnvKind::NixFlake,
            env_ref: format!("sha256:{}", "d".repeat(64)),
            net: "denied".into(),
            checks: vec![AttestedCheck {
                argv: vec!["cargo".into(), "test".into(), "--locked".into()],
                exit_code: 0,
            }],
            verdict: "pass".into(),
        }
    }

    #[test]
    fn attestation_round_trip_is_deterministic_and_job_bound() {
        let value = attestation();
        let first = render_attestation(&value);
        let second = render_attestation(&value);
        assert_eq!(
            first.as_bytes(),
            second.as_bytes(),
            "two renders are byte deterministic"
        );
        assert_eq!(
            parse_attestation(&first),
            Ok(value.clone()),
            "render then parse preserves every field including net posture"
        );
        assert!(
            content_carries_attestation(&first, &value.job_hash, ""),
            "attestation binds its own job"
        );
        assert!(
            !content_carries_attestation(&first, &"e".repeat(64), ""),
            "a different job hash cannot reuse the attestation"
        );
    }

    #[test]
    fn malformed_attestation_is_an_error() {
        let missing = render_attestation(&attestation()).replace("net: denied\n", "");
        assert!(
            parse_attestation(&missing).is_err(),
            "a present attestation missing the net line is refused"
        );
    }

    #[test]
    fn outcome_consumers_match_every_variant_and_cause() {
        fn classify(outcome: CheckRunOutcome) -> &'static str {
            match outcome {
                CheckRunOutcome::Pass => "pass",
                CheckRunOutcome::Fail {
                    index: _,
                    exit_code: _,
                } => "fail",
                CheckRunOutcome::Indeterminate { cause } => match cause {
                    IndeterminateCause::Timeout
                    | IndeterminateCause::SignalTerminated
                    | IndeterminateCause::LauncherFault
                    | IndeterminateCause::ProvisionFailed
                    | IndeterminateCause::ControlFailed
                    | IndeterminateCause::PostureMismatch
                    | IndeterminateCause::ResourceLimit
                    | IndeterminateCause::Io => "indeterminate",
                },
            }
        }
        assert_eq!(
            classify(CheckRunOutcome::Fail {
                index: 1,
                exit_code: 2
            }),
            "fail",
            "ordinary nonzero child exit is a check failure"
        );
        assert_eq!(
            classify(CheckRunOutcome::Indeterminate {
                cause: IndeterminateCause::SignalTerminated
            }),
            "indeterminate",
            "signal termination is never classified as a command failure"
        );
        assert_eq!(
            classify(CheckRunOutcome::Indeterminate {
                cause: IndeterminateCause::LauncherFault
            }),
            "indeterminate",
            "launcher fault is never classified as a command failure"
        );
    }

    #[test]
    fn reject_reason_vocabulary_is_closed_and_exact() {
        let codes = [
            RejectReasonCode::VerifyNotDescendant,
            RejectReasonCode::VerifyTipMismatch,
            RejectReasonCode::VerifyContentRefused,
            RejectReasonCode::VerifyNoSentinel,
            RejectReasonCode::VerifyReservedPath,
            RejectReasonCode::VerifyAttestationMissing,
            RejectReasonCode::VerifyAttestationMismatch,
            RejectReasonCode::ChecksFailed,
            RejectReasonCode::ReviewUnsupportedInput,
            RejectReasonCode::ReviewInputTooLarge,
        ]
        .map(RejectReasonCode::as_str);
        assert_eq!(
            codes,
            [
                "verify_not_descendant",
                "verify_tip_mismatch",
                "verify_content_refused",
                "verify_no_sentinel",
                "verify_reserved_path",
                "verify_attestation_missing",
                "verify_attestation_mismatch",
                "checks_failed",
                "review_unsupported_input",
                "review_input_too_large",
            ],
            "the buyer rejection enum emits only the protocol vocabulary"
        );
    }

    /// Every feature name an argv turns on, collected across cargo's spellings of one flag.
    ///
    /// #737. Cargo accepts `--features a,b`, `--features=a,b`, `-F a,b`, `-F=a,b` and `-Fa,b`
    /// interchangeably, and treats spaces inside the value like commas. The guard below asserts
    /// that `live-mints` is not in the declared set; a reader that knows only the argv-position
    /// form asserts that only about rows spelled that way, so `--features=live-mints` would pass a
    /// check whose whole purpose is to refuse it. Normalise first, then test membership once —
    /// the membership question is about the feature, not about how the flag was written.
    fn declared_features(argv: &[String]) -> BTreeSet<String> {
        let mut features = BTreeSet::new();
        let mut parts = argv.iter();
        while let Some(part) = parts.next() {
            let value = if part == "--features" {
                // Argv-position: the value is the next element, and may be absent at the end.
                parts.next().cloned()
            } else if let Some(value) = part.strip_prefix("--features=") {
                Some(value.to_owned())
            } else if let Some(value) = part.strip_prefix("-F") {
                match value {
                    "" => parts.next().cloned(),
                    _ => Some(value.strip_prefix('=').unwrap_or(value).to_owned()),
                }
            } else {
                None
            };
            let Some(value) = value else { continue };
            features.extend(
                value
                    .split([',', ' '])
                    .filter(|feature| !feature.is_empty())
                    .map(str::to_owned),
            );
        }
        features
    }

    // #737. The normaliser is what the guard below stands on, so it is proven against every
    // spelling directly rather than only against the one spelling this repo happens to use. Each
    // row here is a form cargo would accept and act on; if any stops being read, a declaration
    // written that way becomes invisible to the `live-mints` ban.
    #[test]
    fn feature_flag_reader_sees_every_cargo_spelling_of_one_feature() {
        fn argv(parts: &[&str]) -> Vec<String> {
            parts.iter().map(|part| (*part).to_owned()).collect()
        }

        // Each row is a spelling cargo accepts and acts on. Every one of them turns `live-mints`
        // ON, so every one of them must be visible to the ban below.
        let live: [(&[&str], &str); 8] = [
            (&["cargo", "--features", "live-mints"], "argv-position"),
            (&["cargo", "--features=live-mints"], "equals"),
            (&["cargo", "-F", "live-mints"], "short argv-position"),
            (&["cargo", "-F=live-mints"], "short equals"),
            (&["cargo", "-Flive-mints"], "short attached"),
            (&["cargo", "--features=a,live-mints"], "equals list"),
            (&["cargo", "--features", "a live-mints"], "space list"),
            (&["cargo", "-Fa", "--features=live-mints"], "two flags"),
        ];
        for (parts, label) in live {
            assert!(
                declared_features(&argv(parts)).contains("live-mints"),
                "the {label} spelling turns `live-mints` on and must read as such: {parts:?}"
            );
        }

        let no_flag = argv(&["cargo", "test", "-p", "maxplayer-core"]);
        assert_eq!(
            declared_features(&no_flag),
            BTreeSet::new(),
            "a row that names no feature flag turns no feature on"
        );
        let wallet_only = argv(&["cargo", "--features=wallet"]);
        assert!(
            !declared_features(&wallet_only).contains("live-mints"),
            "reading a feature list must not invent members that are not in it"
        );
        let dangling = argv(&["cargo", "test", "--features"]);
        assert_eq!(
            declared_features(&dangling),
            BTreeSet::new(),
            "a trailing `--features` carrying no value is read as naming no feature"
        );
        let wallet_row = argv(&["cargo", "--features", "wallet"]);
        assert!(
            declared_features(&wallet_row).contains("wallet"),
            "the form this repo actually declares still reads: that is half (a) of the guard"
        );
    }

    /// The argv this repo accepts as running `dir`'s Node suite, compared element-wise.
    ///
    /// #709, third round. The first two versions asked what an argv MEANS — does some token name
    /// the directory, then does some token also look like a test action. Both were heuristics over
    /// tokens, and both shipped a false green: the first accepted `["true", "web/app"]`, the second
    /// accepted `npm --prefix web/app exec -- echo test`, because `test` appears as an operand of a
    /// command npm merely spawns. Patching each named counterexample does not converge. **Whether
    /// an arbitrary argv runs tests is not decidable by inspecting its tokens**, so any such reader
    /// admits a new false green forever.
    ///
    /// `.maxplayer/checks.toml` does not need that question answered. It declares a small fixed set
    /// of rows authored in this repo, so the decidable question is membership: **is this declared
    /// row one of the forms we accept?** Exact comparison has no heuristic to defeat.
    ///
    /// Adding a legitimate new spelling costs one deliberate edit here. That is the feature: it
    /// forces the judgement to be explicit and reviewed, instead of inferred by a reader that
    /// cannot carry it.
    ///
    /// There is deliberately no `node` form. `.maxplayer/checks.toml` declares `npm --prefix <dir>
    /// test` and says why it is not a bare `node --test <dir>`; on this tree that argv loads no tsx
    /// and runs no suite at all (measured, rc=1). Accepting a spelling this repo does not declare
    /// would be speculative generality whose only effect was to certify a dead command.
    fn accepted_suite_rows(dir: &str) -> [Vec<String>; 2] {
        let row = |parts: &[&str]| -> Vec<String> {
            parts
                .iter()
                .map(|part| if *part == "{dir}" { dir } else { part }.to_owned())
                .collect()
        };
        [
            row(&["npm", "--prefix", "{dir}", "test"]),
            row(&["npm", "--prefix", "{dir}", "run", "test"]),
        ]
    }

    /// Whether a declared argv is an accepted form for running `dir`'s Node suite.
    fn argv_runs_suite_in(argv: &[String], dir: &str) -> bool {
        accepted_suite_rows(dir)
            .iter()
            .any(|accepted| accepted.as_slice() == argv)
    }

    /// The argv this repo accepts as installing `dir`'s npm dependencies, compared element-wise.
    ///
    /// #709, third round. Same defect and same fix as `accepted_suite_rows`: the token-scanning
    /// version accepted `npm --prefix web/app exec -- echo ci`, because `ci` appeared as an operand
    /// after `--` rather than as npm's own subcommand.
    fn accepted_install_rows(dir: &str) -> [Vec<String>; 2] {
        let row = |parts: &[&str]| -> Vec<String> {
            parts
                .iter()
                .map(|part| if *part == "{dir}" { dir } else { part }.to_owned())
                .collect()
        };
        [
            row(&["npm", "ci", "--prefix", "{dir}"]),
            row(&["npm", "install", "--prefix", "{dir}"]),
        ]
    }

    /// Whether a declared argv is an accepted form for installing `dir`'s npm dependencies.
    fn argv_installs_in(argv: &[String], dir: &str) -> bool {
        accepted_install_rows(dir)
            .iter()
            .any(|accepted| accepted.as_slice() == argv)
    }

    // #709. The readers the two declaration guards stand on, proven against what they must accept
    // and — the part that matters — against every argv that has ever defeated an earlier version of
    // them. Each negative row below was a real false green at some point in this change's history;
    // they are kept as controls so a future "simplification" back to token scanning fails here
    // rather than in the gate that pays.
    #[test]
    fn suite_and_install_readers_accept_only_the_declared_forms() {
        fn argv(parts: &[&str]) -> Vec<String> {
            parts.iter().map(|part| (*part).to_owned()).collect()
        }

        // What must be accepted: the row this repo declares, and the `run test` spelling of it.
        assert!(argv_runs_suite_in(
            &argv(&["npm", "--prefix", "web/app", "test"]),
            "web/app"
        ));
        assert!(argv_runs_suite_in(
            &argv(&["npm", "--prefix", "web/network", "run", "test"]),
            "web/network"
        ));
        assert!(argv_installs_in(
            &argv(&["npm", "ci", "--prefix", "web/app"]),
            "web/app"
        ));
        // Every entry on an allowlist needs its own positive control. Without this one the
        // `install` row could be dropped or mistyped and no test would notice — an allowlist
        // entry that nothing asserts is indistinguishable from one that is not there.
        assert!(argv_installs_in(
            &argv(&["npm", "install", "--prefix", "web/app"]),
            "web/app"
        ));

        // Every row below names `web/app` and runs none of its tests. Each one is a false green
        // that a previous version of this reader accepted; the label says which idea it defeated.
        let not_a_suite_run: [(&[&str], &str); 11] = [
            (&["true", "web/app"], "no runner at all"),
            (&["echo", "web/app/test/"], "a runner that only prints"),
            (
                &["npm", "--prefix", "web/app", "exec", "--", "echo", "test"],
                "`test` as an operand of a command npm merely spawns",
            ),
            (
                &["npm", "--prefix", "web/app", "lint"],
                "an npm subcommand that is not a test",
            ),
            (&["npm", "--prefix", "web/app", "install"], "npm, installing"),
            (
                &["npm", "--prefix", "web/app", "run", "build"],
                "npm, building",
            ),
            (
                &["node", "--test", "web/app/test/"],
                "a node form this repo does not declare, which loads no tsx and runs no suite",
            ),
            (
                &["node", "--check", "web/app/test/spot.test.ts"],
                "node, syntax-checking",
            ),
            (
                &["cargo", "test", "-p", "maxplayer-core", "--locked", "--offline"],
                "a cargo row, which runs no Node suite: the premise of #709",
            ),
            (
                &["npm", "--prefix", "web/apparel", "test"],
                "a sibling directory whose name starts with this one",
            ),
            (&["npm", "--prefix", "web", "test"], "the parent directory"),
        ];
        for (parts, label) in not_a_suite_run {
            assert!(
                !argv_runs_suite_in(&argv(parts), "web/app"),
                "{label}: this argv does not run web/app's suite, and reading it as coverage is \
                 the #709 defect rebuilt inside the #709 fix: {parts:?}"
            );
        }

        // The two suites are different directories and one must never satisfy the other.
        assert!(!argv_runs_suite_in(
            &argv(&["npm", "--prefix", "web/network", "test"]),
            "web/app"
        ));

        let not_an_install: [(&[&str], &str); 4] = [
            (
                &["npm", "--prefix", "web/app", "exec", "--", "echo", "ci"],
                "`ci` as an operand of a command npm merely spawns",
            ),
            (
                &["npm", "--prefix", "web/app", "test"],
                "running the suite is not installing it",
            ),
            (
                &["npm", "ci", "--prefix", "web/network"],
                "installing a different package",
            ),
            (&["cargo", "fetch", "--locked"], "cargo installs no npm dependency"),
        ];
        for (parts, label) in not_an_install {
            assert!(
                !argv_installs_in(&argv(parts), "web/app"),
                "{label}: {parts:?}"
            );
        }
    }

    /// Whether a declared argv is allowed by the cargo-test `-p` rule.
    ///
    /// #753. The rule is cargo feature-unification: a `cargo test` row must name the one package
    /// it proves, so a red says which configuration failed. A node runner has no feature graph
    /// and no `-p`, so the predicate is gated on the toolchain it reasons about — not on whether
    /// the second token happens to be `test`.
    fn cargo_test_is_package_scoped(argv: &[String]) -> bool {
        let is_cargo = argv.first().map(String::as_str) == Some("cargo");
        let is_test = is_cargo && argv.get(1).map(String::as_str) == Some("test");
        let scoped = argv.iter().any(|part| part == "-p");
        !is_test || scoped
    }

    // #753. The narrowing must not weaken the cargo property, and must stop judging non-cargo
    // runners by cargo's shape. Proven here against argv, not against this repo's current
    // declaration — adding a web row that the guard polices is a separate change.
    #[test]
    fn cargo_test_scope_rule_is_about_cargo_not_the_second_token() {
        fn argv(parts: &[&str]) -> Vec<String> {
            parts.iter().map(|part| (*part).to_owned()).collect()
        }

        assert!(
            cargo_test_is_package_scoped(&argv(&["cargo", "test", "-p", "x"])),
            "a -p scoped cargo test is the form the rule requires"
        );
        assert!(
            !cargo_test_is_package_scoped(&argv(&["cargo", "test"])),
            "workspace-wide cargo test must still fail: that is the property being protected"
        );
        assert!(
            cargo_test_is_package_scoped(&argv(&["npm", "test"])),
            "[\"npm\", \"test\"] is not a cargo row and must not be rejected for lacking -p"
        );
        assert!(
            cargo_test_is_package_scoped(&argv(&["node", "--test", "web/app/test/"])),
            "node --test passes because it is not cargo, not because argv[1] starts with a dash"
        );
    }

    // THIS repository's own declaration, parsed by the real parser. Presence is fail-closed at
    // runtime — a malformed declaration refuses the job with `ENV_UNPROVISIONABLE` — so shipping
    // one that nothing has ever parsed would hand every contributor an execution failure. A
    // declaration no test reads is a claim.
    #[test]
    fn this_repos_own_declaration_parses_and_stays_hermetic() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../", ".maxplayer/checks.toml");
        let bytes = std::fs::read(path).expect("this repo ships .maxplayer/checks.toml");
        let declaration = parse_declaration(&bytes)
            .expect("our own declaration must parse")
            .expect("our own declaration must not be empty");

        assert_eq!(declaration.env_kind, EnvKind::NixFlake);
        assert_eq!(
            declaration.flake_path, ".",
            "the flake this repo declares is the one at its root"
        );
        assert!(!declaration.commands.is_empty());

        // §9.1: every declared command runs with NO network, and every declared TEST command names
        // the one package (and so the one feature configuration) it proves. A workspace-wide row
        // would re-unify features across crates and report a red without saying which
        // configuration produced it. This assertion exists so the declaration cannot be
        // "simplified" back to the whole-workspace form.
        //
        // #753. That intent is cargo feature-unification. `is_test` is therefore cargo's
        // `argv[1] == "test"`, not "the second token happens to be test": a node runner has no
        // `-p` and must not be accepted or rejected on the accident of that token. The predicate
        // is proven against cargo and non-cargo shapes in
        // `cargo_test_scope_rule_is_about_cargo_not_the_second_token`.
        for argv in &declaration.commands {
            assert!(
                cargo_test_is_package_scoped(argv),
                "a declared test command must be -p scoped, never workspace-wide: {argv:?}"
            );
        }

        // #720. Two halves of one guard, and neither is worth anything alone.
        //
        // (a) The money path must be DECLARED. `wallet` gates collect (tests/collect_integrity.rs),
        // the seller node and its store, buyer_fund, wallet_ops, payment. With no wallet row, all
        // of it ran zero times under the declared set and collect/settle integrity could be broken
        // with every check green — that was the state this repo shipped in.
        //
        // (b) `live-mints` must stay OUT of the declared set. It is the opt-in that carries the
        // four tests which reach a live third-party mint; enabling it here is exactly how (a) gets
        // "fixed" back into a suite that cannot pass without a network. Those four run in the
        // money-path CI job instead (.github/workflows/ci.yml), which has one.
        //
        // Red-on-revert, measured: drop the wallet row and (a) fails; append "live-mints" to its
        // feature list — in any spelling cargo accepts — and (b) fails.
        // #737. Both halves ask the same question — is this feature ON for this row — so both go
        // through `declared_features`, which normalises cargo's several spellings of the flag
        // before the membership test. Reading only the argv-position form left half (b) blind to
        // `--features=live-mints`: the guard names its subject in one spelling, and the subject
        // has more than one. The normaliser is proven spelling-by-spelling in
        // `feature_flag_reader_sees_every_cargo_spelling_of_one_feature`.
        let has_feature = |argv: &[String], name: &str| declared_features(argv).contains(name);
        let wallet_row = declaration.commands.iter().any(|argv| {
            argv.get(1).map(String::as_str) == Some("test")
                && argv.iter().any(|part| part == "maxplayer-core")
                && has_feature(argv, "wallet")
        });
        assert!(
            wallet_row,
            "the declared set must run maxplayer-core's wallet configuration — without it collect \
             and the seller node are covered by nothing: {:?}",
            declaration.commands
        );
        for argv in &declaration.commands {
            assert!(
                !has_feature(argv, "live-mints"),
                "`live-mints` reaches real mints over the network and can never be declared here \
                 (§9.1 runs every command with net denied): {argv:?}"
            );
        }

        // #709. This file is the CONTRIBUTION gate — the set a seller's attestation runs from the
        // pinned base with the network denied — and it is what a delivery is PAID against. It
        // declared five cargo rows and no Node row, so every test in web/app and web/network ran
        // zero times under the declared set: a delivery could regress the market terminal and
        // attest GREEN. CI catches that break on a pull request to main; the gate that pays did
        // not. Same shape as the #720 wallet gap, and a money defect for the same reason.
        //
        // Both suites, not one. They are separate npm packages with separate runners: web/app is
        // TypeScript run through tsx, web/network is plain ESM with zero dependencies. A guard
        // that named only one would leave the other exactly as uncovered as before.
        //
        // Asked through `argv_runs_suite_in`, which compares the whole argv element-wise against
        // the small set of forms this repo declares — proven against those forms and against every
        // argv that defeated an earlier reader, in
        // `suite_and_install_readers_accept_only_the_declared_forms`.
        for suite in ["web/app", "web/network"] {
            assert!(
                declaration
                    .commands
                    .iter()
                    .any(|argv| argv_runs_suite_in(argv, suite)),
                "the declared set must run {suite}'s Node suite — without it a delivery can \
                 regress the web tree and still attest green: {:?}",
                declaration.commands
            );
        }

        // #709 re-grade, maxplayer's finding. web/app's suite runs its TypeScript through tsx, a
        // lockfile-pinned devDependency, so the declared row cannot execute unless something
        // installs node_modules first. `prepare` MAY use the network and the commands MAY NOT
        // (protocol-v1 §9.1), so the install can only live there. Guarding `commands` alone left
        // that row covered by nothing: deleting it kept every test green while the web/app row
        // stopped being able to run at all — rc=127, `tsc: command not found`, measured.
        assert!(
            declaration
                .prepare
                .iter()
                .any(|argv| argv_installs_in(argv, "web/app")),
            "web/app's suite needs its node_modules installed in `prepare`, or the declared row \
             cannot execute — a declared row that cannot run is worse than no row: {:?}",
            declaration.prepare
        );
    }

    // #709 re-grade. The red this change was written against, made MECHANICAL.
    //
    // The original proof that the guard catches the defect was a terminal paste in a pull request
    // body: true when it was taken, unreadable afterwards, and impossible for CI to re-check. This
    // reconstructs the exact shape this repo shipped at d4ccc7f — five cargo rows, no Node row —
    // and asserts the guard rejects it. That turns a one-time claim into a property CI re-proves
    // on every run, which is what the red was ever supposed to buy.
    //
    // It is built from a literal rather than read from git, so it keeps holding after the base
    // commit ages out of anyone's memory.
    #[test]
    fn the_five_cargo_row_declaration_this_repo_shipped_is_rejected() {
        let shipped: Vec<Vec<String>> = [
            &["cargo", "build", "--locked"][..],
            &["cargo", "test", "-p", "maxplayer-core", "--locked", "--offline"][..],
            &[
                "cargo",
                "test",
                "-p",
                "maxplayer-core",
                "--features",
                "acp",
                "--locked",
                "--offline",
            ][..],
            &[
                "cargo",
                "test",
                "-p",
                "maxplayer-core",
                "--features",
                "wallet",
                "--locked",
                "--offline",
            ][..],
            &["cargo", "test", "-p", "maxplayer", "--locked", "--offline"][..],
        ]
        .iter()
        .map(|argv| argv.iter().map(|part| (*part).to_owned()).collect())
        .collect();

        for suite in ["web/app", "web/network"] {
            assert!(
                !shipped.iter().any(|argv| argv_runs_suite_in(argv, suite)),
                "the five-cargo-row set runs no Node suite — if the guard accepts it, the guard \
                 has stopped catching the defect it was written for ({suite})"
            );
        }

        // And the same set carries no npm install either, so the prepare guard has a red too.
        let no_prepare: Vec<Vec<String>> = vec![vec!["cargo".to_owned(), "fetch".to_owned()]];
        assert!(
            !no_prepare
                .iter()
                .any(|argv| argv_installs_in(argv, "web/app")),
            "`cargo fetch` alone installs no npm dependency: the prepare guard must fail on it"
        );
    }

    /// How many lines of `text` have exactly `token` as their content, ignoring anything from the
    /// first `#` onwards.
    ///
    /// #709. Purely lexical, and named that way on purpose. It reads LINES and knows nothing about
    /// Nix: a bare `nodejs_22` line inside an indented string satisfies it exactly as a list
    /// element does — measured. An earlier name and doc said "declare" and "bare package element",
    /// which asserted structure this cannot see.
    fn lines_matching_exactly(text: &str, token: &str) -> usize {
        text.lines()
            .filter(|line| {
                let code = line.split('#').next().unwrap_or("");
                code.trim() == token
            })
            .count()
    }

    // #709. The declared npm rows run inside the flake devshell (§9.1), and at d4ccc7f that shell
    // held a Rust toolchain and nothing else — no node, no npm. So the rows this change adds could
    // not have executed there. Delete `nodejs_22` and, without this test, every other test here
    // still passes while the declared rows quietly become unrunnable.
    //
    // WHAT THIS PROVES, EXACTLY: `flake.nix` contains exactly one line whose trimmed content is
    // exactly `nodejs_22`. That is a LEXICAL claim about the file's lines, and it is the whole
    // claim.
    //
    // WHAT IT DOES NOT PROVE, and each of these has at some point been written here as if it did:
    //   * Not that the line is a Nix DECLARATION. This reader has no Nix awareness — a bare
    //     `nodejs_22` line inside an indented string satisfies it exactly as a list element does.
    //     Measured.
    //   * Not WHICH devshell owns it. A second shell could hold the only occurrence.
    //   * Not that anything EXECUTES. It says nothing about whether the devshell evaluates, or
    //     whether entering it yields a working `npm`.
    //
    // Why it claims so little, deliberately. Three readers tried to bind the package to the
    // DEFAULT shell by reading this file as text, and valid Nix defeated each one. A substring
    // search matched prose. A brace-balanced block ended early on `shellHook = "echo }"`. Bounding
    // the region by the next `mkShell` truncated on that word inside a COMMENT and — worse — read
    // a package list written inside a STRING as a real one, reporting a package the shell does not
    // have. All three measured.
    //
    // That is the class this file already learned for argv: **structure cannot be decided by
    // inspecting text.** Substrings are to Nix what tokens were to argv. Binding the element to
    // the default shell needs a Nix parser, and this crate has no other reason to carry one. So
    // this guard is a TRIPWIRE on that line leaving the file, it says so where it is asserted,
    // and a guard that overstated its reach is the defect this whole change exists to close.
    //
    // The count is exactly one, not at least one: a second matching line elsewhere would
    // otherwise keep this green while the real one moved out of the default shell's list.
    #[test]
    fn the_flake_declares_the_node_the_check_rows_need() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../", "flake.nix");
        let text = std::fs::read_to_string(path).expect("this repo ships flake.nix at its root");
        assert_eq!(
            lines_matching_exactly(&text, "nodejs_22"),
            1,
            "flake.nix must contain exactly one line whose trimmed content is exactly \
             `nodejs_22` — without it .maxplayer/checks.toml's npm rows cannot execute in the \
             environment they are declared against. This check is LEXICAL: it does not prove the \
             line is a Nix declaration (an indented string satisfies it too), it does not prove \
             which devshell owns it, and it is not execution proof."
        );
    }

    // #709. The reader, proven against the drift it exists to catch. Each fixture is a way the
    // token can stop being present as a bare line while the file still mentions it.
    #[test]
    fn line_reader_counts_exact_content_not_mentions() {
        const IN_LIST: &str = r#"
            packages = with pkgs; [
              cargo
              nodejs_22
            ];
"#;
        assert_eq!(
            lines_matching_exactly(IN_LIST, "nodejs_22"),
            1,
            "a line whose content is exactly the token counts once"
        );

        const COMMENT_ONLY: &str = r#"
            packages = with pkgs; [
              cargo
              # we should probably add nodejs_22 here one day
            ];
"#;
        assert_eq!(
            lines_matching_exactly(COMMENT_ONLY, "nodejs_22"),
            0,
            "text after a `#` is ignored, so a token named only in prose does not count — the \
             drift that removes a package most often leaves a comment behind"
        );

        const COMMENTED_OUT: &str = r#"
            packages = with pkgs; [
              cargo
              # nodejs_22
            ];
"#;
        assert_eq!(
            lines_matching_exactly(COMMENTED_OUT, "nodejs_22"),
            0,
            "a commented-out line has no content before the `#`, so it counts zero — to a \
             devshell that is the same thing as deletion"
        );

        const DUPLICATED: &str = r#"
            packages = with pkgs; [
              nodejs_22
            ];
            other = [
              nodejs_22
            ];
"#;
        assert_eq!(
            lines_matching_exactly(DUPLICATED, "nodejs_22"),
            2,
            "a second matching line must be visible, so a stray duplicate cannot keep the guard \
             green while the real one moves elsewhere"
        );

        const ABSENT: &str = "packages = with pkgs; [ cargo ];";
        assert_eq!(
            lines_matching_exactly(ABSENT, "nodejs_22"),
            0,
            "a file with no matching line counts zero"
        );
    }
}
