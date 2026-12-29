//! Pause, cancel and live numbers of a running download, shared by grapple's download engines (Epic's in
//! grapple-download, grapple's own games in grapple-games) and the queue that shows them.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use tokio::sync::Notify;

/// Pause and cancel for a running job. Workers finish the chunk they have, then stop.
#[derive(Default)]
pub struct Control {
    state: AtomicU8,
    changed: Notify,
}

/// [`Control::get`]: going on.
pub const RUN: u8 = 0;
pub const PAUSE: u8 = 1;
pub const CANCEL: u8 = 2;

impl Control {
    pub fn new() -> Arc<Control> {
        Arc::new(Control::default())
    }
    pub fn pause(&self) {
        let _ = self.state.compare_exchange(RUN, PAUSE, Ordering::SeqCst, Ordering::SeqCst);
        self.changed.notify_waiters();
    }
    pub fn cancel(&self) {
        self.state.store(CANCEL, Ordering::SeqCst);
        self.changed.notify_waiters();
    }
    pub fn get(&self) -> u8 {
        self.state.load(Ordering::SeqCst)
    }
    pub fn running(&self) -> bool {
        self.get() == RUN
    }
    /// Wakes when it is paused or cancelled.
    pub fn changed(&self) -> tokio::sync::futures::Notified<'_> {
        self.changed.notified()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Phase {
    Starting = 0,
    Downloading = 1,
    Verifying = 2,
    Installing = 3,
    /// An update takes over what the old build already has (counted in `copied` and `to_copy`).
    Copying = 4,
}

/// Live numbers of a running job (read by the queue's ticker).
#[derive(Default)]
pub struct Progress {
    /// Download bytes of finished chunks (what "x of y GB downloaded" shows).
    pub done: AtomicU64,
    pub total: AtomicU64,
    /// Every byte received, including retries (for the speed).
    pub network: AtomicU64,
    /// Bytes copied from the installed build, and how many there are to copy.
    pub copied: AtomicU64,
    pub to_copy: AtomicU64,
    phase: AtomicU8,
}

impl Progress {
    pub fn new() -> Arc<Progress> {
        Arc::new(Progress::default())
    }
    pub fn phase(&self) -> Phase {
        match self.phase.load(Ordering::Relaxed) {
            1 => Phase::Downloading,
            2 => Phase::Verifying,
            3 => Phase::Installing,
            4 => Phase::Copying,
            _ => Phase::Starting,
        }
    }
    pub fn set_phase(&self, p: Phase) {
        self.phase.store(p as u8, Ordering::Relaxed);
    }
}
