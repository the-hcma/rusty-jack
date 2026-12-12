//! Background supervisor loop for `rusty-jack daemon`.

use crate::activity::ActivityMonitor;
use crate::apply::{preferred_uid, switch_output, ApplyResult, SwitchOptions};
use crate::config::{load_config, Config};
use crate::coreaudio::AudioHal;
#[cfg(target_os = "macos")]
use crate::coreaudio::{CoreAudioEvent, CoreAudioListener};
use crate::hdmi_displayport_volume_control::{
    ensure_hdmi_displayport_volume_control_for_target, format_ensure_messages,
    recover_hdmi_displayport_volume_control_for_target, HdmiDisplayPortVolumeControlEnsureAction,
    HdmiDisplayPortVolumeControlEnsureResult,
};
use crate::network::{current_network_access_snapshot, NetworkAccessSnapshot};
use crate::output_device::OutputDevice;
use crate::passthrough::PassthroughController;
use crate::passthrough::{
    passthrough_physical_uid, select_effective_routing_target, select_physical_routing_target,
    volume_for_effective_target,
};
use crate::policy::{select_fallback_target, RoutingTarget};
use crate::scalar_webapi_device::ScalarWebApiDeviceWakeResult;
use crate::system_default::DeviceList;
use crate::volume_memory::remember_active_non_preferred;
use crate::RustyJackError;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

const MIN_SCALAR_WEBAPI_DEVICE_STARTUP_FALLBACK_GRACE: Duration = Duration::from_secs(30);

/// Why the daemon is evaluating policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonTickReason {
    Startup,
    StartupRetry,
    Scheduled,
    /// Mac transitioned from idle to active (keyboard/mouse activity resumed).
    UserActivity,
    /// Mac is active and the daemon is keeping ScalarWebAPI devices and eqMac alive.
    KeepAwake,
}

/// Outcome of one daemon policy evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonTickResult {
    AutoSwitchDisabled,
    Switched(ApplyResult),
    NoChange(ApplyResult),
}

/// Mutable state carried between daemon polls.
#[derive(Debug)]
pub struct DaemonState {
    activity_phase: ActivityPhase,
    network_access_observed: bool,
    network_access: Option<NetworkAccessSnapshot>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivityPhase {
    Unknown,
    Idle,
    ConfirmingActive {
        since: Instant,
        last_idle_duration: Duration,
        saw_fresh_activity: bool,
    },
    Active,
}

/// Outcome of one activity poll sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivityObservation {
    pub is_idle: bool,
    pub became_active: bool,
    pub is_confirmed_active: bool,
}

impl Default for DaemonState {
    fn default() -> Self {
        Self {
            activity_phase: ActivityPhase::Unknown,
            network_access_observed: false,
            network_access: None,
        }
    }
}

impl DaemonState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Track idle/active phases and return true only on a confirmed idle→active transition.
    #[must_use]
    pub fn observe_activity(
        &mut self,
        idle_duration: Duration,
        idle_threshold: Duration,
        confirm_duration: Duration,
    ) -> ActivityObservation {
        let is_idle = idle_duration >= idle_threshold;
        let now = Instant::now();

        if is_idle {
            self.activity_phase = ActivityPhase::Idle;
            return ActivityObservation {
                is_idle: true,
                became_active: false,
                is_confirmed_active: false,
            };
        }

        let became_active = match self.activity_phase {
            ActivityPhase::Unknown => {
                self.activity_phase = ActivityPhase::Active;
                false
            }
            ActivityPhase::Idle => {
                if confirm_duration.is_zero() {
                    self.activity_phase = ActivityPhase::Active;
                    true
                } else {
                    self.activity_phase = ActivityPhase::ConfirmingActive {
                        since: now,
                        last_idle_duration: idle_duration,
                        saw_fresh_activity: false,
                    };
                    false
                }
            }
            ActivityPhase::ConfirmingActive {
                since,
                last_idle_duration,
                mut saw_fresh_activity,
            } => {
                if idle_duration < last_idle_duration {
                    saw_fresh_activity = true;
                }
                if confirm_duration.is_zero()
                    || (now.duration_since(since) >= confirm_duration && saw_fresh_activity)
                {
                    self.activity_phase = ActivityPhase::Active;
                    true
                } else {
                    self.activity_phase = ActivityPhase::ConfirmingActive {
                        since,
                        last_idle_duration: idle_duration,
                        saw_fresh_activity,
                    };
                    false
                }
            }
            ActivityPhase::Active => false,
        };

        ActivityObservation {
            is_idle: false,
            became_active,
            is_confirmed_active: matches!(self.activity_phase, ActivityPhase::Active),
        }
    }

    pub fn observe_network_access(
        &mut self,
        snapshot: Option<NetworkAccessSnapshot>,
    ) -> NetworkAccessChange {
        let changed = self.network_access_observed
            && match (&self.network_access, &snapshot) {
                (Some(previous), Some(current)) => previous != current,
                (Some(_), None) | (None, Some(_)) => true,
                (None, None) => false,
            };
        self.network_access_observed = true;
        self.network_access = snapshot;

        if changed {
            NetworkAccessChange::Changed
        } else {
            NetworkAccessChange::Unchanged
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkAccessChange {
    Unchanged,
    Changed,
}

/// Evaluate policy once for the daemon.
pub fn daemon_tick(
    hal: &dyn AudioHal,
    config: &Config,
    reason: DaemonTickReason,
) -> Result<(DaemonTickResult, DeviceList), RustyJackError> {
    daemon_tick_with_hooks(
        hal,
        config,
        reason,
        &daemon_hooks(ScalarWebApiDeviceFallbackPermission::Allowed),
        None,
    )
}

type HdmiDisplayPortVolumeControlEnsureFn<'a> = dyn Fn(&[OutputDevice], &str) -> Result<HdmiDisplayPortVolumeControlEnsureResult, RustyJackError>
    + 'a;
type HdmiDisplayPortVolumeControlRecoverFn<'a> = dyn Fn(&[OutputDevice], &str) -> Result<HdmiDisplayPortVolumeControlEnsureResult, RustyJackError>
    + 'a;

struct HdmiDisplayPortVolumeControlHooks<'a> {
    ensure: &'a HdmiDisplayPortVolumeControlEnsureFn<'a>,
    recover: &'a HdmiDisplayPortVolumeControlRecoverFn<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScalarWebApiDeviceFallbackPermission {
    Allowed,
    Suppressed,
}

type ScalarWebApiDeviceWakeFn<'a> = dyn Fn(
        &Config,
        &[OutputDevice],
        &str,
        Option<&str>,
    ) -> Result<Option<ScalarWebApiDeviceWakeResult>, RustyJackError>
    + 'a;

struct ScalarWebApiDeviceHooks<'a> {
    fallback: ScalarWebApiDeviceFallbackPermission,
    wake_on_output_selected: &'a ScalarWebApiDeviceWakeFn<'a>,
    wake_on_activity: &'a ScalarWebApiDeviceWakeFn<'a>,
}

struct DaemonHooks<'a> {
    /// HDMI/DisplayPort volume control is port-specific and no-ops for other transports.
    hdmi_displayport_volume_control: HdmiDisplayPortVolumeControlHooks<'a>,
    /// ScalarWebAPI is device-specific: these hooks wake the configured external device
    /// attached to the selected Mac output, regardless of whether that output needs port volume control.
    scalar_webapi_device: ScalarWebApiDeviceHooks<'a>,
}

fn daemon_hooks(
    scalar_webapi_device_fallback: ScalarWebApiDeviceFallbackPermission,
) -> DaemonHooks<'static> {
    DaemonHooks {
        hdmi_displayport_volume_control: HdmiDisplayPortVolumeControlHooks {
            ensure: &ensure_hdmi_displayport_volume_control_for_target,
            recover: &recover_hdmi_displayport_volume_control_for_target,
        },
        scalar_webapi_device: ScalarWebApiDeviceHooks {
            fallback: scalar_webapi_device_fallback,
            wake_on_output_selected: &scalar_webapi_device_wake_on_output_selected,
            wake_on_activity: &crate::scalar_webapi_device::wake_on_activity,
        },
    }
}

fn scalar_webapi_device_wake_on_output_selected(
    config: &Config,
    devices: &[OutputDevice],
    active_uid: &str,
    _activity_event: Option<&str>,
) -> Result<Option<ScalarWebApiDeviceWakeResult>, RustyJackError> {
    crate::scalar_webapi_device::wake_on_output_selected(config, devices, active_uid)
}

