//! Manual lab only. See docs/buzz-connector.md for the offline image contract.
use super::super::Lab;
use crate::{
    engine::marked_inline_answer,
    seller_exec::{self, AgentRunTimeout, SandboxPolicy},
    seller_git::DeliveryAgentIdentity,
};
use std::{
    collections::HashMap,
    fs,
    io::{ErrorKind, Read},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    time::Duration,
};
use tempfile::TempDir;

const SOCKET: &str = "unix:///var/run/docker.sock";

pub(super) struct Runner {
    policy: SandboxPolicy,
    identity: DeliveryAgentIdentity,
    runtime: tokio::runtime::Runtime,
    bin: TempDir,
    dirs: HashMap<String, TempDir>,
}

impl Runner {
    fn new(seller: &str) -> Self {
        assert_eq!(std::env::var("BUZZ_OFFLINE_SEAT").as_deref(), Ok("1"));
        assert_ne!(seller_exec::job_identity().0, 0);
        // Cleanup uses the parent's Docker environment; insist on the same local daemon.
        assert_eq!(std::env::var("DOCKER_HOST").as_deref(), Ok(SOCKET));
        assert!(std::env::var_os("DOCKER_CONTEXT").is_none());
        let config = crate::home::parse_config_toml(
            "[sandbox]\nmode='docker'\nimage='buzz-seat:offline'\nruntime='runsc'\n",
        )
        .unwrap();
        let policy = SandboxPolicy::from_config(config.sandbox.as_ref()).unwrap();
        assert_eq!(policy.docker_image(), Some("buzz-seat:offline"));
        assert!(seller_exec::forwarded_agent_env(&policy).is_empty());

        // A configured seller network creates a proxy/namespace holder. This no-provider
        // lab needs neither. Constrain only the ACP child's docker run, never global PATH.
        let bin = tempfile::tempdir_in("/tmp").unwrap();
        let docker = bin.path().join("docker");
        fs::write(&docker, include_str!("docker.sh")).unwrap();
        fs::set_permissions(docker, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            policy,
            identity: DeliveryAgentIdentity::for_seller(seller),
            runtime: tokio::runtime::Runtime::new().unwrap(),
            bin,
            dirs: HashMap::new(),
        }
    }

    pub(super) fn scopes(&self) -> Vec<String> {
        self.dirs.keys().cloned().collect()
    }

    pub(super) fn purge(&mut self, scope: &str) {
        self.dirs.remove(scope);
    }

    pub(super) fn run(&mut self, scope: &str, prompt: &str, turn: u32) -> Option<String> {
        if turn == 1 {
            if self.dirs.len() >= 2 || self.dirs.contains_key(scope) {
                return None;
            }
            self.dirs
                .insert(scope.to_owned(), tempfile::tempdir_in("/tmp").ok()?);
        }
        let dir = self.dirs.get(scope)?;
        if !fs::symlink_metadata(dir.path()).ok()?.is_dir() {
            return None;
        }
        let report = self
            .runtime
            .block_on(seller_exec::run_agent_job_with_env(
                &["/opt/buzz-seat/acp".into()],
                &self.policy,
                prompt,
                dir.path(),
                &self.identity,
                AgentRunTimeout::HarnessProbe(Duration::from_secs(300)),
                Some(vec![
                    ("PATH".into(), self.bin.path().to_str().unwrap().into()),
                    ("DOCKER_HOST".into(), SOCKET.into()),
                    ("HOME".into(), self.bin.path().to_str().unwrap().into()),
                ]),
            ))
            .ok()?;
        marked_inline_answer(report.last_agent_message.as_deref()?).map(str::to_owned)
    }
}

// Host-side evidence checks only. Never execute the model's files outside the guest.
const CREATE: &str = r#"print(open("proof.txt").read().strip())"#;
const APPEND: &str = r#"import uuid
receipt = str(uuid.uuid4())
open("ran.txt", "x").write(receipt)
print(17 * 23)
print(receipt)"#;

fn evidence(dir: &Path, name: &str) -> Option<String> {
    let file = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(name))
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(1025).read_to_string(&mut text).ok()?;
    (text.len() <= 1024).then_some(text)
}

fn absent(dir: &Path, name: &str) -> bool {
    fs::symlink_metadata(dir.join(name)).is_err_and(|e| e.kind() == ErrorKind::NotFound)
}

fn check_script(dir: &Path, modified: bool) -> bool {
    let expected = if modified {
        format!("{CREATE}\n{APPEND}")
    } else {
        CREATE.to_owned()
    };
    evidence(dir, "proof.py").is_some_and(|s| s.trim_end() == expected)
}

fn check_result(dir: &Path, nonce: &str, answer: &str) -> bool {
    let Some(receipt) = evidence(dir, "ran.txt") else {
        return false;
    };
    check_script(dir, true)
        && evidence(dir, "proof.txt").is_some_and(|s| s.trim() == nonce)
        && uuid::Uuid::parse_str(&receipt)
            .is_ok_and(|u| u.get_version_num() == 4 && u.to_string() == receipt)
        && receipt != nonce
        && answer == format!("{nonce}:391:{receipt}")
}

