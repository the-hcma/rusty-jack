//! eqMac presence detection and auto-launch for HDMI software volume.

use crate::config::default_config_path;
use crate::output_device::OutputDevice;
use crate::RustyJackError;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const EQMAC_APP_NAME: &str = "eqMac";
const EQMAC_APP_PATH: &str = "/Applications/eqMac.app";
/// HAL driver shipped inside the eqMac app bundle (fallback when managed backup is gone).
pub const EQMAC_EMBEDDED_DRIVER_PATH: &str =
    "/Applications/eqMac.app/Contents/Resources/Embedded/eqMac.driver";
pub const EQMAC_HAL_DRIVER_PATH: &str = "/Library/Audio/Plug-Ins/HAL/eqMac.driver";
/// Minimum time between automatic eqMac restarts (unlock, scheduled health checks, startup).
pub const EQMAC_RESTART_COOLDOWN: Duration = Duration::from_secs(60);
/// Rolling window over which automatic eqMac restarts are budgeted.
pub const EQMAC_RESTART_WINDOW: Duration = Duration::from_secs(3600);
/// Maximum automatic eqMac restarts inside [`EQMAC_RESTART_WINDOW`].
///
/// A restart tears down eqMac's virtual device and can be audible, so a persistent
/// "virtual default missing" condition must not restart it forever.
pub const EQMAC_RESTART_MAX_PER_WINDOW: usize = 3;
/// How long a missing virtual default must persist before eqMac is restarted.
///
/// Display wake and DisplayPort renegotiation briefly drop the output; restarting eqMac
/// during that window is unnecessary and audible.
const EQMAC_STALE_SETTLE: Duration = Duration::from_secs(3);
const EQMAC_STARTUP_WAIT: Duration = Duration::from_millis(1500);
const EQMAC_STARTUP_POLL: Duration = Duration::from_millis(100);
const EQMAC_DRIVER_BACKUP_DIR_NAME: &str = "driver-backups";
const EQMAC_DRIVER_BACKUP_METADATA_NAME: &str = "eqMac.driver.json";
const EQMAC_LAST_RESTART_FILE_NAME: &str = "eqmac-last-restart";
const EQMAC_RESTART_HISTORY_FILE_NAME: &str = "eqmac-restart-history";
const ENV_STATE_DIR: &str = "RUSTY_JACK_STATE_DIR";

/// Set once the "restarts suppressed" warning was reported, so a long-lived daemon
/// logs it once per suppression episode instead of on every tick.
static RESTART_SUPPRESSION_REPORTED: AtomicBool = AtomicBool::new(false);

/// Same, for a restart history that cannot be read or written.
static HISTORY_ERROR_REPORTED: AtomicBool = AtomicBool::new(false);

/// Whether eqMac is present on the system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EqMacInstallState {
    NotInstalled,
    Installed,
}

/// What `ensure_eqmac_running` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EqMacEnsureAction {
    /// Target route does not need eqMac (e.g. built-in only).
    NotNeeded,
    /// eqMac was already running.
    AlreadyRunning,
    /// eqMac was launched successfully.
    Launched,
    /// eqMac was restarted to recover a stale route.
    Restarted,
    /// eqMac is stale but the restart budget is exhausted; no restart was attempted.
    ///
    /// Reported once per suppression episode; later ticks report `AlreadyRunning`.
    RestartSuppressed,
    /// HDMI-class route but eqMac is not installed.
    NotInstalled,
}

/// Outcome of ensuring eqMac is available for software volume on HDMI/DP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct EqMacEnsureResult {
    pub action: EqMacEnsureAction,
}

/// Metadata for a managed backup of the eqMac HAL driver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EqMacDriverBackupInfo {
    pub original_path: String,
    pub backup_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backed_up_at_unix: Option<u64>,
}

/// True when routing to `uid` needs a virtual volume router (HDMI-class outputs).
#[must_use]
pub fn routing_needs_eqmac(devices: &[OutputDevice], uid: &str) -> bool {
    devices
        .iter()
        .find(|d| d.uid == uid)
        .is_some_and(|d| d.transport.is_hdmi_class())
}

/// Detect whether the eqMac app is installed.
#[must_use]
pub fn eqmac_install_state() -> EqMacInstallState {
    if eqmac_app_path().is_some() {
        EqMacInstallState::Installed
    } else {
        EqMacInstallState::NotInstalled
    }
}

/// Path to the eqMac app bundle when present.
#[must_use]
pub fn eqmac_app_path() -> Option<String> {
    Path::new(EQMAC_APP_PATH)
        .exists()
        .then(|| EQMAC_APP_PATH.to_string())
}

/// Path to the eqMac HAL driver when present.
#[must_use]
pub fn eqmac_hal_driver_path() -> Option<String> {
    Path::new(EQMAC_HAL_DRIVER_PATH)
        .exists()
        .then(|| EQMAC_HAL_DRIVER_PATH.to_string())
}

/// Managed backup directory for temporary eqMac HAL driver swaps.
#[must_use]
pub fn eqmac_driver_backup_dir() -> Option<PathBuf> {
    default_config_path()
        .as_deref()
        .map(eqmac_driver_backup_dir_for_config_path)
}

#[must_use]
pub fn eqmac_driver_backup_dir_for_config_path(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
        .join(EQMAC_DRIVER_BACKUP_DIR_NAME)
}

/// Managed backup path for the eqMac HAL driver bundle.
#[must_use]
pub fn eqmac_driver_backup_path() -> Option<PathBuf> {
    eqmac_driver_backup_dir().map(|dir| dir.join("eqMac.driver"))
}

/// Managed metadata path for the eqMac HAL driver backup.
#[must_use]
pub fn eqmac_driver_backup_metadata_path() -> Option<PathBuf> {
    eqmac_driver_backup_dir().map(|dir| dir.join(EQMAC_DRIVER_BACKUP_METADATA_NAME))
}

/// Current managed eqMac HAL driver backup, using metadata when available.
#[must_use]
pub fn eqmac_driver_backup_info() -> Option<EqMacDriverBackupInfo> {
    if let Some(path) = eqmac_driver_backup_metadata_path() {
        if let Ok(contents) = std::fs::read_to_string(path) {
            if let Ok(info) = serde_json::from_str::<EqMacDriverBackupInfo>(&contents) {
                return Some(info);
            }
        }
    }

    let backup_path = eqmac_driver_backup_path()?;
    backup_path.exists().then(|| EqMacDriverBackupInfo {
        original_path: EQMAC_HAL_DRIVER_PATH.into(),
        backup_path: backup_path.to_string_lossy().into_owned(),
        version: crate::hal_plugin::driver_bundle_info(&backup_path).and_then(|info| info.version),
        backed_up_at_unix: None,
    })
}

