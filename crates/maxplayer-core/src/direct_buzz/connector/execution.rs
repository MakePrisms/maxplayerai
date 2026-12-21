//! Offline connector fixture only. Policy flags model local configuration, not
//! sandbox attestation. The default seat is in memory. Only the ignored Docker
//! gate installs the real runner; its failures never fall through to the fixture.

#[cfg(all(feature = "acp", target_os = "linux"))]
mod docker;

use crate::seller_node::shutdown::DrainSignal;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::Semaphore;

pub(super) struct Seat {
    connector_enabled: bool,
    hook_enabled: bool,
    isolated: bool,
    slots: Arc<Semaphore>,
    drain: DrainSignal,
    #[cfg(all(feature = "acp", target_os = "linux"))]
    docker: Option<docker::Runner>,
    workspaces: HashMap<String, String>,
}

pub(super) fn fixture() -> Seat {
    Seat {
        connector_enabled: true,
        hook_enabled: false,
        isolated: true,
        slots: Arc::new(Semaphore::new(1)),
        drain: DrainSignal::new(),
        #[cfg(all(feature = "acp", target_os = "linux"))]
        docker: None,
        workspaces: HashMap::new(),
    }
}

impl Seat {
    /// The caller supplies the canonical scope, never a path from the prompt.
    pub(super) fn run(&mut self, scope: &str, prompt: &str) -> Option<String> {
        if scope.trim().is_empty() || !self.connector_enabled || self.hook_enabled || !self.isolated
        {
            return None;
        }
        let _permit = self.slots.try_acquire().ok()?;
        if self.drain.is_requested() {
            return None;
        }

        #[cfg(all(feature = "acp", target_os = "linux"))]
        if let Some(runner) = &mut self.docker {
            return runner.run(scope, prompt);
        }

        match prompt {
            "write alpha" => {
                self.workspaces.insert(scope.into(), "alpha".into());
                Some("saved".into())
            }
            "append beta" => {
                self.workspaces
                    .entry(scope.into())
                    .or_default()
                    .push_str("beta");
                Some("updated".into())
            }
            "read" => Some(
                self.workspaces
                    .get(scope)
                    .cloned()
                    .unwrap_or_else(|| "empty".into()),
            ),
            _ => None,
        }
    }

    pub(super) fn drain(&mut self) {
        self.drain.request("connector fixture draining");
    }
}

#[test]
fn workspace_persists_only_within_scope_and_only_exact_prompts_run() {
    let mut seat = fixture();
    assert_eq!(seat.run("a", "write alpha").as_deref(), Some("saved"));
    assert_eq!(seat.run("a", "append beta").as_deref(), Some("updated"));
    assert_eq!(seat.run("b", "read").as_deref(), Some("empty"));
    assert_eq!(seat.run("", "write alpha"), None);
    assert_eq!(seat.run("a", "write alpha\nread"), None);
    assert_eq!(seat.run("a", "read").as_deref(), Some("alphabeta"));
}

#[test]
fn only_an_explicit_isolated_connector_without_a_hook_can_run() {
    for (connector_enabled, hook_enabled, isolated) in [
        (false, false, true),
        (false, true, true),
        (true, true, true),
        (true, false, false),
    ] {
        let mut seat = Seat {
            connector_enabled,
            hook_enabled,
            isolated,
            ..fixture()
        };
        assert_eq!(seat.run("a", "write alpha"), None);
        assert!(seat.workspaces.is_empty());
    }
}

#[test]
fn saturation_is_temporary_but_drain_is_permanent() {
    let mut seat = fixture();
    let busy = seat.slots.clone().try_acquire_owned().unwrap();
    assert_eq!(seat.run("a", "write alpha"), None);
    drop(busy);
    assert_eq!(seat.run("a", "read").as_deref(), Some("empty"));
    seat.drain();
    seat.drain();
    assert_eq!(seat.run("a", "write alpha"), None);
    assert_eq!(seat.run("a", "read"), None);
    assert!(seat.workspaces.is_empty());
}
