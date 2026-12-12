//! Shared helpers for unit tests.

use std::sync::Mutex;

/// Serializes tests that set or unset the process-wide `RUSTY_JACK_STATE_DIR` env var.
///
/// Every module whose tests touch that variable must take this one lock, not a private one,
/// or tests in different modules overwrite each other's state directory.
pub(crate) static STATE_DIR_ENV_LOCK: Mutex<()> = Mutex::new(());