pub fn write_eqmac_driver_backup_info(
    backup_path: &Path,
    version: Option<String>,
) -> Result<EqMacDriverBackupInfo, RustyJackError> {
    let metadata_path = eqmac_driver_backup_metadata_path().ok_or_else(|| {
        RustyJackError::Config("HOME is not set; cannot locate eqMac driver backup metadata".into())
    })?;
    if let Some(parent) = metadata_path.parent() {
        std::fs::create_dir_all(parent).map_err(RustyJackError::Io)?;
    }

    let info = EqMacDriverBackupInfo {
        original_path: EQMAC_HAL_DRIVER_PATH.into(),
        backup_path: backup_path.to_string_lossy().into_owned(),
        version,
        backed_up_at_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|duration| duration.as_secs()),
    };
    let json = serde_json::to_string_pretty(&info).map_err(|err| {
        RustyJackError::Config(format!("backup metadata serialization failed: {err}"))
    })?;
    std::fs::write(metadata_path, format!("{json}\n")).map_err(RustyJackError::Io)?;
    Ok(info)
}

pub fn remove_eqmac_driver_backup_info() -> Result<(), RustyJackError> {
    let Some(path) = eqmac_driver_backup_metadata_path() else {
        return Ok(());
    };
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(RustyJackError::Io(err)),
    }
}

/// A leftover eqMac HAL driver without the app bundle is not a usable fallback.
#[must_use]
pub fn orphaned_eqmac_hal_driver_path() -> Option<String> {
    if eqmac_app_path().is_none() {
        eqmac_hal_driver_path()
    } else {
        None
    }
}

/// True when the eqMac application process is running.
#[must_use]
pub fn eqmac_is_running() -> bool {
    crate::process_detect::any_process_with_exact_name(EQMAC_APP_NAME)
}

/// True when CoreAudio's default output is eqMac's virtual volume router.
#[must_use]
pub fn eqmac_virtual_default_is_active() -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::coreaudio::volume::default_output_is_virtual_router()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// True when eqMac is running and owns the system default (volume keys can work).
#[must_use]
pub fn eqmac_volume_control_is_healthy(running: bool, virtual_default_active: bool) -> bool {
    running && virtual_default_active
}

/// Start eqMac if installed, not running, and the target route needs software volume.
///
/// When eqMac is already running but no longer owns the CoreAudio virtual default
/// (common after unlock / sleep), restarts it subject to [`EQMAC_RESTART_COOLDOWN`].
///
/// # Errors
///
/// Returns an error when eqMac is installed but `open` fails to launch the app.
pub fn ensure_eqmac_for_target(
    devices: &[OutputDevice],
    target_uid: &str,
) -> Result<EqMacEnsureResult, RustyJackError> {
    if !routing_needs_eqmac(devices, target_uid) {
        return Ok(EqMacEnsureResult {
            action: EqMacEnsureAction::NotNeeded,
        });
    }

    ensure_eqmac_running()
}

/// Start eqMac when installed but not running; restart when running but stale.
///
/// # Errors
///
/// Returns an error when eqMac is installed but `open` fails to launch the app
/// for reasons other than the app being unavailable.
pub fn ensure_eqmac_running() -> Result<EqMacEnsureResult, RustyJackError> {
    if eqmac_install_state() == EqMacInstallState::NotInstalled {
        return Ok(EqMacEnsureResult {
            action: EqMacEnsureAction::NotInstalled,
        });
    }

    if eqmac_is_running() {
        let healthy = || eqmac_volume_control_is_healthy(true, eqmac_virtual_default_is_active());
        if healthy() {
            clear_stale_marker_under_lock(healthy);
            return Ok(EqMacEnsureResult {
                action: EqMacEnsureAction::AlreadyRunning,
            });
        }
        return with_eqmac_restart_lock(|_lock| {
            recover_stale_eqmac(
                || eqmac_volume_control_is_healthy(true, eqmac_virtual_default_is_active()),
                eqmac_restart_cooldown_elapsed,
                eqmac_restart_budget_exhausted,
                // The virtual default often returns on its own once the display settles.
                || wait_for_eqmac_virtual_default(EQMAC_STALE_SETTLE),
                stale_persisted,
                forget_stale,
                restart_counted_against_budget,
            )
        });
    }

    match launch_eqmac_app()? {
        EqMacLaunchAction::Launched => {
            let _ = wait_for_eqmac_running(EQMAC_STARTUP_WAIT);
            let _ = wait_for_eqmac_virtual_default(EQMAC_STARTUP_WAIT);
            Ok(EqMacEnsureResult {
                action: EqMacEnsureAction::Launched,
            })
        }
        EqMacLaunchAction::NotInstalled => Ok(EqMacEnsureResult {
            action: EqMacEnsureAction::NotInstalled,
        }),
    }
}

/// Restart eqMac for a target route that needs HDMI/DP software volume.
///
/// # Errors
///
/// Returns an error when eqMac is installed but cannot be relaunched.
pub fn restart_eqmac_for_target(
    devices: &[OutputDevice],
    target_uid: &str,
) -> Result<EqMacEnsureResult, RustyJackError> {
    if !routing_needs_eqmac(devices, target_uid) {
        return Ok(EqMacEnsureResult {
            action: EqMacEnsureAction::NotNeeded,
        });
    }
    if eqmac_install_state() == EqMacInstallState::NotInstalled {
        return Ok(EqMacEnsureResult {
            action: EqMacEnsureAction::NotInstalled,
        });
    }

    // Startup recovery restarts eqMac on purpose, even when it looks healthy (macOS wake can
    // leave it running but silent). It is neither gated by nor counted against the recovery
    // budget, which only exists to stop a stale-virtual-default restart loop.
    with_eqmac_restart_lock(|_lock| restart_eqmac_app())
}

/// A gap this long between stale observations ends the episode, so a later drop starts a new
/// settle window instead of reporting at once. A healthy observation already clears the marker;
/// this only covers an observer that died mid-episode and clock corrections, so it is far
/// longer than any sensible `poll_interval_ms` (a shorter gap would mean "never report" for a
/// slow poll interval).
const EQMAC_STALE_EPISODE_GAP: Duration = Duration::from_secs(600);
const EQMAC_STALE_SINCE_FILE_NAME: &str = "eqmac-stale-since";

