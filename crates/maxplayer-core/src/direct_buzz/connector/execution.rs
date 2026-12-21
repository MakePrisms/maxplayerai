//! Offline connector fixture only. Policy flags model local configuration, not
//! sandbox attestation. The default seat is in memory. Only the ignored Docker
//! gate installs the real runner; its failures never fall through to the fixture.

#[cfg(all(feature = "acp", target_os = "linux"))]
mod docker;

use crate::seller_node::run::connector_slots::{Lease, Slots};
use crate::seller_node::shutdown::DrainSignal;
use std::collections::HashMap;

pub(super) struct Seat {
    connector_enabled: bool,
    hook_enabled: bool,
    isolated: bool,
    pub(super) slots: Slots,
    pub(super) drain: DrainSignal,
    #[cfg(all(feature = "acp", target_os = "linux"))]
    docker: Option<docker::Runner>,
    workspaces: HashMap<String, String>,
}

pub(super) fn fixture() -> Seat {
    Seat {
        connector_enabled: true,
        hook_enabled: false,
        isolated: true,
        slots: Slots::single(),
        drain: DrainSignal::new(),
        #[cfg(all(feature = "acp", target_os = "linux"))]
        docker: None,
        workspaces: HashMap::new(),
    }
}

impl Seat {
    pub(super) fn enter(&self) -> Option<Lease> {
        if !self.connector_enabled || self.hook_enabled || !self.isolated {
            return None;
        }
        self.slots.enter(&self.drain)
    }

    pub(super) fn purge(&mut self, scope: &str) {
        self.workspaces.remove(scope);
        #[cfg(all(feature = "acp", target_os = "linux"))]
        if let Some(runner) = &mut self.docker {
            runner.purge(scope);
        }
    }

    pub(super) fn scopes(&self) -> Vec<String> {
        #[cfg(all(feature = "acp", target_os = "linux"))]
        if let Some(runner) = &self.docker {
            return runner.scopes();
        }
        self.workspaces.keys().cloned().collect()
    }

    fn run(&mut self, scope: &str, prompt: &str) -> Option<String> {
        let lease = self.enter()?;
        self.execute(&lease, scope, prompt, 1)
    }

    /// Scope and turn come from admission and the ledger, never the prompt.
    pub(super) fn execute(
        &mut self,
        _lease: &Lease,
        scope: &str,
        prompt: &str,
        turn: u32,
    ) -> Option<String> {
        if scope.trim().is_empty() || self.drain.is_requested() {
            return None;
        }
        #[cfg(all(feature = "acp", target_os = "linux"))]
        if let Some(runner) = &mut self.docker {
            return runner.run(scope, prompt, turn);
        }
        if !self.workspaces.contains_key(scope) {
            if turn != 1 || self.workspaces.len() >= 2 {
                return None;
            }
            self.workspaces.insert(scope.into(), String::new());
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
                    .filter(|s| !s.is_empty())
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
    assert!(seat.slots.claim("ordinary"));
    assert_eq!(seat.run("a", "write alpha"), None);
    seat.slots.release("ordinary");
    assert_eq!(seat.run("a", "read").as_deref(), Some("empty"));
    seat.purge("a");
    seat.drain();
    seat.drain();
    assert_eq!(seat.run("a", "write alpha"), None);
    assert_eq!(seat.run("a", "read"), None);
    assert!(seat.workspaces.is_empty());
}
