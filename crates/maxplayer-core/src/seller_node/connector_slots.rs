//! Opt-in connector adapter to the ordinary seller's gate. Never park a synthetic claim.
#[cfg(test)]
use super::Reserve;
use super::{ExecutionGuard, SlotGate};
use crate::seller_node::shutdown::DrainSignal;
use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;
use tokio::sync::OwnedSemaphorePermit;

pub(crate) struct Slots(Arc<SlotGate>);
pub(crate) struct Lease {
    _permit: OwnedSemaphorePermit,
    _running: ExecutionGuard,
}

impl Slots {
    pub(crate) fn for_runner(runner: &super::SellerNodeRunner) -> Self {
        Self(Arc::clone(&runner.slots))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn seller(runner: &super::SellerNodeRunner) -> String {
        runner.seller_pubkey.to_hex()
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn roster(
        runner: &super::SellerNodeRunner,
    ) -> Arc<crate::seller_roster::LiveRoster> {
        runner.agents.clone()
    }
    #[cfg(test)]
    pub(crate) fn single() -> Self {
        Self(Arc::new(SlotGate::new(1, Duration::from_secs(60))))
    }

    pub(crate) fn enter(&self, drain: &DrainSignal) -> Option<Lease> {
        if drain.is_requested() {
            return None;
        }
        let lease = Lease {
            _permit: self.0.permits.clone().try_acquire_owned().ok()?,
            _running: ExecutionGuard::enter(&self.0.executions),
        };
        (!drain.is_requested()).then_some(lease)
    }

    #[cfg(test)]
    pub(crate) fn claim(&self, id: &str) -> bool {
        matches!(self.0.try_reserve(id), Reserve::Reserved)
    }
    #[cfg(test)]
    pub(crate) fn release(&self, id: &str) {
        self.0.release(id);
    }
    #[cfg(test)]
    pub(crate) fn running(&self) -> usize {
        self.0.executions()
    }
}