fn eqmac_stale_since_path() -> Option<PathBuf> {
    eqmac_state_dir().map(|dir| dir.join(EQMAC_STALE_SINCE_FILE_NAME))
}

/// `(first_seen_ms, last_seen_ms)` of the current stale episode, when one is recorded.
fn read_stale_marker(path: &Path) -> Option<(u64, u64)> {
    let raw = std::fs::read_to_string(path).ok()?;
    let mut fields = raw.split_whitespace().map(str::parse::<u64>);
    Some((fields.next()?.ok()?, fields.next()?.ok()?))
}

/// Advance the stale episode at `now_ms`: returns the new marker and whether the stale state
/// has lasted the settle window.
///
/// A missing, future-dated (clock moved backward) or too-old marker starts a new episode.
fn stale_episode_step(previous: Option<(u64, u64)>, now_ms: u64) -> ((u64, u64), bool) {
    let gap_ms = u64::try_from(EQMAC_STALE_EPISODE_GAP.as_millis()).unwrap_or(u64::MAX);
    let window_ms = u64::try_from(EQMAC_STALE_SETTLE.as_millis()).unwrap_or(u64::MAX);
    let since = match previous {
        Some((since, last)) if since <= last && last <= now_ms && now_ms - last <= gap_ms => since,
        _ => now_ms,
    };
    ((since, now_ms), now_ms - since >= window_ms)
}

fn now_unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// This process's own copy of the stale episode: `(first_seen_ms, last_seen_ms, file_ok, had_file)`.
///
/// It is only a fallback for a marker that cannot be stored (for example a state directory
/// that no longer accepts new files), so the daemon still reports a persistent stale state.
/// When the last write succeeded, or the marker was published when the write failed, and the
/// file is now gone, another process cleared it because eqMac was healthy, and this copy is
/// ignored.
type StaleMemory = Option<(u64, u64, bool, bool)>;

static STALE_EPISODE_IN_MEMORY: std::sync::Mutex<StaleMemory> = std::sync::Mutex::new(None);

/// Record a stale observation; true once the stale state has lasted the settle window.
///
/// Persisted in the state directory so one-shot CLI runs (`apply`, `picker`) see what the
/// daemon has observed, with an in-process fallback when the marker cannot be stored. Without
/// a state directory it never reports.
fn stale_persisted() -> bool {
    let Some(path) = eqmac_stale_since_path() else {
        return false;
    };
    stale_persisted_at(&path, &STALE_EPISODE_IN_MEMORY, now_unix_millis())
}

fn stale_persisted_at(path: &Path, in_memory: &std::sync::Mutex<StaleMemory>, now_ms: u64) -> bool {
    let mut memory = in_memory.lock().unwrap_or_else(|e| e.into_inner());
    let file = read_stale_marker(path)
        // A marker from the future (clock moved back) or with since > last is invalid: drop it
        // so it cannot beat the in-memory copy.
        .filter(|&(since, last)| since <= last && last <= now_ms);
    let fallback = memory
        .filter(|&(_, _, file_ok, had_file)| !file_ok && (file.is_some() || !had_file))
        .map(|(since, last, _, _)| (since, last));
    // A marker that is readable but no longer writable stays frozen, so when the last write
    // failed the newer of the two wins; the file alone would age out and restart the episode.
    let previous = match (file, fallback) {
        (Some(file), Some(mine)) => Some(if mine.1 >= file.1 { mine } else { file }),
        (file, mine) => file.or(mine),
    };
    let (marker, persisted) = stale_episode_step(previous, now_ms);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let had_file = file.is_some();
    let file_ok = std::fs::write(path, format!("{} {}\n", marker.0, marker.1)).is_ok();
    *memory = Some((marker.0, marker.1, file_ok, had_file));
    persisted
}

fn forget_stale_in_memory() {
    *STALE_EPISODE_IN_MEMORY
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
}

/// eqMac is healthy again (or being restarted): end the stale episode for every observer.
///
/// Callers that do not already hold the restart lock must use
/// [`clear_stale_marker_under_lock`], or a concurrent stale update could write the old marker
/// back after this deletes it.
fn forget_stale() {
    forget_stale_in_memory();
    if let Some(path) = eqmac_stale_since_path() {
        let _ = std::fs::remove_file(path);
    }
}

/// Clear the stale marker from the healthy fast path, serialized with stale updates.
///
/// The marker only exists during a stale episode, so the common case (no marker) is one
/// existence check and never takes the lock. Health is re-checked under the lock: another
/// process may have seen eqMac go stale again between the first check and the lock.
fn clear_stale_marker_under_lock(is_healthy: impl Fn() -> bool) {
    // This process saw eqMac healthy, which ends its own episode whatever the file says
    // (including when the marker could never be written).
    forget_stale_in_memory();
    let Some(path) = eqmac_stale_since_path() else {
        return;
    };
    if !path.exists() {
        return;
    }
    let _ = with_eqmac_restart_lock(|_lock| {
        if is_healthy() {
            forget_stale();
        }
        Ok(())
    });
}

/// Restart a running-but-stale eqMac, unless a restart is unnecessary or not allowed.
///
/// Checks run in order: healthy again (another process recovered), cooldown, the restart
/// budget, then a settle wait for the virtual default to return on its own (display wake and
/// DisplayPort renegotiation briefly drop it, and restarting then is unnecessary and audible).
///
/// With the budget used up nothing would be restarted anyway, so that branch never blocks on
/// the settle wait (this runs on every tick while holding the restart lock). It reports the
/// suppression only once the stale state has lasted the settle window, so a brief drop does
/// not log a misleading warning. The system queries are injected so every branch is
/// unit-testable.
fn recover_stale_eqmac(
    is_healthy: impl Fn() -> bool,
    cooldown_elapsed: impl Fn() -> bool,
    budget_exhausted: impl Fn() -> bool,
    settles_on_its_own: impl Fn() -> bool,
    stale_persisted: impl Fn() -> bool,
    forget_stale: impl Fn(),
    restart: impl FnOnce() -> Result<EqMacEnsureResult, RustyJackError>,
) -> Result<EqMacEnsureResult, RustyJackError> {
    let already_running = || {
        Ok(EqMacEnsureResult {
            action: EqMacEnsureAction::AlreadyRunning,
        })
    };
    // Another process may have recovered while we waited for the lock.
    if is_healthy() {
        forget_stale();
        return already_running();
    }
    if !cooldown_elapsed() {
        return already_running();
    }
    if budget_exhausted() {
        let persisted = stale_persisted();
        // A healthy observer that ran before the marker existed returned without taking the
        // lock, so it could not clear an episode written just after it. Re-check now that the
        // marker is visible to everyone.
        if is_healthy() {
            forget_stale();
            return already_running();
        }
        return if persisted {
            Ok(restart_suppressed_result())
        } else {
            already_running()
        };
    }
    if settles_on_its_own() {
        forget_stale();
        return already_running();
    }
    forget_stale();
    restart()
}