fn daemon_tick_with_hooks(
    hal: &dyn AudioHal,
    config: &Config,
    reason: DaemonTickReason,
    hooks: &DaemonHooks<'_>,
    activity_event: Option<&str>,
) -> Result<(DaemonTickResult, DeviceList), RustyJackError> {
    let list = hal.list_outputs()?;
    if !config.auto_switch {
        return Ok((DaemonTickResult::AutoSwitchDisabled, list));
    }

    let physical = select_physical_routing_target(config, &list.devices)
        .map_err(|err| RustyJackError::Config(err.to_string()))?;
    let target = select_effective_routing_target(config, &list.devices)
        .map_err(|err| RustyJackError::Config(err.to_string()))?;
    let preferred_uid = preferred_uid(config, &list.devices);
    let default_uid = hal.default_output_uid()?;
    let current_uid = current_routed_output_uid(&list, default_uid.as_deref());
    let hdmi_uid = passthrough_physical_uid(config, &list.devices).unwrap_or(&physical.uid);

    if current_uid.as_deref() == Some(target.uid.as_str()) {
        if matches!(
            reason,
            DaemonTickReason::UserActivity | DaemonTickReason::KeepAwake
        ) {
            if let Some(fallback) = scalar_webapi_device_activity_fallback_target(
                config,
                &list.devices,
                &physical.uid,
                hooks.scalar_webapi_device.fallback,
                hooks.scalar_webapi_device.wake_on_activity,
                activity_event,
            ) {
                let result = switch_daemon_target(
                    hal,
                    config,
                    &list,
                    &fallback,
                    &fallback.uid,
                    preferred_uid.as_deref(),
                    hooks.hdmi_displayport_volume_control.ensure,
                )?;
                return Ok((DaemonTickResult::Switched(result), list));
            }
        } else if matches!(
            reason,
            DaemonTickReason::Startup | DaemonTickReason::StartupRetry
        ) {
            let checked_target = scalar_webapi_device_checked_target_or_fallback(
                config,
                &list.devices,
                target.clone(),
                reason,
                hooks.scalar_webapi_device.fallback,
                hooks.scalar_webapi_device.wake_on_output_selected,
            );
            if checked_target.uid != target.uid {
                let result = switch_daemon_target(
                    hal,
                    config,
                    &list,
                    &checked_target,
                    hdmi_uid,
                    preferred_uid.as_deref(),
                    hooks.hdmi_displayport_volume_control.ensure,
                )?;
                return Ok((DaemonTickResult::Switched(result), list));
            }
        }
        if let Some(result) =
            recover_hdmi_displayport_volume_control_for_daemon_target(RecoverHdmiVolumeContext {
                hal,
                config,
                list: &list,
                target: &target,
                hdmi_uid,
                preferred_uid: preferred_uid.as_deref(),
                reason,
                volume_control_hooks: &hooks.hdmi_displayport_volume_control,
            })?
        {
            return Ok((DaemonTickResult::Switched(result), list));
        }
        ensure_startup_volume(hal, config, reason, &target, &physical, &preferred_uid)?;
        enforce_scalar_webapi_speaker_input_for_daemon(config, &list.devices, &target.uid, reason);
        let result = no_change_result(&target);
        return Ok((DaemonTickResult::NoChange(result), list));
    }

    let target = if matches!(
        reason,
        DaemonTickReason::Startup | DaemonTickReason::StartupRetry | DaemonTickReason::Scheduled
    ) {
        scalar_webapi_device_checked_target_or_fallback(
            config,
            &list.devices,
            target,
            reason,
            hooks.scalar_webapi_device.fallback,
            hooks.scalar_webapi_device.wake_on_output_selected,
        )
    } else {
        target
    };

    if current_uid.as_deref() == Some(target.uid.as_str()) {
        if let Some(result) =
            recover_hdmi_displayport_volume_control_for_daemon_target(RecoverHdmiVolumeContext {
                hal,
                config,
                list: &list,
                target: &target,
                hdmi_uid,
                preferred_uid: preferred_uid.as_deref(),
                reason,
                volume_control_hooks: &hooks.hdmi_displayport_volume_control,
            })?
        {
            return Ok((DaemonTickResult::Switched(result), list));
        }
        ensure_startup_volume(hal, config, reason, &target, &physical, &preferred_uid)?;
        enforce_scalar_webapi_speaker_input_for_daemon(config, &list.devices, &target.uid, reason);
        let result = no_change_result(&target);
        return Ok((DaemonTickResult::NoChange(result), list));
    }

    let result = switch_daemon_target(
        hal,
        config,
        &list,
        &target,
        hdmi_uid,
        preferred_uid.as_deref(),
        hooks.hdmi_displayport_volume_control.ensure,
    )?;

    Ok((DaemonTickResult::Switched(result), list))
}

fn no_change_result(target: &RoutingTarget) -> ApplyResult {
    ApplyResult::NoChange {
        uid: target.uid.clone(),
        device_name: target.name.clone(),
        reason: "active output already on target".into(),
    }
}

fn enforce_scalar_webapi_speaker_input_for_daemon(
    config: &Config,
    devices: &[crate::output_device::OutputDevice],
    active_uid: &str,
    reason: DaemonTickReason,
) {
    if !matches!(
        reason,
        DaemonTickReason::Scheduled
            | DaemonTickReason::Startup
            | DaemonTickReason::StartupRetry
            | DaemonTickReason::UserActivity
            | DaemonTickReason::KeepAwake
    ) {
        return;
    }
    let trigger = match reason {
        DaemonTickReason::Scheduled => "scheduled",
        DaemonTickReason::Startup | DaemonTickReason::StartupRetry => "startup",
        DaemonTickReason::UserActivity => "keyboard",
        DaemonTickReason::KeepAwake => "mouse",
    };
    crate::scalar_webapi_device::warn_on_speaker_input_enforcement(
        config, devices, active_uid, trigger,
    );
}

fn current_routed_output_uid(list: &DeviceList, default_uid: Option<&str>) -> Option<String> {
    list.devices
        .iter()
        .find(|device| device.is_active)
        .map(|device| device.uid.clone())
        .or_else(|| default_uid.map(str::to_string))
}

fn ensure_startup_volume(
    hal: &dyn AudioHal,
    config: &Config,
    reason: DaemonTickReason,
    target: &RoutingTarget,
    physical: &RoutingTarget,
    preferred_uid: &Option<String>,
) -> Result<(), RustyJackError> {
    if reason != DaemonTickReason::Startup {
        return Ok(());
    }
    if let Some(volume) = volume_for_effective_target(config, target, physical, preferred_uid) {
        let result = hal.set_output_volume(&target.uid, volume)?;
        if !result.verified {
            if let Some(actual) = result.actual {
                tracing::warn!(
                    target: "daemon",
                    "[route] startup volume target={}% read_back={}% attempts={}",
                    result.target,
                    actual,
                    result.attempts
                );
            } else {
                tracing::warn!(
                    target: "daemon",
                    "[route] could not verify startup volume target={}% attempts={}",
                    result.target,
                    result.attempts
                );
            }
        }
    }
    Ok(())
}

fn switch_daemon_target(
    hal: &dyn AudioHal,
    config: &Config,
    list: &DeviceList,
    target: &RoutingTarget,
    hdmi_uid: &str,
    preferred_uid: Option<&str>,
    ensure_volume_control: &HdmiDisplayPortVolumeControlEnsureFn<'_>,
) -> Result<ApplyResult, RustyJackError> {
    let volume_control = ensure_volume_control(&list.devices, hdmi_uid)?;
    for line in format_ensure_messages(volume_control) {
        log_volume_control_line(&line);
    }

    remember_active_non_preferred(hal, &list.devices, preferred_uid, hdmi_uid)?;
    let preferred_uid = preferred_uid.map(str::to_string);
    let physical = RoutingTarget {
        uid: hdmi_uid.to_string(),
        name: target.name.clone(),
        source: target.source.clone(),
    };
    let volume = volume_for_effective_target(config, target, &physical, &preferred_uid);

    let result = switch_output(
        hal,
        target,
        &SwitchOptions {
            also_set_system_output: config.also_set_system_output,
            volume,
        },
    )?;

    if matches!(result, ApplyResult::Switched { .. }) {
        sleep_switch_delay(config);
    }

    Ok(result)
}

