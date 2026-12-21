//! Chat work on this seller: the same agent, tools, sandbox and slots as a marketplace job, without
//! an offer, award, delivery or payment. Chat platforms (see [crate::buzz]) call it.
use super::*;
use crate::buzz::service::{Desk, Failure, Screen, Settings, handle, serve};

pub(super) struct Chat(Arc<SellerNodeRunner>);

/// Serve the communities this seller was added to, until the task is aborted.
pub(super) fn start(runner: &Arc<SellerNodeRunner>) -> tokio::task::JoinHandle<()> {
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
    tokio::task::spawn_local(serve(settings, std::rc::Rc::new(Chat::new(runner))))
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