/// Human-readable lines for stderr after ensuring eqMac.
#[must_use]
pub fn format_ensure_messages(result: EqMacEnsureResult) -> Vec<String> {
    match result.action {
        EqMacEnsureAction::NotNeeded | EqMacEnsureAction::AlreadyRunning => vec![],
        EqMacEnsureAction::Launched => {
            vec!["Started eqMac (software volume for HDMI/DisplayPort).".into()]
        }
        EqMacEnsureAction::Restarted => {
            vec![
                "Restarted eqMac to restore HDMI/DisplayPort volume control (virtual default was missing)."
                    .into(),
            ]
        }
        EqMacEnsureAction::RestartSuppressed => vec![format!(
            "warning: eqMac restarts suppressed: {EQMAC_RESTART_MAX_PER_WINDOW} automatic recovery restarts in the last {} minutes did not keep the virtual default output. Not restarting again until the window passes; check that the display output is stable (rusty-jack doctor).",
            EQMAC_RESTART_WINDOW.as_secs() / 60
        )],
        EqMacEnsureAction::NotInstalled => vec![],
    }
}

fn classify_eqmac_launch(success: bool, stderr: &str) -> Result<EqMacLaunchAction, RustyJackError> {
    if success {
        return Ok(EqMacLaunchAction::Launched);
    }
    if stderr.contains("Unable to find application named") {
        return Ok(EqMacLaunchAction::NotInstalled);
    }

    Err(RustyJackError::AppLaunch(format!(
        "failed to launch eqMac: {stderr}"
    )))
}

fn eqmac_last_restart_path() -> Option<PathBuf> {
    eqmac_state_dir().map(|dir| dir.join(EQMAC_LAST_RESTART_FILE_NAME))
}

fn eqmac_restart_cooldown_elapsed() -> bool {
    let Some(path) = eqmac_last_restart_path() else {
        return true;
    };
    let mut raw = String::new();
    let Ok(mut file) = File::open(&path) else {
        return true;
    };
    if file.read_to_string(&mut raw).is_err() {
        return true;
    }
    let Ok(secs) = raw.trim().parse::<u64>() else {
        return true;
    };
    let Some(at) = UNIX_EPOCH.checked_add(Duration::from_secs(secs)) else {
        return true;
    };
    match SystemTime::now().duration_since(at) {
        Ok(elapsed) => elapsed >= EQMAC_RESTART_COOLDOWN,
        Err(_) => true,
    }
}

fn eqmac_restart_history_path() -> Option<PathBuf> {
    eqmac_state_dir().map(|dir| dir.join(EQMAC_RESTART_HISTORY_FILE_NAME))
}

/// Unix timestamps (seconds) of recent automatic restarts; unreadable state counts as none.
fn read_eqmac_restart_history() -> Vec<u64> {
    let Some(path) = eqmac_restart_history_path() else {
        return Vec::new();
    };
    read_restart_history(&path).unwrap_or_default()
}

fn read_restart_history(path: &Path) -> std::io::Result<Vec<u64>> {
    match std::fs::read_to_string(path) {
        Ok(raw) => Ok(raw.lines().filter_map(|l| l.trim().parse().ok()).collect()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Restarts from `now - window` up to `now`.
///
/// Records dated after `now` come from a clock that later moved backward; keeping them would
/// extend suppression beyond the window, so they are ignored (and dropped when history is
/// rewritten). The cooldown treats future timestamps the same way.
fn restarts_within_window(history: &[u64], now: u64, window: Duration) -> Vec<u64> {
    let cutoff = now.saturating_sub(window.as_secs());
    history
        .iter()
        .copied()
        .filter(|at| (cutoff..=now).contains(at))
        .collect()
}

fn restart_budget_exhausted_for(history: &[u64], now: u64) -> bool {
    restarts_within_window(history, now, EQMAC_RESTART_WINDOW).len() >= EQMAC_RESTART_MAX_PER_WINDOW
}

/// Automatic eqMac restarts recorded inside [`EQMAC_RESTART_WINDOW`] (for `doctor`).
#[must_use]
pub fn eqmac_restarts_in_window() -> usize {
    restarts_within_window(
        &read_eqmac_restart_history(),
        now_unix_secs(),
        EQMAC_RESTART_WINDOW,
    )
    .len()
}

fn eqmac_restart_budget_exhausted() -> bool {
    restart_budget_exhausted_for(&read_eqmac_restart_history(), now_unix_secs())
}

/// First call per suppression episode reports `RestartSuppressed`; later calls stay quiet.
fn restart_suppressed_result() -> EqMacEnsureResult {
    let already_reported = RESTART_SUPPRESSION_REPORTED.swap(true, Ordering::Relaxed);
    EqMacEnsureResult {
        action: if already_reported {
            EqMacEnsureAction::AlreadyRunning
        } else {
            EqMacEnsureAction::RestartSuppressed
        },
    }
}

fn eqmac_state_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var(ENV_STATE_DIR) {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir));
        }
    }
    if cfg!(test) {
        return None;
    }
    let home = std::env::var("HOME").ok()?;
    Some(PathBuf::from(home).join(".local/state/rusty-jack"))
}

fn kill_eqmac_app() {
    crate::process_detect::kill_processes_with_exact_name(EQMAC_APP_NAME);
}

fn launch_eqmac_app() -> Result<EqMacLaunchAction, RustyJackError> {
    let output = std::process::Command::new("open")
        .args(["-a", EQMAC_APP_NAME])
        .output()
        .map_err(RustyJackError::Io)?;

    classify_eqmac_launch(
        output.status.success(),
        &String::from_utf8_lossy(&output.stderr),
    )
}

fn quit_eqmac_app() {
    let _ = std::process::Command::new("osascript")
        .args(["-e", "tell application \"eqMac\" to quit"])
        .output();
}

/// Record a restart time for the cooldown.
fn record_eqmac_restart() {
    let Some(path) = eqmac_last_restart_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, format!("{}\n", now_unix_secs()));
}

