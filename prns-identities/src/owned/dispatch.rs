//! A flag that tells a driver's other threads whether one activation may
//! still dispatch work. Admission stays the authority.
use prns_identities_runtime as runtime;
use prns_storage::CloseSignal;
use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc,
};
const STAGED: u8 = 0;
const OPEN: u8 = 1;
const FENCED: u8 = 2;

/// Whether one activation may dispatch work. It starts closed, opens when the
/// activation is confirmed, and closes for good when the activation ends or
/// the owner closes. A driver cannot open or reopen it. Effects still need
/// their own admission and key lease.
#[derive(Clone)]
pub struct DispatchLease {
    owner: runtime::OwnerToken,
    state: Arc<AtomicU8>,
    closed: CloseSignal,
}
impl DispatchLease {
    pub fn owner(&self) -> runtime::OwnerToken {
        self.owner
    }
    pub fn is_open(&self) -> bool {
        !self.closed.is_closed() && self.state.load(Ordering::Acquire) == OPEN
    }
}
pub(super) struct Control(DispatchLease);
impl Control {
    pub fn new(owner: runtime::OwnerToken, closed: CloseSignal) -> Self {
        Self(DispatchLease {
            owner,
            state: Arc::new(AtomicU8::new(STAGED)),
            closed,
        })
    }
    pub fn owner(&self) -> runtime::OwnerToken {
        self.0.owner
    }
    pub fn lease(&self) -> DispatchLease {
        self.0.clone()
    }
    pub fn open(&self) -> bool {
        self.0
            .state
            .compare_exchange(STAGED, OPEN, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            && !self.0.closed.is_closed()
    }
    pub fn fence(&self) {
        self.0.state.store(FENCED, Ordering::Release);
    }
}
impl Drop for Control {
    fn drop(&mut self) {
        self.fence();
    }
}
