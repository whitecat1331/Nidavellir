//! Cross-platform startup watchdog for the auto-updater.
//!
//! The updater installs the new release and then hands off to a detached
//! helper process, which launches the new binary and watches a short window for
//! it to report "started OK". A non-zero exit (or a timeout) is a startup
//! crash, and the helper rolls back to the previous version.
//!
//! Only the *rollback action* differs per platform; the watch loop below is
//! identical everywhere.

use anyhow::{Context as _, Result};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

pub const STARTUP_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(15);

/// Clears the "started OK" marker. Removing an already-absent marker is a
/// no-op, not an error.
pub fn clear_started_marker(marker: &Path) -> Result<()> {
    match std::fs::remove_file(marker) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Launches `launch` and watches for `marker` to appear. A non-zero exit, or
/// the marker not appearing within [`STARTUP_WATCHDOG_TIMEOUT`], is treated as
/// a startup crash: `rollback` runs and its result is returned.
pub fn launch_and_watch(
    marker: &Path,
    mut launch: Command,
    rollback: impl FnOnce() -> Result<()>,
) -> Result<()> {
    clear_started_marker(marker)?;

    #[allow(clippy::disallowed_methods, reason = "doesn't run in the main binary")]
    let mut child = launch
        .spawn()
        .context("failed to launch the updated binary")?;

    let deadline = Instant::now() + STARTUP_WATCHDOG_TIMEOUT;
    loop {
        if marker.exists() {
            log::info!("updated binary reported started OK");
            return Ok(());
        }

        if let Some(status) = child
            .try_wait()
            .context("failed to wait on the updated binary")?
        {
            log::error!("updated binary exited during startup with status {status:?}");
            return rollback();
        }

        if Instant::now() >= deadline {
            log::warn!(
                "updated binary did not report started OK within {STARTUP_WATCHDOG_TIMEOUT:?}"
            );
            if let Err(error) = child.kill() {
                log::warn!("failed to kill the unresponsive binary: {error}");
            }
            if let Err(error) = child.wait() {
                log::warn!("failed to wait on the killed binary: {error}");
            }
            return rollback();
        }

        std::thread::sleep(Duration::from_millis(100));
    }
}
