//! Test-only adapter to the ordinary seller's gate. Never park a synthetic claim.
use super::{ExecutionGuard, Reserve, SlotGate};
use crate::seller_node::shutdown::DrainSignal;
use std::{sync::Arc, time::Duration};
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

    pub(crate) fn claim(&self, id: &str) -> bool {
        matches!(self.0.try_reserve(id), Reserve::Reserved)
    }
    pub(crate) fn release(&self, id: &str) {
        self.0.release(id);
    }
    pub(crate) fn running(&self) -> usize {
        self.0.executions()
    }
}