/// Reserve one recovery restart in the persisted budget before restarting.
///
/// Fails when the history cannot be read or written, so a broken state directory stops counted
/// restarts instead of silently disabling the limit. Startup restarts never call this.
fn reserve_recovery_restart() -> std::io::Result<()> {
    let Some(path) = eqmac_restart_history_path() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no state directory (HOME is unset and RUSTY_JACK_STATE_DIR is not set)",
        ));
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let now = now_unix_secs();
    let mut recent =
        restarts_within_window(&read_restart_history(&path)?, now, EQMAC_RESTART_WINDOW);
    recent.push(now);
    let body: String = recent.iter().map(|at| format!("{at}\n")).collect();
    write_restart_history_atomically(&path, |file| file.write_all(body.as_bytes()))
}

fn write_restart_history_atomically(
    path: &Path,
    write: impl FnOnce(&mut File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);
    let temp_path = path.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)?;
    let result = write(&mut file).and_then(|()| std::fs::rename(&temp_path, path));
    if result.is_err() {
        let _ = std::fs::remove_file(temp_path);
    }
    result
}

/// Restart for stale-virtual-default recovery, counted against the restart budget.
fn restart_counted_against_budget() -> Result<EqMacEnsureResult, RustyJackError> {
    if let Err(err) = reserve_recovery_restart() {
        if !HISTORY_ERROR_REPORTED.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "[eqmac] cannot record eqMac restart history ({err}); not restarting eqMac because the restart limit cannot be enforced"
            );
        }
        return Ok(EqMacEnsureResult {
            action: EqMacEnsureAction::AlreadyRunning,
        });
    }
    HISTORY_ERROR_REPORTED.store(false, Ordering::Relaxed);
    RESTART_SUPPRESSION_REPORTED.store(false, Ordering::Relaxed);
    restart_eqmac_app()
}

/// UID of the CoreAudio default output, or `unknown` when it cannot be read.
fn default_output_uid_for_log() -> String {
    #[cfg(target_os = "macos")]
    {
        crate::coreaudio::volume::default_output_uid().unwrap_or_else(|| "unknown".into())
    }
    #[cfg(not(target_os = "macos"))]
    {
        "unknown".into()
    }
}

/// Why a restart is about to happen, so a restart loop can be diagnosed from the log.
fn restart_diagnostics(running: bool, history: &[u64], now: u64) -> String {
    format!(
        "eqMac restart: running={running} default_output_uid={} restarts_last_hour={}",
        default_output_uid_for_log(),
        restarts_within_window(history, now, EQMAC_RESTART_WINDOW).len()
    )
}

fn restart_eqmac_app() -> Result<EqMacEnsureResult, RustyJackError> {
    // Default target (this module), not "daemon": the default `rusty_jack=info` filter drops
    // the `daemon` target, which would hide these lines from foreground and `apply` runs.
    tracing::info!(
        "[eqmac] {}",
        restart_diagnostics(
            eqmac_is_running(),
            &read_eqmac_restart_history(),
            now_unix_secs()
        )
    );
    if eqmac_is_running() {
        quit_eqmac_app();
        let _ = wait_for_eqmac_shutdown(EQMAC_STARTUP_WAIT);
        if eqmac_is_running() {
            kill_eqmac_app();
            let _ = wait_for_eqmac_shutdown(EQMAC_STARTUP_WAIT);
        }
    }

    match launch_eqmac_app()? {
        EqMacLaunchAction::Launched => {
            record_eqmac_restart();
            let _ = wait_for_eqmac_running(EQMAC_STARTUP_WAIT);
            let _ = wait_for_eqmac_virtual_default(EQMAC_STARTUP_WAIT);
            Ok(EqMacEnsureResult {
                action: EqMacEnsureAction::Restarted,
            })
        }
        EqMacLaunchAction::NotInstalled => Ok(EqMacEnsureResult {
            action: EqMacEnsureAction::NotInstalled,
        }),
    }
}

fn wait_for_eqmac_running(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if eqmac_is_running() {
            return true;
        }
        thread::sleep(EQMAC_STARTUP_POLL);
    }
    eqmac_is_running()
}

fn wait_for_eqmac_shutdown(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !eqmac_is_running() {
            return true;
        }
        thread::sleep(EQMAC_STARTUP_POLL);
    }
    !eqmac_is_running()
}

fn wait_for_eqmac_virtual_default(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if eqmac_virtual_default_is_active() {
            return true;
        }
        thread::sleep(EQMAC_STARTUP_POLL);
    }
    eqmac_virtual_default_is_active()
}

fn with_eqmac_restart_lock<T>(
    f: impl FnOnce(Option<&File>) -> Result<T, RustyJackError>,
) -> Result<T, RustyJackError> {
    let Some(path) = eqmac_last_restart_path() else {
        return f(None);
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(RustyJackError::Io)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(RustyJackError::Io)?;
    flock_exclusive(&file)?;
    let result = f(Some(&file));
    let _ = flock_unlock(&file);
    result
}

fn flock_exclusive(file: &File) -> Result<(), RustyJackError> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        #[allow(unsafe_code)]
        // SAFETY: `file` remains open for the duration of this flock call.
        let status = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if status != 0 {
            return Err(RustyJackError::Io(std::io::Error::last_os_error()));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(())
    }
}

