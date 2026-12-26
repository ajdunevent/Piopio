//! Work a restart would cut short: calls, messages and files on their way.
//! A newer version takes over only when there's none (see `update`).
//!
//! Each piece of work holds a `Busy` from start to end, including failure.
//! Once a handover begins, new work is refused (or, for a message, kept
//! for the next service to send) rather than started.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::i18n::gettext;

static COUNT: AtomicUsize = AtomicUsize::new(0);
static HANDING_OVER: AtomicBool = AtomicBool::new(false);

/// Work in progress, for as long as it's held.
#[must_use]
pub struct Busy(&'static str);

impl Busy {
    /// Work that goes ahead whatever happens (an incoming call): if a
    /// handover is under way, it stops it.
    pub fn start(what: &'static str) -> Busy {
        COUNT.fetch_add(1, Ordering::SeqCst);
        tracing::debug!(what, "busy");
        Busy(what)
    }

    /// Work we may decline while handing over: None then. Counted before
    /// checking, so a handover that checks the count after setting its flag
    /// never misses it.
    pub fn try_start(what: &'static str) -> Option<Busy> {
        let busy = Busy::start(what);
        if HANDING_OVER.load(Ordering::SeqCst) {
            return None; // dropped: uncounted again
        }
        Some(busy)
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        COUNT.fetch_sub(1, Ordering::SeqCst);
        tracing::debug!(what = self.0, "done");
    }
}

/// Whether nothing is in progress.
pub fn idle() -> bool {
    COUNT.load(Ordering::SeqCst) == 0
}

/// Waits until nothing has been in progress for `quiet`.
pub async fn wait_until_idle(quiet: Duration) {
    let mut since: Option<Instant> = None;
    loop {
        if idle() {
            let start = *since.get_or_insert_with(Instant::now);
            if start.elapsed() >= quiet {
                return;
            }
        } else {
            since = None;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Starts handing over: from now on new work is declined. Fails (and
/// doesn't start) if work began meanwhile.
pub fn begin_handover() -> bool {
    HANDING_OVER.store(true, Ordering::SeqCst);
    if idle() {
        return true;
    }
    HANDING_OVER.store(false, Ordering::SeqCst);
    false
}

/// The handover didn't happen after all: work goes ahead again.
pub fn cancel_handover() {
    HANDING_OVER.store(false, Ordering::SeqCst);
}

pub fn handing_over() -> bool {
    HANDING_OVER.load(Ordering::SeqCst)
}

/// What a declined request answers.
pub fn restarting() -> zbus::fdo::Error {
    zbus::fdo::Error::Failed(gettext(
        "Piopio is restarting after an update; try again in a moment",
    ))
}

/// Declines a request while handing over.
pub fn refuse_while_handing_over() -> zbus::fdo::Result<()> {
    if handing_over() {
        Err(restarting())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // One test: the counters are process-wide.
    #[test]
    fn counts_work_and_declines_it_while_handing_over() {
        assert!(idle());
        let call = Busy::start("call");
        assert!(!idle());
        assert!(!begin_handover(), "busy: no handover");
        assert!(!handing_over());
        drop(call);
        assert!(begin_handover());
        assert!(Busy::try_start("sending").is_none());
        assert!(idle(), "a declined start isn't counted");
        // A call rings anyway, and counts.
        let ringing = Busy::start("call");
        assert!(!idle());
        drop(ringing);
        cancel_handover();
        let sending = Busy::try_start("sending");
        assert!(sending.is_some());
        drop(sending);
        assert!(idle());
    }
}
