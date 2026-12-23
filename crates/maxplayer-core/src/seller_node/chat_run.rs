//! Chat work on this seller: the same agent, tools, sandbox and slots as a marketplace job, without
//! an offer, award, delivery or payment. Chat platforms (see [crate::buzz]) call it.
use super::*;
use crate::buzz::service::{Desk, Failure, Screen, Settings, handle, serve};

pub(super) struct Chat(Arc<SellerNodeRunner>);

/// Private messages on their way to the chat service, which looks for invites in them.
pub(super) struct Invites {
    on: Arc<std::sync::atomic::AtomicBool>,
    tx: tokio::sync::mpsc::Sender<nostr_sdk::Event>,
    rx: Mutex<Option<tokio::sync::mpsc::Receiver<nostr_sdk::Event>>>,
}

impl Invites {
    pub(super) fn new() -> Self {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        Self {
            on: Arc::default(),
            tx,
            rx: Mutex::new(Some(rx)),
        }
    }

    pub(super) fn accepted(&self) -> bool {
        self.on.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Never waits: payments are handled on the same path.
    pub(super) fn offer(&self, event: &nostr_sdk::Event) {
        if self.accepted() && event.content.len() <= 16384 && event.tags.len() == 1 {
            let _ = self.tx.try_send(event.clone());
        }
    }
}

/// Serve the communities this seller was added to, until the task is aborted.
pub(super) fn start(runner: &Arc<SellerNodeRunner>) -> tokio::task::JoinHandle<()> {
    let invites = runner
        .chat_invites
        .rx
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    // A second start on one runner has nothing to receive; a closed channel says the same.
    let invites = invites.unwrap_or_else(|| tokio::sync::mpsc::channel(1).1);
    let home = runner.node.home();
    let sessions = &home.config.sessions;
    let settings = Settings {
        home: home.root.clone(),
        signer: runner.node.signer().clone(),
        name: handle(
            home.config.profile.as_ref().and_then(|p| p.name.as_deref()),
            &runner.seller_pubkey.to_hex(),
        ),
        lifetime: sessions.lifetime_secs,
        disk_budget: sessions.disk_budget(),
    };
    tokio::task::spawn_local(serve(
        settings,
        std::rc::Rc::new(Chat::new(runner)),
        invites,
        Arc::clone(&runner.chat_invites.on),
    ))
}

impl Chat {
    pub(super) fn new(runner: &Arc<SellerNodeRunner>) -> Self {
        Self(Arc::clone(runner))
    }
}

#[async_trait::async_trait(?Send)]
impl Desk for Chat {
    fn draining(&self) -> bool {
        self.0.drain.is_requested()
    }

    fn slot(&self) -> Option<Box<dyn std::any::Any>> {
        let permit = self.0.slots.permits.clone().try_acquire_owned().ok()?;
        // Counted like a job, so a drain waits for it.
        Some(Box::new((
            permit,
            ExecutionGuard::enter(&self.0.slots.executions),
        )))
    }

    async fn screen(&self, event: nostr_sdk::Event) -> Screen {
        let node = &self.0.node;
        let check = crate::review::team::buzz_pass(
            &node.home().config,
            &self.0.client,
            node.signer(),
            event,
        );
        match tokio::time::timeout(Duration::from_secs(60), check).await {
            Ok(Ok(())) => Screen::Pass,
            Ok(Err(reason)) if crate::review::state::terminal(&reason) => Screen::Refused,
            Ok(Err(reason)) => {
                opline!("seller chat: safety check unavailable ({reason})");
                Screen::Unavailable
            }
            Err(_) => {
                opline!("seller chat: safety check timed out");
                Screen::Unavailable
            }
        }
    }

    async fn run(&self, id: &str, prompt: &str) -> Result<String, Failure> {
        self.0.chat_turn(id, prompt).await
    }