fn flock_unlock(file: &File) -> Result<(), RustyJackError> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        #[allow(unsafe_code)]
        // SAFETY: `file` remains open for the duration of this flock call.
        let status = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        if status != 0 {
            return Err(RustyJackError::Io(std::io::Error::last_os_error()));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EqMacLaunchAction {
    Launched,
    NotInstalled,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output_device::OutputDevice;
    use crate::transport::TransportKind;

    fn device(uid: &str, transport: TransportKind) -> OutputDevice {
        OutputDevice {
            id: 1,
            uid: uid.into(),
            name: "Out".into(),
            transport,
            is_alive: true,
            is_default: false,
            is_active: false,
        }
    }

    #[test]
    fn test_routing_needs_eqmac_for_hdmi() {
        let devices = vec![device("hdmi", TransportKind::Hdmi)];
        assert!(routing_needs_eqmac(&devices, "hdmi"));
    }

    #[test]
    fn test_routing_needs_eqmac_not_for_builtin() {
        let devices = vec![device("builtin", TransportKind::BuiltIn)];
        assert!(!routing_needs_eqmac(&devices, "builtin"));
    }

    #[test]
    fn test_format_ensure_launched_message() {
        let lines = format_ensure_messages(EqMacEnsureResult {
            action: EqMacEnsureAction::Launched,
        });
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("Started eqMac"));
    }

    #[test]
    fn test_format_ensure_restarted_message() {
        let lines = format_ensure_messages(EqMacEnsureResult {
            action: EqMacEnsureAction::Restarted,
        });
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("Restarted eqMac"));
        assert!(lines[0].contains("virtual default was missing"));
    }

    #[test]
    fn test_format_ensure_not_installed_stays_quiet() {
        let lines = format_ensure_messages(EqMacEnsureResult {
            action: EqMacEnsureAction::NotInstalled,
        });
        assert!(lines.is_empty());
    }

    #[test]
    fn test_missing_eqmac_app_is_not_fatal() {
        let result =
            classify_eqmac_launch(false, "Unable to find application named 'eqMac'\n").unwrap();
        assert_eq!(result, EqMacLaunchAction::NotInstalled);
    }

    #[test]
    fn test_eqmac_driver_backup_dir_uses_config_parent() {
        let backup_dir = eqmac_driver_backup_dir_for_config_path(Path::new(
            "/Users/example/.config/rusty-jack/config.json",
        ));
        assert_eq!(
            backup_dir,
            PathBuf::from("/Users/example/.config/rusty-jack/driver-backups")
        );
    }

    #[test]
    fn test_eqmac_volume_control_healthy_requires_running_and_virtual_default() {
        assert!(eqmac_volume_control_is_healthy(true, true));
        assert!(!eqmac_volume_control_is_healthy(true, false));
        assert!(!eqmac_volume_control_is_healthy(false, true));
        assert!(!eqmac_volume_control_is_healthy(false, false));
    }

    #[test]
    fn test_eqmac_restart_cooldown_reads_persisted_timestamp() {
        with_state_dir(|| {
            let path = eqmac_last_restart_path().expect("state dir set");
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs();
            std::fs::write(&path, format!("{now}\n")).unwrap();
            assert!(!eqmac_restart_cooldown_elapsed());
            let old = now.saturating_sub(EQMAC_RESTART_COOLDOWN.as_secs() + 5);
            std::fs::write(&path, format!("{old}\n")).unwrap();
            assert!(eqmac_restart_cooldown_elapsed());
        });
    }

    #[test]
    fn test_restart_budget_allows_until_limit() {
        let now = 100_000;
        let history = [now - 10, now - 20];
        assert!(!restart_budget_exhausted_for(&history, now));
        let history = [now - 10, now - 20, now - 30];
        assert!(restart_budget_exhausted_for(&history, now));
    }

    #[test]
    fn test_restart_budget_ignores_restarts_outside_window() {
        let now = 100_000;
        let old = now - EQMAC_RESTART_WINDOW.as_secs() - 1;
        let history = [old, old - 5, old - 10, now - 5];
        assert!(!restart_budget_exhausted_for(&history, now));
    }

    #[test]
    fn test_reserve_persists_history_and_prunes_old_entries() {
        with_state_dir(|| {
            let history_path = eqmac_restart_history_path().expect("state dir set");
            let now = now_unix_secs();
            let old = now - EQMAC_RESTART_WINDOW.as_secs() - 60;
            std::fs::write(&history_path, format!("{old}\n{}\n", now - 5)).unwrap();
            reserve_recovery_restart().unwrap();
            let history = read_eqmac_restart_history();
            assert_eq!(history.len(), 2);
            assert!(!history.contains(&old));
        });
    }

    #[test]
    fn test_reserve_creates_missing_history() {
        with_state_dir(|| {
            reserve_recovery_restart().unwrap();
            assert_eq!(read_eqmac_restart_history().len(), 1);
        });
    }

    #[test]
    fn test_reserve_fails_when_history_cannot_be_read() {
        with_state_dir(|| {
            let path = eqmac_restart_history_path().unwrap();
            std::fs::write(&path, [0xff]).unwrap();
            assert_eq!(
                reserve_recovery_restart().unwrap_err().kind(),
                std::io::ErrorKind::InvalidData
            );
            assert_eq!(
                restart_counted_against_budget().unwrap().action,
                EqMacEnsureAction::AlreadyRunning
            );
            assert_eq!(std::fs::read(path).unwrap(), [0xff]);
        });
    }

    #[test]
    fn test_failed_history_write_preserves_previous_reservations() {
        with_state_dir(|| {
            let path = eqmac_restart_history_path().unwrap();
            let now = now_unix_secs();
            let original = format!("{}\n{}\n", now - 2, now - 1);
            std::fs::write(&path, &original).unwrap();
            let result = write_restart_history_atomically(&path, |file| {
                file.write_all(b"partial")?;
                Err(std::io::Error::other("simulated write failure"))
            });
            assert!(result.is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            // Only look for leftover temp files: unrelated tests may write other files into the
            // published state dir (for example pre-install-default.json) without this lock.
            let leftover_temp_files = std::fs::read_dir(path.parent().unwrap())
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
                .count();
            assert_eq!(leftover_temp_files, 0);
            reserve_recovery_restart().unwrap();
            assert!(eqmac_restart_budget_exhausted());
        });
    }

    #[test]
    fn test_reserve_fails_when_history_cannot_be_written() {
        with_state_dir(|| {
            // A directory where the history file belongs makes the write fail.
            std::fs::create_dir_all(eqmac_restart_history_path().unwrap()).unwrap();
            assert!(reserve_recovery_restart().is_err());
            // The restart is refused (before touching eqMac) rather than left uncounted.
            let result = restart_counted_against_budget().unwrap();
            assert_eq!(result.action, EqMacEnsureAction::AlreadyRunning);
        });
    }

    #[test]
    fn test_reserve_fails_closed_without_a_state_directory() {
        // Holds the shared lock, so no other test sets the state dir while it is unset here.
        let _guard = crate::test_support::STATE_DIR_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::env::remove_var(ENV_STATE_DIR);
        let err = reserve_recovery_restart().unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn test_startup_restart_path_does_not_touch_budget_history() {
        with_state_dir(|| {
            record_eqmac_restart();
            assert!(read_eqmac_restart_history().is_empty());
            // The cooldown timestamp is still recorded.
            assert!(!eqmac_restart_cooldown_elapsed());
        });
    }

    #[test]
    fn test_future_dated_restarts_after_a_clock_correction_are_ignored() {
        let now = 100_000;
        let future = [now + 7_200, now + 7_260, now + 7_320];
        assert!(!restart_budget_exhausted_for(&future, now));
        // Valid records from the past hour are preserved.
        let mixed = [now - 10, now - 20, now + 7_200, now + 7_260];
        assert_eq!(
            restarts_within_window(&mixed, now, EQMAC_RESTART_WINDOW),
            vec![now - 10, now - 20]
        );
        assert!(!restart_budget_exhausted_for(&mixed, now));
    }

    #[test]
    fn test_restart_suppression_reported_once_per_episode() {
        with_state_dir(|| {
            assert_eq!(
                restart_suppressed_result().action,
                EqMacEnsureAction::RestartSuppressed
            );
            assert_eq!(
                restart_suppressed_result().action,
                EqMacEnsureAction::AlreadyRunning
            );
        });
    }

    #[test]
    fn test_format_ensure_restart_suppressed_is_a_warning() {
        let lines = format_ensure_messages(EqMacEnsureResult {
            action: EqMacEnsureAction::RestartSuppressed,
        });
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("warning:"));
        assert!(lines[0].contains("suppressed"));
    }

    fn restart_ok() -> Result<EqMacEnsureResult, RustyJackError> {
        Ok(EqMacEnsureResult {
            action: EqMacEnsureAction::Restarted,
        })
    }

    /// Run the recovery decision with scripted answers; `persisted` is "stale for the settle
    /// window". Closures that must not run for a branch panic if they do.
    fn recover_action(
        healthy: bool,
        cooled_down: bool,
        exhausted: bool,
        settles: bool,
        persisted: bool,
    ) -> EqMacEnsureAction {
        with_state_dir(|| {
            recover_stale_eqmac(
                || healthy,
                || cooled_down,
                || exhausted,
                || settles,
                || persisted,
                || {},
                restart_ok,
            )
            .unwrap()
            .action
        })
    }

    #[test]
    fn test_recover_stale_restarts_when_stale_cooled_down_and_in_budget() {
        assert_eq!(
            recover_action(false, true, false, false, false),
            EqMacEnsureAction::Restarted
        );
    }

    #[test]
    fn test_recover_stale_skips_when_already_healthy_or_cooling_down() {
        assert_eq!(
            recover_action(true, true, false, false, false),
            EqMacEnsureAction::AlreadyRunning
        );
        assert_eq!(
            recover_action(false, false, false, false, false),
            EqMacEnsureAction::AlreadyRunning
        );
    }

    #[test]
    fn test_recover_stale_skips_restart_when_the_virtual_default_settles_on_its_own() {
        assert_eq!(
            recover_action(false, true, false, true, false),
            EqMacEnsureAction::AlreadyRunning
        );
    }

    #[test]
    fn test_recover_stale_exhausted_budget_is_quiet_until_staleness_persists() {
        // A brief drop with the budget used up: no restart and no suppression warning.
        assert_eq!(
            recover_action(false, true, true, false, false),
            EqMacEnsureAction::AlreadyRunning
        );
        // Still stale after the settle window: report the suppression.
        assert_eq!(
            recover_action(false, true, true, false, true),
            EqMacEnsureAction::RestartSuppressed
        );
    }

    #[test]
    fn test_recover_stale_with_an_exhausted_budget_never_waits_or_restarts() {
        let result = with_state_dir(|| {
            recover_stale_eqmac(
                || false,
                || true,
                || true,
                || panic!("the settle wait must not run when the budget is exhausted"),
                || true,
                || {},
                || panic!("restart must not run when the budget is exhausted"),
            )
        });
        assert_eq!(result.unwrap().action, EqMacEnsureAction::RestartSuppressed);
    }

    #[test]
    fn test_stale_episode_persists_after_the_settle_window() {
        let settle = EQMAC_STALE_SETTLE.as_millis() as u64;
        let (marker, persisted) = stale_episode_step(None, 1_000_000);
        assert!(!persisted);
        assert_eq!(marker, (1_000_000, 1_000_000));
        let (marker, persisted) = stale_episode_step(Some(marker), 1_000_000 + settle - 1);
        assert!(!persisted);
        let (_, persisted) = stale_episode_step(Some(marker), 1_000_000 + settle);
        assert!(persisted);
    }

    #[test]
    fn test_stale_episode_persists_with_a_slow_poll_interval() {
        // Ticks two minutes apart (a large poll_interval_ms) still form one episode.
        let tick = 120_000;
        let (marker, persisted) = stale_episode_step(None, 5_000_000);
        assert!(!persisted);
        let (marker, persisted) = stale_episode_step(Some(marker), 5_000_000 + tick);
        assert!(persisted);
        assert_eq!(marker.0, 5_000_000);
    }

    #[test]
    fn test_stale_episode_restarts_after_a_gap_or_a_clock_correction() {
        let settle = EQMAC_STALE_SETTLE.as_millis() as u64;
        let gap = EQMAC_STALE_EPISODE_GAP.as_millis() as u64;
        let now = 10_000_000;
        // Last seen long ago (healthy in between, or the observer died): a new episode.
        let (marker, persisted) = stale_episode_step(Some((now - 5 * gap, now - 2 * gap)), now);
        assert!(!persisted);
        assert_eq!(marker, (now, now));
        // A marker dated in the future (clock moved backward) is not trusted.
        let (marker, persisted) = stale_episode_step(Some((now + settle, now + settle)), now);
        assert!(!persisted);
        assert_eq!(marker, (now, now));
    }

    #[test]
    fn test_healthy_clears_the_stale_marker_only_when_still_healthy_under_the_lock() {
        with_state_dir(|| {
            let path = eqmac_stale_since_path().unwrap();
            // No marker: the common case never even evaluates health or takes the lock.
            clear_stale_marker_under_lock(|| panic!("no marker, so nothing to re-check"));
            assert!(!path.exists());
            // Marker present but eqMac went stale again before the lock: keep it.
            std::fs::write(&path, "1 1\n").unwrap();
            clear_stale_marker_under_lock(|| false);
            assert!(path.exists());
            // Still healthy under the lock: clear it.
            clear_stale_marker_under_lock(|| true);
            assert!(!path.exists());
        });
    }

    #[test]
    fn test_stale_episode_still_persists_when_the_marker_cannot_be_written() {
        with_state_dir(|| {
            let path = eqmac_stale_since_path().unwrap();
            // A directory where the marker file belongs makes every write fail.
            std::fs::create_dir_all(&path).unwrap();
            let memory = std::sync::Mutex::new(None);
            let settle = EQMAC_STALE_SETTLE.as_millis() as u64;
            assert!(!stale_persisted_at(&path, &memory, 1_000_000));
            assert!(stale_persisted_at(&path, &memory, 1_000_000 + settle));
        });
    }

    #[cfg(unix)]
    #[test]
    fn test_a_readable_but_unwritable_marker_does_not_freeze_the_episode() {
        use std::os::unix::fs::PermissionsExt;
        with_state_dir(|| {
            let path = eqmac_stale_since_path().unwrap();
            let settle = EQMAC_STALE_SETTLE.as_millis() as u64;
            let gap = EQMAC_STALE_EPISODE_GAP.as_millis() as u64;
            let now = 100_000_000;
            // An old marker (older than the episode gap) that can be read but not rewritten.
            std::fs::write(&path, format!("{} {}\n", now - 3 * gap, now - 2 * gap)).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
            if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
                return; // privileged user: the permission bits do not block writes here
            }
            let memory = std::sync::Mutex::new(None);
            assert!(!stale_persisted_at(&path, &memory, now));
            // The frozen file alone would start a new episode again; the newer copy in memory
            // keeps the real one going.
            assert!(stale_persisted_at(&path, &memory, now + settle));
        });
    }

    #[test]
    fn test_a_marker_cleared_by_another_process_starts_a_new_episode() {
        with_state_dir(|| {
            let path = eqmac_stale_since_path().unwrap();
            let memory = std::sync::Mutex::new(None);
            let settle = EQMAC_STALE_SETTLE.as_millis() as u64;
            assert!(!stale_persisted_at(&path, &memory, 1_000_000));
            assert!(path.exists());
            // Another process saw eqMac healthy and deleted the shared marker.
            std::fs::remove_file(&path).unwrap();
            // A new drop is a new episode: the in-memory copy of the old one is ignored.
            assert!(!stale_persisted_at(&path, &memory, 1_000_000 + settle));
        });
    }

    #[cfg(unix)]
    #[test]
    fn test_a_marker_deleted_after_a_failed_write_ends_the_in_memory_episode() {
        use std::os::unix::fs::PermissionsExt;
        with_state_dir(|| {
            let path = eqmac_stale_since_path().unwrap();
            let settle = EQMAC_STALE_SETTLE.as_millis() as u64;
            let now = 100_000_000;
            std::fs::write(&path, format!("{} {}\n", now - 10, now - 10)).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
            if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
                return; // privileged user: the permission bits do not block writes here
            }
            let memory = std::sync::Mutex::new(None);
            assert!(!stale_persisted_at(&path, &memory, now));
            // Another process saw eqMac healthy and deleted the read-only marker.
            std::fs::remove_file(&path).unwrap();
            assert!(!stale_persisted_at(&path, &memory, now + settle));
        });
    }

    #[cfg(unix)]
    #[test]
    fn test_a_future_dated_unwritable_marker_does_not_beat_the_in_memory_episode() {
        use std::os::unix::fs::PermissionsExt;
        with_state_dir(|| {
            let path = eqmac_stale_since_path().unwrap();
            let settle = EQMAC_STALE_SETTLE.as_millis() as u64;
            let now = 100_000_000;
            // The clock moved back after this marker was written.
            std::fs::write(&path, format!("{} {}\n", now + 5_000, now + 5_000)).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
            if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
                return; // privileged user: the permission bits do not block writes here
            }
            let memory = std::sync::Mutex::new(None);
            assert!(!stale_persisted_at(&path, &memory, now));
            assert!(stale_persisted_at(&path, &memory, now + settle));
        });
    }

    #[test]
    fn test_a_healthy_observation_ends_the_in_memory_episode_even_without_a_marker() {
        with_state_dir(|| {
            let path = eqmac_stale_since_path().unwrap();
            // The marker can never be written, so only the in-memory copy tracks the episode.
            std::fs::create_dir_all(&path).unwrap();
            let settle = EQMAC_STALE_SETTLE.as_millis() as u64;
            assert!(!stale_persisted_at(
                &path,
                &STALE_EPISODE_IN_MEMORY,
                1_000_000
            ));
            // No marker file exists any more (the state dir accepts none), so only the in-memory
            // copy can end the episode.
            std::fs::remove_dir(&path).unwrap();
            clear_stale_marker_under_lock(|| true);
            // A new drop starts a fresh settle window instead of inheriting the old episode.
            assert!(!stale_persisted_at(
                &path,
                &STALE_EPISODE_IN_MEMORY,
                1_000_000 + settle
            ));
        });
    }

    #[test]
    fn test_recover_stale_rechecks_health_after_writing_the_marker() {
        let checks = std::cell::Cell::new(0);
        let forgotten = std::cell::Cell::new(false);
        // Stale on entry, but a healthy observer got in before the marker was visible.
        let result = with_state_dir(|| {
            recover_stale_eqmac(
                || {
                    checks.set(checks.get() + 1);
                    checks.get() > 1
                },
                || true,
                || true,
                || panic!("no settle wait with an exhausted budget"),
                || true,
                || forgotten.set(true),
                || panic!("no restart"),
            )
        });
        assert_eq!(result.unwrap().action, EqMacEnsureAction::AlreadyRunning);
        assert!(forgotten.get());
    }

    #[test]
    fn test_stale_marker_is_shared_through_the_state_dir_and_cleared() {
        with_state_dir(|| {
            let path = eqmac_stale_since_path().unwrap();
            // First observation in a fresh process: quiet, and recorded.
            assert!(!stale_persisted());
            assert!(read_stale_marker(&path).is_some());
            // The daemon saw it stale for at least the settle window: a CLI run reports.
            let now = now_unix_millis();
            std::fs::write(&path, format!("{} {}\n", now - 10_000, now - 1_000)).unwrap();
            assert!(stale_persisted());
            forget_stale();
            assert!(!path.exists());
        });
    }

    #[test]
    fn test_restart_diagnostics_report_state_and_recent_restarts() {
        let now = 100_000;
        let history = [now - 10, now - EQMAC_RESTART_WINDOW.as_secs() - 5];
        let line = restart_diagnostics(true, &history, now);
        assert!(line.contains("running=true"), "{line}");
        assert!(line.contains("default_output_uid="), "{line}");
        assert!(line.contains("restarts_last_hour=1"), "{line}");
    }

    fn with_state_dir<T>(f: impl FnOnce() -> T) -> T {
        let _guard = crate::test_support::STATE_DIR_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        RESTART_SUPPRESSION_REPORTED.store(false, Ordering::Relaxed);
        HISTORY_ERROR_REPORTED.store(false, Ordering::Relaxed);
        *STALE_EPISODE_IN_MEMORY
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var(ENV_STATE_DIR, dir.path());
        let result = f();
        std::env::remove_var(ENV_STATE_DIR);
        result
    }

    #[test]
    fn test_other_eqmac_launch_failure_stays_fatal() {
        let err = classify_eqmac_launch(false, "permission denied").unwrap_err();
        assert!(matches!(err, RustyJackError::AppLaunch(_)));
    }
}
