//! The permission to give a recording its final name.

use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use cam_recorder_segments::Clearance;

const GIVEN: u8 = 0;
const USED: u8 = 1;
const WITHDRAWN: u8 = 2;

/// A [`Clearance`] on its way to a writer, which can be used or withdrawn once.
///
/// A clearance only says what was known when it was given. The session goes on taking
/// images while the writer creates the final name, because a file system can take as long
/// as it likes for that. So both sides need one moment that decides: the writer takes the
/// permission directly before it creates the name, and the session withdraws it when it
/// learns of anything that changes the outcome. Whoever comes first wins.
///
/// A fault after that moment came after the publication, however long the name takes.
#[derive(Debug)]
pub(crate) struct Permission {
    clearance: Clearance,
    state: AtomicU8,
}

impl Permission {
    pub fn new(clearance: Clearance) -> Arc<Self> {
        Arc::new(Self {
            clearance,
            state: AtomicU8::new(GIVEN),
        })
    }

    /// The clearance if it may still be used. Create the final name directly after this.
    pub fn take(&self) -> Option<&Clearance> {
        self.end(USED).then_some(&self.clearance)
    }

    /// Whether the writer can no longer take it. Otherwise it has taken it before.
    pub fn withdraw(&self) -> bool {
        self.end(WITHDRAWN)
    }

    fn end(&self, state: u8) -> bool {
        // The clearance was there before the writer got this, so only the order of the two
        // ends matters.
        self.state
            .compare_exchange(GIVEN, state, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub fn clearance(&self) -> &Clearance {
        &self.clearance
    }

    /// Nothing while the writer still has it.
    pub fn into_clearance(permission: Arc<Self>) -> Result<Clearance, Arc<Self>> {
        Arc::try_unwrap(permission).map(|permission| permission.clearance)
    }
}
