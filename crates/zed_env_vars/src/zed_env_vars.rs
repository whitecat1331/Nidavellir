pub use env_var::{EnvVar, bool_env_var, env_var};
use std::sync::LazyLock;

/// Whether Zed is running in stateless mode.
/// When true, Zed will use in-memory databases instead of persistent storage.
pub static ZED_STATELESS: LazyLock<bool> = bool_env_var!("ZED_STATELESS");

/// Whether to open a fresh instance even when another instance of the same
/// release channel is already running. The verify-launch harness sets this so a
/// newly built slot opens alongside the running instance instead of forwarding
/// its CLI args to it — the fork ships on the stable channel, whose launcher
/// otherwise always forwards.
pub static ZED_FORCE_FRESH_INSTANCE: LazyLock<bool> = bool_env_var!("ZED_FORCE_FRESH_INSTANCE");