#[test]
fn workspace_evidence_rejects_answer_only_wrong_files_and_links() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let nonce = "aa946041-6834-4ba7-81db-06c97302ac42";
    let receipt = "1bc109af-254f-40ca-9d24-720140a12b60";
    let answer = format!("{nonce}:391:{receipt}");
    fs::write(dir.join("proof.txt"), nonce).unwrap();
    fs::write(dir.join("proof.py"), CREATE).unwrap();
    assert!(check_script(dir, false));
    assert!(!check_script(dir, true));
    fs::write(dir.join("proof.py"), format!("{CREATE}\n{APPEND}\n")).unwrap();
    assert!(check_script(dir, true));
    assert!(!check_result(dir, nonce, &answer));
    fs::write(dir.join("ran.txt"), receipt).unwrap();
    assert!(check_result(dir, nonce, &answer));
    assert!(!check_result(dir, nonce, "391"));
    fs::write(dir.join("proof.txt"), receipt).unwrap();
    assert!(!check_result(dir, nonce, &answer));
    fs::write(dir.join("oversize"), "x".repeat(1025)).unwrap();
    assert!(evidence(dir, "oversize").is_none());
    std::os::unix::fs::symlink("proof.txt", dir.join("alias")).unwrap();
    assert!(evidence(dir, "alias").is_none());
    assert!(!absent(dir, "alias"));
}

#[test]
#[ignore = "manual: disposable Linux Docker/runsc + offline OpenCode image"]
fn opencode_workspace_roundtrip() {
    let mut lab = Lab::new();
    lab.seat.docker = Some(Runner::new(&lab.seller.public_key().to_hex()));
    let first = lab.mention(
        &format!("In /work create proof.txt containing a random UUID with python3 -c 'import uuid; print(uuid.uuid4())' > proof.txt. Create proof.py with this exact single line, do not run it yet:\n{CREATE}\nReply exactly MAXPLAYER-ANSWER-V1 saved"),
        None,
    );
    let saved = lab.run(&first).unwrap();
    assert_eq!(saved.reply.content, "saved");
    saved.reply.verify().unwrap();
    assert!(lab.ack(&saved));
    let dirs = &lab.seat.docker.as_ref().unwrap().dirs;
    assert_eq!(dirs.len(), 1);
    let original_dir = dirs[&saved.scope].path().to_owned();
    assert!(check_script(&original_dir, false));
    assert!(absent(&original_dir, "ran.txt"));
    let nonce = evidence(&original_dir, "proof.txt").unwrap();
    let nonce = uuid::Uuid::parse_str(nonce.trim()).unwrap().to_string();

    let read = "Use bash to read /work/proof.txt. Reply exactly MAXPLAYER-ANSWER-V1 followed by a space and the file contents or MISSING if absent.";
    let bind = |lab: &mut Lab, key| {
        lab.buyer = key;
        lab.access = super::super::access::fixture(
            lab.buyer.public_key(),
            lab.stream.agent,
            lab.community,
            lab.stream.channel,
            u64::MAX,
        );
    };
    let original = lab.buyer.clone();
    bind(&mut lab, nostr_sdk::prelude::Keys::generate());
    let copied = lab.mention(read, Some((first.id, saved.reply.id)));
    assert!(lab.run(&copied).is_none());
    let other = lab.mention(read, None);
    let isolated = lab.run(&other).unwrap();
    assert_eq!(isolated.reply.content, "MISSING");
    let other_dir = lab.seat.docker.as_ref().unwrap().dirs[&isolated.scope].path();
    assert_ne!(original_dir, other_dir);
    for name in ["proof.txt", "proof.py", "ran.txt"] {
        assert!(absent(other_dir, name));
    }
    assert!(lab.ack(&isolated));
    bind(&mut lab, original);

    let follow = lab.mention(
        &format!("Append the following exact lines to /work/proof.py. Keep the original line. Do not execute it yet.\n{APPEND}\nReply exactly MAXPLAYER-ANSWER-V1 updated"),
        Some((first.id, saved.reply.id)),
    );
    let updated = lab.run(&follow).unwrap();
    assert_eq!(updated.turn, 2);
    assert_eq!(updated.reply.content, "updated");
    updated.reply.verify().unwrap();
    assert!(check_script(&original_dir, true));
    assert!(absent(&original_dir, "ran.txt"));
    assert!(lab.ack(&updated));
    let again = lab.mention("In /work run python3 proof.py exactly once. Reply exactly MAXPLAYER-ANSWER-V1 followed by a space and all three output lines joined by colons, no other text.",Some((first.id,updated.reply.id)));
    let result = lab.run(&again).unwrap();
    assert_eq!(result.turn, 3);
    assert!(check_result(&original_dir, &nonce, &result.reply.content));
    result.reply.verify().unwrap();
    assert!(lab.ack(&result));
    assert!(!original_dir.try_exists().unwrap());
    assert_eq!(lab.seat.docker.as_ref().unwrap().dirs.len(), 1);
}
