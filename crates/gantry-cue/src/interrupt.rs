//! SIGINT and SIGTERM end a generation at its next step, so the staging
//! directory's guard removes it instead of the process dying around it.

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::error::{Error, Result};

static REQUESTED: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// Catch SIGINT and SIGTERM from now on.
pub fn install() -> std::io::Result<()> {
    let flag = REQUESTED.get_or_init(Arc::default);
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(signal, Arc::clone(flag))?;
    }
    Ok(())
}

/// Fail with [`Error::Interrupted`] once a signal has arrived.
pub fn check() -> Result<()> {
    let requested = REQUESTED
        .get()
        .is_some_and(|flag| flag.load(Ordering::Relaxed));
    if requested || test::requested() {
        Err(Error::Interrupted)
    } else {
        Ok(())
    }
}

#[cfg(not(test))]
mod test {
    pub fn requested() -> bool {
        false
    }
}

/// Tests interrupt their own thread only; the signal flag is process-wide.
#[cfg(test)]
pub mod test {
    use std::cell::Cell;

    thread_local! {
        static REQUESTED: Cell<bool> = const { Cell::new(false) };
    }

    pub fn requested() -> bool {
        REQUESTED.get()
    }

    pub fn request() {
        REQUESTED.set(true);
    }
}