fn ensure_hdmi_displayport_volume_control_for_daemon_target(
    devices: &[OutputDevice],
    target_uid: &str,
    reason: DaemonTickReason,
    ensure_volume_control: &HdmiDisplayPortVolumeControlEnsureFn<'_>,
) -> Result<(), RustyJackError> {
    let volume_control = ensure_volume_control(devices, target_uid)?;
    let should_log = matches!(
        volume_control.action,
        HdmiDisplayPortVolumeControlEnsureAction::EqMacLaunched
            | HdmiDisplayPortVolumeControlEnsureAction::EqMacRestarted
            | HdmiDisplayPortVolumeControlEnsureAction::EqMacRestartSuppressed
    ) || (reason == DaemonTickReason::Startup
        && matches!(
            volume_control.action,
            HdmiDisplayPortVolumeControlEnsureAction::NativeDriverRecommended
        ));
    if should_log {
        for line in format_ensure_messages(volume_control) {
            log_volume_control_line(&line);
        }
    }
    Ok(())
}

struct RecoverHdmiVolumeContext<'a> {
    hal: &'a dyn AudioHal,
    config: &'a Config,
    list: &'a DeviceList,
    target: &'a RoutingTarget,
    hdmi_uid: &'a str,
    preferred_uid: Option<&'a str>,
    reason: DaemonTickReason,
    volume_control_hooks: &'a HdmiDisplayPortVolumeControlHooks<'a>,
}

fn recover_hdmi_displayport_volume_control_for_daemon_target(
    ctx: RecoverHdmiVolumeContext<'_>,
) -> Result<Option<ApplyResult>, RustyJackError> {
    let should_recover = matches!(ctx.reason, DaemonTickReason::Startup);
    if !should_recover {
        ensure_hdmi_displayport_volume_control_for_daemon_target(
            &ctx.list.devices,
            ctx.hdmi_uid,
            ctx.reason,
            ctx.volume_control_hooks.ensure,
        )?;
        return Ok(None);
    }

    let volume_control = (ctx.volume_control_hooks.recover)(&ctx.list.devices, ctx.hdmi_uid)?;
    let recovered = matches!(
        volume_control.action,
        HdmiDisplayPortVolumeControlEnsureAction::EqMacRestarted
    );
    let should_log = recovered
        || volume_control.action
            == HdmiDisplayPortVolumeControlEnsureAction::EqMacRestartSuppressed
        || (ctx.reason == DaemonTickReason::Startup
            && matches!(
                volume_control.action,
                HdmiDisplayPortVolumeControlEnsureAction::NativeDriverRecommended
            ));
    if should_log {
        for line in format_ensure_messages(volume_control) {
            log_volume_control_line(&line);
        }
    }

    if recovered {
        let result = switch_daemon_target(
            ctx.hal,
            ctx.config,
            ctx.list,
            ctx.target,
            ctx.hdmi_uid,
            ctx.preferred_uid,
            ctx.volume_control_hooks.ensure,
        )?;
        let physical = RoutingTarget {
            uid: ctx.hdmi_uid.to_string(),
            name: ctx.target.name.clone(),
            source: ctx.target.source.clone(),
        };
        let preferred_uid = ctx.preferred_uid.map(str::to_string);
        ensure_startup_volume(
            ctx.hal,
            ctx.config,
            ctx.reason,
            ctx.target,
            &physical,
            &preferred_uid,
        )?;
        return Ok(Some(result));
    }

    Ok(None)
}

fn scalar_webapi_device_checked_target_or_fallback(
    config: &Config,
    devices: &[crate::output_device::OutputDevice],
    target: RoutingTarget,
    reason: DaemonTickReason,
    scalar_webapi_device_fallback: ScalarWebApiDeviceFallbackPermission,
    wake_on_output_selected: &ScalarWebApiDeviceWakeFn<'_>,
) -> RoutingTarget {
    match wake_on_output_selected(config, devices, &target.uid, None) {
        Ok(Some(result)) => tracing::info!(
            target: "daemon",
            "[scalar] {}",
            crate::scalar_webapi_device::format_wake_message(&result)
        ),
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(target: "daemon", "[scalar] {}", err.detail_message());
            if allow_scalar_webapi_device_fallback(reason, scalar_webapi_device_fallback) {
                if let Some(fallback) = fallback_excluding(config, devices, &target.uid) {
                    tracing::warn!(
                        target: "daemon",
                        "[scalar] using fallback output name={} uid={} because selected ScalarWebAPI device is unreachable",
                        fallback.name,
                        fallback.uid
                    );
                    return fallback;
                }
            }
        }
    }
    target
}

fn allow_scalar_webapi_device_fallback(
    reason: DaemonTickReason,
    scalar_webapi_device_fallback: ScalarWebApiDeviceFallbackPermission,
) -> bool {
    scalar_webapi_device_fallback == ScalarWebApiDeviceFallbackPermission::Allowed
        && matches!(
            reason,
            DaemonTickReason::Scheduled | DaemonTickReason::UserActivity
        )
}

fn scalar_webapi_device_activity_fallback_target(
    config: &Config,
    devices: &[crate::output_device::OutputDevice],
    target_uid: &str,
    scalar_webapi_device_fallback: ScalarWebApiDeviceFallbackPermission,
    wake_on_activity: &ScalarWebApiDeviceWakeFn<'_>,
    activity_event: Option<&str>,
) -> Option<RoutingTarget> {
    match wake_on_activity(config, devices, target_uid, activity_event) {
        Ok(Some(result)) => {
            tracing::info!(
                target: "daemon",
                "[scalar] {}",
                crate::scalar_webapi_device::format_wake_message(&result)
            );
            None
        }
        Ok(None) => None,
        Err(err) => {
            tracing::warn!(target: "daemon", "[scalar] {}", err.detail_message());
            if allow_scalar_webapi_device_fallback(
                DaemonTickReason::UserActivity,
                scalar_webapi_device_fallback,
            ) {
                fallback_excluding(config, devices, target_uid)
            } else {
                None
            }
        }
    }
}

fn fallback_excluding(
    config: &Config,
    devices: &[crate::output_device::OutputDevice],
    excluded_uid: &str,
) -> Option<RoutingTarget> {
    select_fallback_target(config, devices).filter(|target| target.uid != excluded_uid)
}

fn log_volume_control_line(line: &str) {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("warning:") {
        tracing::warn!(target: "daemon", "[eqmac] {}", rest.trim());
    } else {
        tracing::info!(target: "daemon", "[eqmac] {trimmed}");
    }
}

