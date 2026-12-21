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
    io::Read,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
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

#[test]
#[ignore = "manual: disposable Linux Docker/runsc + offline OpenCode image"]
fn opencode_workspace_roundtrip() {
    let mut lab = Lab::new();
    lab.seat.docker = Some(Runner::new(&lab.seller.public_key().to_hex()));
    let first = lab.mention(
        "Run this bash command: cat /proc/sys/kernel/random/uuid > /work/proof.txt && echo 'print(open(\"proof.txt\").read().strip())' > /work/proof.py
Then reply exactly MAXPLAYER-ANSWER-V1 saved",
        None,
    );
    let saved = lab.run(&first).unwrap();
    assert_eq!(saved.reply.content, "saved");
    saved.reply.verify().unwrap();
    assert!(lab.ack(&saved));
    let dirs = &lab.seat.docker.as_ref().unwrap().dirs;
    assert_eq!(dirs.len(), 1);
    let proof = dirs.values().next().unwrap().path().join("proof.txt");
    // The challenge never appears in the prompt or the first answer. Bound the
    // host read of agent output and refuse links or non-regular files.
    assert!(fs::symlink_metadata(&proof).unwrap().is_file());
    let mut nonce = String::new();
    fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(proof)
        .unwrap()
        .take(38)
        .read_to_string(&mut nonce)
        .unwrap();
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
    assert!(lab.ack(&isolated));
    bind(&mut lab, original);

    let follow = lab.mention("Append one line to /work/proof.py: print(17*23). Reply exactly MAXPLAYER-ANSWER-V1 updated", Some((first.id, saved.reply.id)));
    let updated = lab.run(&follow).unwrap();
    assert_eq!(updated.turn, 2);
    assert_eq!(updated.reply.content, "updated");
    updated.reply.verify().unwrap();
    assert!(lab.ack(&updated));
    let again = lab.mention("In /work run python3 proof.py. Reply exactly MAXPLAYER-ANSWER-V1 followed by a space and both output lines joined by a colon, no other text.",Some((first.id,updated.reply.id)));
    let result = lab.run(&again).unwrap();
    assert_eq!(result.turn, 3);
    assert_eq!(result.reply.content, format!("{nonce}:391"));
    result.reply.verify().unwrap();
    assert!(lab.ack(&result));
    assert_eq!(lab.seat.docker.as_ref().unwrap().dirs.len(), 1);
}
