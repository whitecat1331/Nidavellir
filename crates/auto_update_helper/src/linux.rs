//! Linux watchdog entry point for `auto_update_helper`.
//!
//! On Linux the update is installed in-process (`install_release_linux`), and
//! the app then restarts *through this helper*: the updater records where the
//! previous version lives in `rollback.json`, sets the helper as the restart
//! target, and the helper launches the new binary while watching its startup.
//!
//! Keep the `RollbackContext` shape in sync with the writer in
//! `crates/auto_update/src/auto_update.rs` (Linux only).

use anyhow::{Context as _, Result};
use serde::Deserialize;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::watchdog;

/// Rollback state the updater wrote after installing the new version.
#[derive(Deserialize)]
struct RollbackContext {
    new_binary: PathBuf,
    previous_binary: PathBuf,
    prefix: PathBuf,
    current_link: PathBuf,
    previous_slot: String,
    marker: PathBuf,
}

const ROLLBACK_CONTEXT_FILE: &str = "rollback.json";

fn state_dir() -> Result<PathBuf> {
    let home = std::env::var("HOME").context("no HOME env var set")?;
    Ok(PathBuf::from(home).join(".local/share/nidavellir"))
}

fn init_log() -> Result<()> {
    let state_dir = state_dir()?;
    std::fs::create_dir_all(&state_dir)?;
    simplelog::WriteLogger::init(
        simplelog::LevelFilter::Info,
        simplelog::Config::default(),
        std::fs::File::options()
            .append(true)
            .create(true)
            .open(state_dir.join("auto_update_helper.log"))?,
    )?;
    Ok(())
}

pub(crate) fn run() -> Result<()> {
    init_log()?;
    log::info!("======= Starting Zed update watchdog =======");

    let launch_arguments: Vec<OsString> = std::env::args_os().skip(1).collect();

    match read_rollback_context() {
        Some(context) => {
            let mut launch = Command::new(&context.new_binary);
            launch.args(&launch_arguments);
            watchdog::launch_and_watch(&context.marker, launch, || {
                rollback_and_relaunch(&context, &launch_arguments)
            })
        }
        None => {
            // No rollback context means there is no previous version to fall
            // back to. Launch the sibling `zed-editor` (this helper lives next
            // to it in `libexec/`) without a watchdog rather than leaving the
            // user with no running app.
            log::warn!("no rollback context found; launching without a watchdog");
            let new_binary = std::env::current_exe()?
                .parent()
                .context("no parent dir for auto_update_helper")?
                .join("zed-editor");
            #[allow(clippy::disallowed_methods, reason = "doesn't run in the main binary")]
            Command::new(&new_binary)
                .args(&launch_arguments)
                .spawn()
                .with_context(|| format!("failed to launch {}", new_binary.display()))?;
            Ok(())
        }
    }
}

fn read_rollback_context() -> Option<RollbackContext> {
    let path = state_dir().ok()?.join(ROLLBACK_CONTEXT_FILE);
    let json = std::fs::read_to_string(&path).ok()?;
    match serde_json::from_str::<RollbackContext>(&json) {
        Ok(context) => Some(context),
        Err(error) => {
            log::warn!(
                "failed to parse rollback context {}: {error}",
                path.display()
            );
            None
        }
    }
}

fn rollback_and_relaunch(context: &RollbackContext, launch_arguments: &[OsString]) -> Result<()> {
    re_point_symlink(context)?;
    #[allow(clippy::disallowed_methods, reason = "doesn't run in the main binary")]
    Command::new(&context.previous_binary)
        .args(launch_arguments)
        .spawn()
        .with_context(|| {
            format!(
                "failed to relaunch the previous version {}",
                context.previous_binary.display()
            )
        })?;
    Ok(())
}

fn re_point_symlink(context: &RollbackContext) -> Result<()> {
    let tmp_link = context.prefix.join(".zed.tmp");
    match std::fs::remove_file(&tmp_link) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    std::os::unix::fs::symlink(Path::new(&context.previous_slot), &tmp_link)
        .context("failed to create the rollback symlink")?;
    std::fs::rename(&tmp_link, &context.current_link).with_context(|| {
        format!(
            "failed to re-point {} at the previous version",
            context.current_link.display()
        )
    })?;
    Ok(())
}