/// Run the daemon forever, reloading config before each scheduled poll.
pub fn run_forever(
    hal: &dyn AudioHal,
    config_path: &Path,
    activity: &dyn ActivityMonitor,
) -> Result<(), RustyJackError> {
    let mut config = load_config(config_path)?;
    let mut state = DaemonState::new();
    let mut passthrough = PassthroughController::default();
    #[cfg(target_os = "macos")]
    let listener = CoreAudioListener::new().ok();
    seed_activity_state(activity, &mut state, &config);
    seed_network_state(&mut state);
    run_tick_logged(
        hal,
        &config,
        DaemonTickReason::Startup,
        ScalarWebApiDeviceFallbackPermission::Suppressed,
        None,
    );
    sync_passthrough_logged(hal, &mut passthrough, &config);
    let startup_grace_started = Instant::now();

    loop {
        let poll_interval = Duration::from_millis(config.poll_interval_ms);
        let activity_interval = Duration::from_millis(config.activity_poll_interval_ms);
        let started = Instant::now();

        while started.elapsed() < poll_interval {
            let remaining = poll_interval.saturating_sub(started.elapsed());
            #[cfg(target_os = "macos")]
            {
                if let Some(listener) = &listener {
                    if let Ok(event) = listener
                        .receiver()
                        .recv_timeout(activity_interval.min(remaining))
                    {
                        // Best-effort: run an extra tick and then continue waiting for the scheduled poll.
                        if matches!(
                            event,
                            CoreAudioEvent::DevicesChanged | CoreAudioEvent::DefaultOutputChanged
                        ) {
                            match load_config(config_path) {
                                Ok(updated) => config = updated,
                                Err(err) => {
                                    tracing::warn!(target: "daemon", "[config] could not reload config: {err}")
                                }
                            }
                            let network_change = observe_current_network_access(&mut state);
                            if network_change == NetworkAccessChange::Changed {
                                crate::scalar_webapi_device::reset_wake_debounce();
                            }
                            run_tick_logged(
                                hal,
                                &config,
                                DaemonTickReason::Scheduled,
                                scalar_webapi_device_fallback_permission(network_change),
                                None,
                            );
                            sync_passthrough_logged(hal, &mut passthrough, &config);
                            continue;
                        }
                    }
                } else {
                    thread::sleep(activity_interval.min(remaining));
                }
            }
            #[cfg(not(target_os = "macos"))]
            thread::sleep(activity_interval.min(remaining));

            let idle_threshold = Duration::from_millis(config.activity_idle_threshold_ms);
            let confirm_duration = Duration::from_millis(config.activity_active_confirm_ms);
            let activity_event = activity.last_activity_event();
            match activity.idle_duration() {
                Ok(idle_duration) => {
                    let observation =
                        state.observe_activity(idle_duration, idle_threshold, confirm_duration);
                    if let Err(err) = crate::activity::record_activity_poll(
                        idle_duration,
                        idle_threshold,
                        &config,
                        observation.became_active,
                        activity_event.as_deref(),
                    ) {
                        tracing::warn!(
                            target: "daemon",
                            "[activity] could not persist activity snapshot: {err}"
                        );
                    }
                    if observation.became_active {
                        match load_config(config_path) {
                            Ok(updated) => config = updated,
                            Err(err) => {
                                tracing::warn!(target: "daemon", "[config] could not reload config: {err}")
                            }
                        }
                        crate::privacy_permissions::log_privacy_permissions_on_wake_for_daemon(
                            &config,
                            "idle→active wake",
                        );
                    }
                    if should_attempt_scalar_wake(&observation) {
                        let network_change = if observation.became_active {
                            let network_change = observe_current_network_access(&mut state);
                            if network_change == NetworkAccessChange::Changed {
                                crate::scalar_webapi_device::reset_wake_debounce();
                            }
                            network_change
                        } else {
                            NetworkAccessChange::Unchanged
                        };
                        if crate::scalar_webapi_device::wake_attempt_allowed(&config) {
                            let tick_reason = if observation.became_active {
                                DaemonTickReason::UserActivity
                            } else {
                                DaemonTickReason::KeepAwake
                            };
                            let scalar_webapi_device_fallback = if observation.became_active {
                                scalar_webapi_device_fallback_permission(network_change)
                            } else {
                                ScalarWebApiDeviceFallbackPermission::Suppressed
                            };
                            run_tick_logged(
                                hal,
                                &config,
                                tick_reason,
                                scalar_webapi_device_fallback,
                                if observation.became_active {
                                    activity_event.as_deref()
                                } else {
                                    None
                                },
                            );
                            sync_passthrough_logged(hal, &mut passthrough, &config);
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(target: "daemon", "[activity] could not read user activity state: {err}")
                }
            }
        }

        match load_config(config_path) {
            Ok(updated) => config = updated,
            Err(err) => tracing::warn!(target: "daemon", "[config] could not reload config: {err}"),
        }
        let network_change = observe_current_network_access(&mut state);
        if network_change == NetworkAccessChange::Changed {
            crate::scalar_webapi_device::reset_wake_debounce();
        }
        let reason = if startup_grace_started.elapsed()
            < scalar_webapi_device_startup_fallback_grace(&config)
        {
            DaemonTickReason::StartupRetry
        } else {
            DaemonTickReason::Scheduled
        };
        let scalar_webapi_device_fallback = if reason == DaemonTickReason::Scheduled {
            scalar_webapi_device_fallback_permission(network_change)
        } else {
            ScalarWebApiDeviceFallbackPermission::Suppressed
        };
        run_tick_logged(hal, &config, reason, scalar_webapi_device_fallback, None);
        sync_passthrough_logged(hal, &mut passthrough, &config);
    }
}

fn sync_passthrough_logged(
    hal: &dyn AudioHal,
    passthrough: &mut PassthroughController,
    config: &Config,
) {
    if let Err(err) = passthrough.sync(hal, config) {
        tracing::warn!(target: "daemon", "[passthrough] sync failed: {err}");
    }
}

fn run_tick_logged(
    hal: &dyn AudioHal,
    config: &Config,
    reason: DaemonTickReason,
    scalar_webapi_device_fallback: ScalarWebApiDeviceFallbackPermission,
    activity_event: Option<&str>,
) {
    let hooks = daemon_hooks(scalar_webapi_device_fallback);
    match daemon_tick_with_hooks(hal, config, reason, &hooks, activity_event) {
        Ok((DaemonTickResult::Switched(result), list)) => {
            print_daemon_switch(&result, &list);
        }
        Ok((DaemonTickResult::NoChange(_), _)) => {}
        Ok((DaemonTickResult::AutoSwitchDisabled, _)) => {}
        Err(err) => {
            tracing::warn!(target: "daemon", "[daemon] tick failed: {err}");
        }
    }
}

fn print_daemon_switch(result: &ApplyResult, list: &DeviceList) {
    if let ApplyResult::Switched {
        to_uid,
        device_name,
        ..
    } = result
    {
        let from = crate::apply::label_for_uid(
            list,
            match result {
                ApplyResult::Switched { from_uid, .. } => from_uid.as_deref().unwrap_or("(none)"),
                ApplyResult::NoChange { .. } => "(none)",
            },
        );
        tracing::info!(
            target: "daemon",
            "[route] switched default output from={from} to={device_name} uid={to_uid}"
        );
    }
}

fn seed_activity_state(activity: &dyn ActivityMonitor, state: &mut DaemonState, config: &Config) {
    if let Ok(idle_duration) = activity.idle_duration() {
        let threshold = Duration::from_millis(config.activity_idle_threshold_ms);
        let confirm_duration = Duration::from_millis(config.activity_active_confirm_ms);
        let activity_event = activity.last_activity_event();
        let observation = state.observe_activity(idle_duration, threshold, confirm_duration);
        if let Err(err) = crate::activity::record_activity_poll(
            idle_duration,
            threshold,
            config,
            observation.became_active,
            activity_event.as_deref(),
        ) {
            tracing::warn!(
                target: "daemon",
                "[activity] could not persist initial activity snapshot: {err}"
            );
        }
    }
}

fn seed_network_state(state: &mut DaemonState) {
    let _ = state.observe_network_access(current_network_access_snapshot().ok().flatten());
}

fn observe_current_network_access(state: &mut DaemonState) -> NetworkAccessChange {
    state.observe_network_access(current_network_access_snapshot().ok().flatten())
}

/// Wake on confirmed idle→active transitions and keep trying while activity is confirmed.
#[must_use]
fn should_attempt_scalar_wake(observation: &ActivityObservation) -> bool {
    observation.became_active || observation.is_confirmed_active
}

fn scalar_webapi_device_fallback_permission(
    change: NetworkAccessChange,
) -> ScalarWebApiDeviceFallbackPermission {
    match change {
        NetworkAccessChange::Changed => ScalarWebApiDeviceFallbackPermission::Allowed,
        NetworkAccessChange::Unchanged => ScalarWebApiDeviceFallbackPermission::Suppressed,
    }
}

fn sleep_switch_delay(config: &Config) {
    let delay = Duration::from_millis(config.switch_delay_ms);
    if !delay.is_zero() {
        thread::sleep(delay);
    }
}

fn scalar_webapi_device_wake_cooldown(config: &Config) -> Duration {
    config
        .scalar_webapi_device
        .as_ref()
        .map(|api| Duration::from_millis(api.wake_debounce_ms))
        .unwrap_or(Duration::ZERO)
}

fn scalar_webapi_device_startup_fallback_grace(config: &Config) -> Duration {
    let cooldown = scalar_webapi_device_wake_cooldown(config);
    if cooldown > MIN_SCALAR_WEBAPI_DEVICE_STARTUP_FALLBACK_GRACE {
        cooldown
    } else {
        MIN_SCALAR_WEBAPI_DEVICE_STARTUP_FALLBACK_GRACE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, DeviceSelectorConfig, ScalarWebApiDeviceConfig};
    use crate::coreaudio::mock::MockHal;
    use crate::output_device::OutputDevice;
    use crate::transport::TransportKind;
    use std::sync::Mutex;

    fn hdmi_device(uid: &str, monitor: &str) -> OutputDevice {
        OutputDevice {
            id: 1,
            uid: uid.into(),
            name: monitor.into(),
            transport: TransportKind::Hdmi,
            is_alive: true,
            is_default: false,
            is_active: false,
        }
    }

    fn builtin_speakers(uid: &str) -> OutputDevice {
        OutputDevice {
            id: 2,
            uid: uid.into(),
            name: "Mac mini Speakers".into(),
            transport: TransportKind::BuiltIn,
            is_alive: true,
            is_default: false,
            is_active: false,
        }
    }

    fn test_config(uid: &str) -> Config {
        Config {
            version: 1,
            auto_switch: true,
            poll_interval_ms: 3_000,
            switch_delay_ms: 0,
            activity_idle_threshold_ms: 60_000,
            activity_poll_interval_ms: 1_000,
            activity_monitor: "idle".into(),
            preferred_device: DeviceSelectorConfig {
                name: None,
                uid: Some(uid.into()),
            },
            preferred_device_uid: None,
            fallback_uids: vec![],
            also_set_system_output: true,
            volume: None,
            scalar_webapi_device: None,
            ..Default::default()
        }
    }

    fn no_op_hdmi_displayport_volume_control(
        _devices: &[OutputDevice],
        _target_uid: &str,
    ) -> Result<HdmiDisplayPortVolumeControlEnsureResult, RustyJackError> {
        Ok(HdmiDisplayPortVolumeControlEnsureResult {
            action: HdmiDisplayPortVolumeControlEnsureAction::NotNeeded,
        })
    }

    fn no_op_hdmi_displayport_volume_control_recovery(
        _devices: &[OutputDevice],
        _target_uid: &str,
    ) -> Result<HdmiDisplayPortVolumeControlEnsureResult, RustyJackError> {
        Ok(HdmiDisplayPortVolumeControlEnsureResult {
            action: HdmiDisplayPortVolumeControlEnsureAction::NotNeeded,
        })
    }

    fn daemon_tick_no_hdmi_displayport_volume_control(
        hal: &dyn AudioHal,
        config: &Config,
        reason: DaemonTickReason,
    ) -> Result<(DaemonTickResult, DeviceList), RustyJackError> {
        let hooks = no_op_daemon_hooks(ScalarWebApiDeviceFallbackPermission::Allowed);
        daemon_tick_with_hooks(hal, config, reason, &hooks, None)
    }

    fn no_op_hdmi_displayport_volume_control_hooks() -> HdmiDisplayPortVolumeControlHooks<'static> {
        HdmiDisplayPortVolumeControlHooks {
            ensure: &no_op_hdmi_displayport_volume_control,
            recover: &no_op_hdmi_displayport_volume_control_recovery,
        }
    }

    fn no_op_scalar_webapi_device_wake(
        _config: &Config,
        _devices: &[OutputDevice],
        _uid: &str,
        _activity_event: Option<&str>,
    ) -> Result<Option<ScalarWebApiDeviceWakeResult>, RustyJackError> {
        Ok(None)
    }

    fn no_op_daemon_hooks(fallback: ScalarWebApiDeviceFallbackPermission) -> DaemonHooks<'static> {
        DaemonHooks {
            hdmi_displayport_volume_control: no_op_hdmi_displayport_volume_control_hooks(),
            scalar_webapi_device: ScalarWebApiDeviceHooks {
                fallback,
                wake_on_output_selected: &no_op_scalar_webapi_device_wake,
                wake_on_activity: &no_op_scalar_webapi_device_wake,
            },
        }
    }

    fn test_hooks<'a>(
        fallback: ScalarWebApiDeviceFallbackPermission,
        wake_on_output_selected: &'a ScalarWebApiDeviceWakeFn<'a>,
        wake_on_activity: &'a ScalarWebApiDeviceWakeFn<'a>,
    ) -> DaemonHooks<'a> {
        DaemonHooks {
            hdmi_displayport_volume_control: no_op_hdmi_displayport_volume_control_hooks(),
            scalar_webapi_device: ScalarWebApiDeviceHooks {
                fallback,
                wake_on_output_selected,
                wake_on_activity,
            },
        }
    }

    fn daemon_hooks_with_hdmi_displayport_volume_control<'a>(
        ensure: &'a HdmiDisplayPortVolumeControlEnsureFn<'a>,
        recover: &'a HdmiDisplayPortVolumeControlRecoverFn<'a>,
    ) -> DaemonHooks<'a> {
        DaemonHooks {
            hdmi_displayport_volume_control: HdmiDisplayPortVolumeControlHooks { ensure, recover },
            scalar_webapi_device: ScalarWebApiDeviceHooks {
                fallback: ScalarWebApiDeviceFallbackPermission::Allowed,
                wake_on_output_selected: &no_op_scalar_webapi_device_wake,
                wake_on_activity: &no_op_scalar_webapi_device_wake,
            },
        }
    }

    fn scalar_webapi_device_config(uid: &str) -> Config {
        let mut config = test_config(uid);
        config.scalar_webapi_device = Some(ScalarWebApiDeviceConfig {
            enabled: true,
            model: "ScalarWebAPI device".into(),
            host: Some("scalarwebapi-device.local".into()),
            port: 10000,
            path: protocol_path(),
            mac_output: DeviceSelectorConfig {
                name: None,
                uid: Some(uid.into()),
            },
            triggers: vec!["output_selected".into(), "keyboard".into(), "mouse".into()],
            wake_debounce_ms: 5_000,
            request_timeout_ms: 3_000,
            require_quick_start: true,
            speaker_input: None,
        });
        config
    }

    fn fake_scalar_webapi_device_wake_result() -> ScalarWebApiDeviceWakeResult {
        ScalarWebApiDeviceWakeResult {
            endpoint: format!(
                "http://scalarwebapi-device.local:54480/{}/system",
                protocol_path()
            ),
            status_code: 200,
            previous_status: Some("standby".into()),
            trigger: crate::scalar_webapi_device::OUTPUT_SELECTED_TRIGGER.into(),
            activity_event: None,
        }
    }

    fn protocol_path() -> String {
        ["so", "ny"].concat()
    }

    #[test]
    fn test_daemon_tick_switches_when_needed() {
        let hal = MockHal::new(vec![
            hdmi_device("builtin", "Built-in"),
            hdmi_device("hdmi-1", "DELL U3219Q"),
        ])
        .with_default("builtin");

        let (result, _list) = daemon_tick_no_hdmi_displayport_volume_control(
            &hal,
            &test_config("hdmi-1"),
            DaemonTickReason::Scheduled,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::Switched(_)));
        assert_eq!(hal.default_output_uid().unwrap().as_deref(), Some("hdmi-1"));
    }

    #[test]
    fn test_daemon_tick_no_change_does_not_switch() {
        let hal = MockHal::new(vec![hdmi_device("hdmi-1", "DELL U3219Q")]).with_default("hdmi-1");

        let (result, _list) = daemon_tick_no_hdmi_displayport_volume_control(
            &hal,
            &test_config("hdmi-1"),
            DaemonTickReason::Scheduled,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::NoChange(_)));
        assert!(hal.set_calls().is_empty());
    }

    #[test]
    fn test_daemon_startup_preserves_current_preferred_output() {
        let hal = MockHal::new(vec![
            hdmi_device("hdmi-1", "DELL U3219Q"),
            builtin_speakers("BuiltInSpeakerDevice"),
        ])
        .with_default("hdmi-1");

        let (result, _list) = daemon_tick_no_hdmi_displayport_volume_control(
            &hal,
            &test_config("hdmi-1"),
            DaemonTickReason::Startup,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::NoChange(_)));
        assert!(hal.set_calls().is_empty());
    }

    #[test]
    fn test_daemon_tick_no_change_when_virtual_default_routes_to_target() {
        let mut hdmi = hdmi_device("hdmi-1", "DELL U3219Q");
        hdmi.is_active = true;
        let hal = MockHal::new(vec![hdmi]).with_default("EQMOutputCapture");

        let (result, _list) = daemon_tick_no_hdmi_displayport_volume_control(
            &hal,
            &test_config("hdmi-1"),
            DaemonTickReason::Scheduled,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::NoChange(_)));
        assert!(hal.set_calls().is_empty());
    }

    #[test]
    fn test_daemon_startup_no_change_wakes_selected_scalar_webapi_device_output() {
        let hal = MockHal::new(vec![builtin_speakers("BuiltInHeadphoneOutputDevice")])
            .with_default("BuiltInHeadphoneOutputDevice");
        let config = scalar_webapi_device_config("BuiltInHeadphoneOutputDevice");
        let wake_calls = Mutex::new(Vec::<String>::new());
        let wake_on_output_selected =
            |_: &Config, _: &[OutputDevice], uid: &str, _: Option<&str>| {
                wake_calls.lock().unwrap().push(uid.to_string());
                Ok(Some(fake_scalar_webapi_device_wake_result()))
            };
        let wake_on_activity = |_: &Config, _: &[OutputDevice], _: &str, _: Option<&str>| Ok(None);

        let (result, _list) = daemon_tick_with_hooks(
            &hal,
            &config,
            DaemonTickReason::Startup,
            &test_hooks(
                ScalarWebApiDeviceFallbackPermission::Suppressed,
                &wake_on_output_selected,
                &wake_on_activity,
            ),
            None,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::NoChange(_)));
        assert_eq!(
            wake_calls.lock().unwrap().as_slice(),
            ["BuiltInHeadphoneOutputDevice"]
        );
        assert!(hal.set_calls().is_empty());
    }

    #[test]
    fn test_daemon_startup_no_change_keeps_selected_scalar_webapi_device_when_wake_fails() {
        let hal = MockHal::new(vec![
            builtin_speakers("BuiltInHeadphoneOutputDevice"),
            builtin_speakers("BuiltInSpeakerDevice"),
        ])
        .with_default("BuiltInHeadphoneOutputDevice");
        let mut config = scalar_webapi_device_config("BuiltInHeadphoneOutputDevice");
        config.fallback_uids = vec!["BuiltInSpeakerDevice".into()];
        let wake_on_output_selected = |_: &Config, _: &[OutputDevice], _: &str, _: Option<&str>| {
            Err(RustyJackError::Speaker("speaker unreachable".into()))
        };
        let wake_on_activity = |_: &Config, _: &[OutputDevice], _: &str, _: Option<&str>| Ok(None);

        let (result, _list) = daemon_tick_with_hooks(
            &hal,
            &config,
            DaemonTickReason::Startup,
            &test_hooks(
                ScalarWebApiDeviceFallbackPermission::Suppressed,
                &wake_on_output_selected,
                &wake_on_activity,
            ),
            None,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::NoChange(_)));
        assert!(hal.set_calls().is_empty());
        assert_eq!(
            hal.default_output_uid().unwrap().as_deref(),
            Some("BuiltInHeadphoneOutputDevice")
        );
    }

    #[test]
    fn test_daemon_startup_retry_no_change_keeps_selected_scalar_webapi_device_when_wake_fails() {
        let hal = MockHal::new(vec![
            builtin_speakers("BuiltInHeadphoneOutputDevice"),
            builtin_speakers("BuiltInSpeakerDevice"),
        ])
        .with_default("BuiltInHeadphoneOutputDevice");
        let mut config = scalar_webapi_device_config("BuiltInHeadphoneOutputDevice");
        config.fallback_uids = vec!["BuiltInSpeakerDevice".into()];
        let wake_on_output_selected = |_: &Config, _: &[OutputDevice], _: &str, _: Option<&str>| {
            Err(RustyJackError::Speaker("speaker unreachable".into()))
        };
        let wake_on_activity = |_: &Config, _: &[OutputDevice], _: &str, _: Option<&str>| Ok(None);

        let (result, _list) = daemon_tick_with_hooks(
            &hal,
            &config,
            DaemonTickReason::StartupRetry,
            &test_hooks(
                ScalarWebApiDeviceFallbackPermission::Suppressed,
                &wake_on_output_selected,
                &wake_on_activity,
            ),
            None,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::NoChange(_)));
        assert!(hal.set_calls().is_empty());
        assert_eq!(
            hal.default_output_uid().unwrap().as_deref(),
            Some("BuiltInHeadphoneOutputDevice")
        );
    }

    #[test]
    fn test_daemon_startup_switches_to_scalar_webapi_device_instead_of_fallback_when_wake_fails() {
        let hal = MockHal::new(vec![
            builtin_speakers("BuiltInHeadphoneOutputDevice"),
            builtin_speakers("BuiltInSpeakerDevice"),
        ])
        .with_default("BuiltInSpeakerDevice");
        let mut config = scalar_webapi_device_config("BuiltInHeadphoneOutputDevice");
        config.fallback_uids = vec!["BuiltInSpeakerDevice".into()];
        let wake_on_output_selected = |_: &Config, _: &[OutputDevice], _: &str, _: Option<&str>| {
            Err(RustyJackError::Speaker("speaker unreachable".into()))
        };
        let wake_on_activity = |_: &Config, _: &[OutputDevice], _: &str, _: Option<&str>| Ok(None);

        let (result, _list) = daemon_tick_with_hooks(
            &hal,
            &config,
            DaemonTickReason::Startup,
            &test_hooks(
                ScalarWebApiDeviceFallbackPermission::Suppressed,
                &wake_on_output_selected,
                &wake_on_activity,
            ),
            None,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::Switched(_)));
        assert_eq!(
            hal.default_output_uid().unwrap().as_deref(),
            Some("BuiltInHeadphoneOutputDevice")
        );
    }

    #[test]
    fn test_daemon_scheduled_no_change_skips_scalar_wake_without_fallback() {
        let hal = MockHal::new(vec![
            builtin_speakers("BuiltInHeadphoneOutputDevice"),
            builtin_speakers("BuiltInSpeakerDevice"),
        ])
        .with_default("BuiltInHeadphoneOutputDevice");
        let mut config = scalar_webapi_device_config("BuiltInHeadphoneOutputDevice");
        config.fallback_uids = vec!["BuiltInSpeakerDevice".into()];
        let wake_on_output_selected = |_: &Config, _: &[OutputDevice], _: &str, _: Option<&str>| {
            Err(RustyJackError::Speaker("speaker unreachable".into()))
        };
        let wake_on_activity = |_: &Config, _: &[OutputDevice], _: &str, _: Option<&str>| Ok(None);

        let (result, _list) = daemon_tick_with_hooks(
            &hal,
            &config,
            DaemonTickReason::Scheduled,
            &test_hooks(
                ScalarWebApiDeviceFallbackPermission::Allowed,
                &wake_on_output_selected,
                &wake_on_activity,
            ),
            None,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::NoChange(_)));
        assert_eq!(
            hal.default_output_uid().unwrap().as_deref(),
            Some("BuiltInHeadphoneOutputDevice")
        );
    }

    #[test]
    fn test_daemon_scheduled_no_change_keeps_scalar_webapi_device_when_network_unchanged() {
        let hal = MockHal::new(vec![
            builtin_speakers("BuiltInHeadphoneOutputDevice"),
            builtin_speakers("BuiltInSpeakerDevice"),
        ])
        .with_default("BuiltInHeadphoneOutputDevice");
        let mut config = scalar_webapi_device_config("BuiltInHeadphoneOutputDevice");
        config.fallback_uids = vec!["BuiltInSpeakerDevice".into()];
        let wake_on_output_selected = |_: &Config, _: &[OutputDevice], _: &str, _: Option<&str>| {
            Err(RustyJackError::Speaker("speaker unreachable".into()))
        };
        let wake_on_activity = |_: &Config, _: &[OutputDevice], _: &str, _: Option<&str>| Ok(None);

        let (result, _list) = daemon_tick_with_hooks(
            &hal,
            &config,
            DaemonTickReason::Scheduled,
            &test_hooks(
                ScalarWebApiDeviceFallbackPermission::Suppressed,
                &wake_on_output_selected,
                &wake_on_activity,
            ),
            None,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::NoChange(_)));
        assert!(hal.set_calls().is_empty());
        assert_eq!(
            hal.default_output_uid().unwrap().as_deref(),
            Some("BuiltInHeadphoneOutputDevice")
        );
    }

    #[test]
    fn test_daemon_scheduled_switches_to_scalar_webapi_device_when_network_unchanged() {
        let hal = MockHal::new(vec![
            builtin_speakers("BuiltInHeadphoneOutputDevice"),
            builtin_speakers("BuiltInSpeakerDevice"),
        ])
        .with_default("BuiltInSpeakerDevice");
        let mut config = scalar_webapi_device_config("BuiltInHeadphoneOutputDevice");
        config.fallback_uids = vec!["BuiltInSpeakerDevice".into()];
        let wake_on_output_selected = |_: &Config, _: &[OutputDevice], _: &str, _: Option<&str>| {
            Err(RustyJackError::Speaker("speaker unreachable".into()))
        };
        let wake_on_activity = |_: &Config, _: &[OutputDevice], _: &str, _: Option<&str>| Ok(None);

        let (result, _list) = daemon_tick_with_hooks(
            &hal,
            &config,
            DaemonTickReason::Scheduled,
            &test_hooks(
                ScalarWebApiDeviceFallbackPermission::Suppressed,
                &wake_on_output_selected,
                &wake_on_activity,
            ),
            None,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::Switched(_)));
        assert_eq!(
            hal.default_output_uid().unwrap().as_deref(),
            Some("BuiltInHeadphoneOutputDevice")
        );
    }

    #[test]
    fn test_daemon_no_change_checks_eqmac_health_for_hdmi_target() {
        let hal = MockHal::new(vec![hdmi_device("hdmi-1", "DELL U3219Q")]).with_default("hdmi-1");
        let calls = std::sync::Mutex::new(Vec::<String>::new());
        let ensure_volume_control = |devices: &[OutputDevice], target_uid: &str| {
            assert!(devices.iter().any(|device| device.uid == target_uid));
            calls.lock().unwrap().push(target_uid.to_string());
            Ok(HdmiDisplayPortVolumeControlEnsureResult {
                action: HdmiDisplayPortVolumeControlEnsureAction::EqMacAlreadyRunning,
            })
        };

        let (result, _list) = daemon_tick_with_hooks(
            &hal,
            &test_config("hdmi-1"),
            DaemonTickReason::Scheduled,
            &daemon_hooks_with_hdmi_displayport_volume_control(
                &ensure_volume_control,
                &no_op_hdmi_displayport_volume_control_recovery,
            ),
            None,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::NoChange(_)));
        assert_eq!(calls.lock().unwrap().as_slice(), ["hdmi-1"]);
        assert!(hal.set_calls().is_empty());
        assert!(hal.volume_calls().is_empty());
    }

    #[test]
    fn test_daemon_startup_restarts_stale_eqmac_and_reapplies_route() {
        let mut hdmi = hdmi_device("hdmi-1", "DELL U3219Q");
        hdmi.is_active = true;
        let hal = MockHal::new(vec![hdmi]).with_default("EQMOutputCapture");
        let recover_calls = std::sync::Mutex::new(Vec::<String>::new());
        let recover_volume_control = |devices: &[OutputDevice], target_uid: &str| {
            assert!(devices.iter().any(|device| device.uid == target_uid));
            recover_calls.lock().unwrap().push(target_uid.to_string());
            Ok(HdmiDisplayPortVolumeControlEnsureResult {
                action: HdmiDisplayPortVolumeControlEnsureAction::EqMacRestarted,
            })
        };
        let ensure_volume_control = |_: &[OutputDevice], _: &str| {
            Ok(HdmiDisplayPortVolumeControlEnsureResult {
                action: HdmiDisplayPortVolumeControlEnsureAction::EqMacAlreadyRunning,
            })
        };

        let (result, _list) = daemon_tick_with_hooks(
            &hal,
            &test_config("hdmi-1"),
            DaemonTickReason::Startup,
            &daemon_hooks_with_hdmi_displayport_volume_control(
                &ensure_volume_control,
                &recover_volume_control,
            ),
            None,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::Switched(_)));
        assert_eq!(recover_calls.lock().unwrap().as_slice(), ["hdmi-1"]);
        assert_eq!(hal.default_output_uid().unwrap().as_deref(), Some("hdmi-1"));
    }

    #[test]
    fn test_daemon_keep_awake_ensures_eqmac_without_restart() {
        let mut hdmi = hdmi_device("hdmi-1", "DELL U3219Q");
        hdmi.is_active = true;
        let hal = MockHal::new(vec![hdmi]).with_default("EQMOutputCapture");
        let ensure_calls = std::sync::Mutex::new(Vec::<String>::new());
        let recover_volume_control =
            |_: &[OutputDevice], _: &str| panic!("keep-awake ticks should not restart eqMac");
        let ensure_volume_control = |_: &[OutputDevice], target_uid: &str| {
            ensure_calls.lock().unwrap().push(target_uid.to_string());
            Ok(HdmiDisplayPortVolumeControlEnsureResult {
                action: HdmiDisplayPortVolumeControlEnsureAction::EqMacAlreadyRunning,
            })
        };

        let (result, _list) = daemon_tick_with_hooks(
            &hal,
            &test_config("hdmi-1"),
            DaemonTickReason::KeepAwake,
            &daemon_hooks_with_hdmi_displayport_volume_control(
                &ensure_volume_control,
                &recover_volume_control,
            ),
            None,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::NoChange(_)));
        assert_eq!(ensure_calls.lock().unwrap().as_slice(), ["hdmi-1"]);
        assert!(hal.set_calls().is_empty());
        assert!(hal.volume_calls().is_empty());
        assert_eq!(
            hal.default_output_uid().unwrap().as_deref(),
            Some("EQMOutputCapture")
        );
    }

    #[test]
    fn test_daemon_user_activity_ensures_eqmac_without_restart() {
        let mut hdmi = hdmi_device("hdmi-1", "DELL U3219Q");
        hdmi.is_active = true;
        let hal = MockHal::new(vec![hdmi]).with_default("EQMOutputCapture");
        let ensure_calls = std::sync::Mutex::new(Vec::<String>::new());
        let recover_volume_control =
            |_: &[OutputDevice], _: &str| panic!("user-activity ticks should not restart eqMac");
        let ensure_volume_control = |_: &[OutputDevice], target_uid: &str| {
            ensure_calls.lock().unwrap().push(target_uid.to_string());
            Ok(HdmiDisplayPortVolumeControlEnsureResult {
                action: HdmiDisplayPortVolumeControlEnsureAction::EqMacAlreadyRunning,
            })
        };

        let (result, _list) = daemon_tick_with_hooks(
            &hal,
            &test_config("hdmi-1"),
            DaemonTickReason::UserActivity,
            &daemon_hooks_with_hdmi_displayport_volume_control(
                &ensure_volume_control,
                &recover_volume_control,
            ),
            None,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::NoChange(_)));
        assert_eq!(ensure_calls.lock().unwrap().as_slice(), ["hdmi-1"]);
        assert!(hal.set_calls().is_empty());
        assert!(hal.volume_calls().is_empty());
        assert_eq!(
            hal.default_output_uid().unwrap().as_deref(),
            Some("EQMOutputCapture")
        );
    }

    #[test]
    fn test_daemon_user_activity_accepts_stale_eqmac_restart_from_ensure() {
        let mut hdmi = hdmi_device("hdmi-1", "DELL U3219Q");
        hdmi.is_active = true;
        let hal = MockHal::new(vec![hdmi]).with_default("hdmi-1");
        let ensure_calls = std::sync::Mutex::new(Vec::<String>::new());
        let recover_volume_control =
            |_: &[OutputDevice], _: &str| panic!("user-activity uses ensure, not recover");
        let ensure_volume_control = |_: &[OutputDevice], target_uid: &str| {
            ensure_calls.lock().unwrap().push(target_uid.to_string());
            Ok(HdmiDisplayPortVolumeControlEnsureResult {
                action: HdmiDisplayPortVolumeControlEnsureAction::EqMacRestarted,
            })
        };

        let (result, _list) = daemon_tick_with_hooks(
            &hal,
            &test_config("hdmi-1"),
            DaemonTickReason::UserActivity,
            &daemon_hooks_with_hdmi_displayport_volume_control(
                &ensure_volume_control,
                &recover_volume_control,
            ),
            None,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::NoChange(_)));
        assert_eq!(ensure_calls.lock().unwrap().as_slice(), ["hdmi-1"]);
        assert!(hal.set_calls().is_empty());
    }

    #[test]
    fn test_daemon_startup_applies_volume_when_already_on_target() {
        let hal = MockHal::new(vec![hdmi_device("hdmi-1", "DELL U3219Q")]).with_default("hdmi-1");
        let mut config = test_config("hdmi-1");
        config.volume = Some(25);

        let (result, _list) = daemon_tick_no_hdmi_displayport_volume_control(
            &hal,
            &config,
            DaemonTickReason::Startup,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::NoChange(_)));
        assert!(hal.set_calls().is_empty());
        assert_eq!(
            hal.volume_calls(),
            vec![crate::coreaudio::mock::SetVolumeCall {
                uid: "hdmi-1".into(),
                percent: 25,
            }]
        );
    }

    #[test]
    fn test_daemon_scheduled_no_change_leaves_volume_alone() {
        let hal = MockHal::new(vec![hdmi_device("hdmi-1", "DELL U3219Q")]).with_default("hdmi-1");
        let mut config = test_config("hdmi-1");
        config.volume = Some(25);

        let (result, _list) = daemon_tick_no_hdmi_displayport_volume_control(
            &hal,
            &config,
            DaemonTickReason::Scheduled,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::NoChange(_)));
        assert!(hal.volume_calls().is_empty());
    }

    #[test]
    fn test_daemon_startup_no_change_on_fallback_does_not_use_preferred_volume() {
        let hal = MockHal::new(vec![builtin_speakers("BuiltInSpeakerDevice")])
            .with_default("BuiltInSpeakerDevice");
        let mut config = test_config("missing-hdmi");
        config.volume = Some(25);

        let (result, _list) = daemon_tick_no_hdmi_displayport_volume_control(
            &hal,
            &config,
            DaemonTickReason::Startup,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::NoChange(_)));
        assert!(hal.set_calls().is_empty());
        assert!(hal.volume_calls().is_empty());
    }

    #[test]
    fn test_daemon_switch_sets_config_volume_before_and_after_route_change() {
        let hal = MockHal::new(vec![
            builtin_speakers("BuiltInSpeakerDevice"),
            hdmi_device("hdmi-1", "DELL U3219Q"),
        ])
        .with_default("BuiltInSpeakerDevice");
        let mut config = test_config("hdmi-1");
        config.volume = Some(25);

        let (result, _list) = daemon_tick_no_hdmi_displayport_volume_control(
            &hal,
            &config,
            DaemonTickReason::Startup,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::Switched(_)));
        assert_eq!(
            hal.volume_calls(),
            vec![
                crate::coreaudio::mock::SetVolumeCall {
                    uid: "hdmi-1".into(),
                    percent: 25,
                },
                crate::coreaudio::mock::SetVolumeCall {
                    uid: "hdmi-1".into(),
                    percent: 25,
                }
            ]
        );
    }

    #[test]
    fn test_daemon_tick_respects_auto_switch_false() {
        let hal = MockHal::new(vec![
            hdmi_device("builtin", "Built-in"),
            hdmi_device("hdmi-1", "DELL U3219Q"),
        ])
        .with_default("builtin");
        let mut config = test_config("hdmi-1");
        config.auto_switch = false;

        let (result, _list) = daemon_tick_no_hdmi_displayport_volume_control(
            &hal,
            &config,
            DaemonTickReason::Scheduled,
        )
        .unwrap();

        assert_eq!(result, DaemonTickResult::AutoSwitchDisabled);
        assert!(hal.set_calls().is_empty());
    }

    #[test]
    fn test_daemon_tick_switches_to_builtin_fallback_when_preferred_missing() {
        let hal = MockHal::new(vec![builtin_speakers("BuiltInSpeakerDevice")])
            .with_default("disconnected-hdmi");

        let (result, _list) = daemon_tick_no_hdmi_displayport_volume_control(
            &hal,
            &test_config("hdmi-1"),
            DaemonTickReason::Scheduled,
        )
        .unwrap();

        assert!(matches!(result, DaemonTickResult::Switched(_)));
        assert_eq!(
            hal.default_output_uid().unwrap().as_deref(),
            Some("BuiltInSpeakerDevice")
        );
    }

    #[test]
    fn test_activity_state_only_fires_on_idle_to_active() {
        let mut state = DaemonState::new();
        let threshold = Duration::from_secs(60);

        assert!(
            !state
                .observe_activity(Duration::from_secs(1), threshold, Duration::ZERO)
                .became_active
        );
        assert!(
            !state
                .observe_activity(Duration::from_secs(90), threshold, Duration::ZERO)
                .became_active
        );
        assert!(
            state
                .observe_activity(Duration::from_secs(1), threshold, Duration::ZERO)
                .became_active
        );
        assert!(
            !state
                .observe_activity(Duration::from_secs(1), threshold, Duration::ZERO)
                .became_active
        );
    }

    #[test]
    fn test_activity_confirm_requires_fresh_event_during_window() {
        let mut state = DaemonState::new();
        let threshold = Duration::from_secs(60);
        let confirm = Duration::from_millis(200);

        assert!(
            !state
                .observe_activity(Duration::from_secs(90), threshold, confirm)
                .became_active
        );
        assert!(
            !state
                .observe_activity(Duration::from_millis(50), threshold, confirm)
                .became_active
        );
        thread::sleep(confirm + Duration::from_millis(50));
        assert!(
            !state
                .observe_activity(Duration::from_secs(1), threshold, confirm)
                .became_active
        );
        assert!(
            state
                .observe_activity(Duration::from_millis(50), threshold, confirm)
                .became_active
        );
    }

    #[test]
    fn test_should_attempt_scalar_wake_while_active_or_on_transition() {
        assert!(should_attempt_scalar_wake(&ActivityObservation {
            is_idle: false,
            became_active: true,
            is_confirmed_active: true,
        }));
        assert!(should_attempt_scalar_wake(&ActivityObservation {
            is_idle: false,
            became_active: false,
            is_confirmed_active: true,
        }));
        assert!(!should_attempt_scalar_wake(&ActivityObservation {
            is_idle: true,
            became_active: false,
            is_confirmed_active: false,
        }));
        assert!(!should_attempt_scalar_wake(&ActivityObservation {
            is_idle: false,
            became_active: false,
            is_confirmed_active: false,
        }));
    }

    #[test]
    fn test_network_access_change_detects_interface_gateway_or_ip_changes() {
        let mut state = DaemonState::new();
        let initial = NetworkAccessSnapshot {
            interface: "en0".into(),
            gateway: Some("192.168.86.1".into()),
            ip_address: Some("192.168.86.100".into()),
        };
        let changed = NetworkAccessSnapshot {
            ip_address: Some("192.168.86.101".into()),
            ..initial.clone()
        };

        assert_eq!(
            state.observe_network_access(Some(initial.clone())),
            NetworkAccessChange::Unchanged
        );
        assert_eq!(
            state.observe_network_access(Some(initial)),
            NetworkAccessChange::Unchanged
        );
        assert_eq!(
            state.observe_network_access(Some(changed)),
            NetworkAccessChange::Changed
        );
    }

    #[test]
    fn test_network_access_change_detects_lost_default_route() {
        let mut state = DaemonState::new();
        let initial = NetworkAccessSnapshot {
            interface: "en0".into(),
            gateway: Some("192.168.86.1".into()),
            ip_address: Some("192.168.86.100".into()),
        };

        assert_eq!(
            state.observe_network_access(Some(initial)),
            NetworkAccessChange::Unchanged
        );
        assert_eq!(
            state.observe_network_access(None),
            NetworkAccessChange::Changed
        );
    }

    #[test]
    fn test_scalar_webapi_device_fallback_permission_requires_network_change() {
        assert_eq!(
            scalar_webapi_device_fallback_permission(NetworkAccessChange::Unchanged),
            ScalarWebApiDeviceFallbackPermission::Suppressed
        );
        assert_eq!(
            scalar_webapi_device_fallback_permission(NetworkAccessChange::Changed),
            ScalarWebApiDeviceFallbackPermission::Allowed
        );
    }

    #[test]
    fn test_scalar_webapi_device_startup_fallback_grace_has_floor() {
        let mut config = scalar_webapi_device_config("BuiltInHeadphoneOutputDevice");
        config
            .scalar_webapi_device
            .as_mut()
            .unwrap()
            .wake_debounce_ms = 2_000;

        assert_eq!(
            scalar_webapi_device_startup_fallback_grace(&config),
            MIN_SCALAR_WEBAPI_DEVICE_STARTUP_FALLBACK_GRACE
        );
    }

    #[test]
    fn test_scalar_webapi_device_startup_fallback_grace_allows_longer_debounce() {
        let mut config = scalar_webapi_device_config("BuiltInHeadphoneOutputDevice");
        config
            .scalar_webapi_device
            .as_mut()
            .unwrap()
            .wake_debounce_ms = 45_000;

        assert_eq!(
            scalar_webapi_device_startup_fallback_grace(&config),
            Duration::from_secs(45)
        );
    }
}