    async fn picture(&self) -> Option<String> {
        let relay = self.0.own_relay().await.ok()?;
        let filter = Filter::new()
            .author(self.0.seller_pubkey)
            .kind(Kind::Metadata)
            .limit(1);
        let read = read_stored(&relay, vec![filter], Duration::from_secs(20)).await;
        let profile = read
            .into_events()
            .into_iter()
            .max_by_key(|e| e.created_at)?;
        let data: serde_json::Value = serde_json::from_str(&profile.content).ok()?;
        let picture = data["picture"].as_str().filter(|p| !p.is_empty())?;
        if !crate::profile::is_inline_picture(picture) {
            static TOLD: std::sync::Once = std::sync::Once::new();
            TOLD.call_once(|| {
                opline!(
                    "seller chat: the profile picture cannot be copied to Buzz; set it with maxplayer \
                     profile set --picture <image file>"
                )
            });
            return None;
        }
        Some(picture.to_owned())
    }
}

impl SellerNodeRunner {
    async fn chat_turn(&self, id: &str, prompt: &str) -> Result<String, Failure> {
        let home = self.node.home();
        let fail = |reason: &dyn std::fmt::Display| {
            opline!("seller chat {id}: {reason}");
            Failure::Failed
        };
        let seller = home.config.seller.as_ref().ok_or(Failure::NoAgent)?;
        // Anyone in the community can ask, so never on the bare host.
        let sandbox =
            SandboxPolicy::from_config(home.config.sandbox.as_ref()).map_err(|e| fail(&e))?;
        if sandbox.docker_image().is_none() {
            opline!("seller chat {id}: refused, chat work needs [sandbox] mode = \"docker\"");
            return Err(Failure::NoAgent);
        }
        let (index, argv) = {
            let selected = self.agents.dispatch_acp(None).ok_or(Failure::NoAgent)?;
            (selected.index, selected.agent.argv.clone())
        };
        let workdir = job_workdir(home, id);
        std::fs::create_dir_all(&workdir).map_err(|e| fail(&e))?;
        // The name is reused by every turn of the thread; a killed daemon may have left one behind.
        let stale = crate::seller_exec::job_container_name(id);
        let _ = tokio::task::spawn_blocking(move || {
            crate::seller_exec::remove_only(
                &mut crate::seller_exec::RealDockerCli,
                &stale,
                "chat turn",
            )
        })
        .await;
        let tools = self.attach_held_tools(id).await.map_err(|e| fail(&e))?;
        let attachments = crate::seller_exec::JobAttachments::merge(
            tools
                .iter()
                .map(crate::held_tool::JobToolEndpoint::attachments),
        );
        let remaining = seller
            .job_timeout_secs
            .unwrap_or(crate::seller::DEFAULT_JOB_TIMEOUT_SECS);
        let identity = DeliveryAgentIdentity::for_seller(&self.seller_pubkey.to_hex());
        let report = run_agent_job_in_env(
            &argv,
            &sandbox,
            prompt,
            &workdir,
            &identity,
            AgentRunTimeout::JobDeadline {
                remaining: Duration::from_secs(remaining),
                deadline_unix: now_unix().max(0) as u64 + remaining,
            },
            None,
            attachments,
            None,
        )
        .await;
        for tool in tools {
            if let Err(error) = tool.detach().await {
                opline!("seller chat {id}: {error}");
            }
        }
        let report = report.map_err(|error| match error {
            ExecError::DeadlineExceeded => Failure::TimedOut,
            other => fail(&other),
        })?;
        self.agents
            .record_model(index, report.usage.as_ref().and_then(|u| u.model.clone()));
        report
            .last_agent_message
            .ok_or_else(|| fail(&"the agent said nothing"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr_sdk::prelude::{EventBuilder, Tag};

    #[test]
    fn private_messages_are_passed_on_only_while_invites_are_on() {
        let invites = Invites::new();
        let mut rx = invites.rx.lock().unwrap().take().unwrap();
        let keys = Keys::generate();
        let message = |len: usize| {
            EventBuilder::new(Kind::GiftWrap, "x".repeat(len))
                .tag(Tag::public_key(Keys::generate().public_key()))
                .sign_with_keys(&keys)
                .unwrap()
        };
        invites.offer(&message(10));
        assert!(rx.try_recv().is_err(), "off by default");
        invites.on.store(true, std::sync::atomic::Ordering::Relaxed);
        invites.offer(&message(20_000));
        assert!(rx.try_recv().is_err(), "too large to be an invite");
        // A flood is dropped instead of holding up payments.
        for _ in 0..100 {
            invites.offer(&message(10));
        }
        assert_eq!(std::iter::from_fn(|| rx.try_recv().ok()).count(), 16);
    }
}
