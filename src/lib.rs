//! Rusty Jack — macOS HDMI output router.

pub mod activity;
pub mod activity_event_tap;
pub mod apply;
pub mod cli;
pub mod commands;
pub mod config;
pub mod coreaudio;
pub mod daemon;
pub mod device_select;
pub mod doctor;
pub mod doctor_health;
pub mod eqmac;
pub mod error;
pub mod hal_plugin;
pub mod hdmi_displayport_volume_control;
pub mod launchd;
pub mod list_fmt;
pub mod logging;
pub mod native_driver;
#[cfg(target_os = "macos")]
pub mod native_driver_hal_smoke;
pub mod network;
pub mod output_device;
pub mod passthrough;
pub mod picker;
pub mod policy;
pub mod privacy_permissions;
pub mod process_detect;
pub mod scalar_webapi_device;
pub mod setup;
pub mod state;
pub mod status;
pub mod system_default;
#[cfg(test)]
mod test_support;
pub mod transport;
pub mod version;
pub mod volume_memory;
pub mod volume_result;

pub use error::RustyJackError;

/// Run the CLI (entry point for binary and integration tests).
///
/// # Errors
///
/// Returns an error if CoreAudio enumeration fails or a subcommand fails.
pub fn run_cli(cli: cli::Cli) -> anyhow::Result<()> {
    if !matches!(cli.command, cli::Commands::Daemon) {
        logging::init_cli();
    }
    match cli.command {
        cli::Commands::Apply(args) => {
            let hal = coreaudio::platform_hal()?;
            commands::apply::run(hal.as_ref(), args.json, cli.config.as_deref())?;
        }
        cli::Commands::Completions(args) => commands::completions::run(args.shell),
        cli::Commands::Config(args) => match args.command {
            cli::ConfigCommand::Init(args) => {
                let hal = coreaudio::platform_hal()?;
                commands::config::init(hal.as_ref(), args.json, cli.config.as_deref())?;
            }
            cli::ConfigCommand::Validate(args) => {
                commands::config::validate(args.json, cli.config.as_deref())?;
            }
        },
        cli::Commands::Daemon => {
            let hal = coreaudio::platform_hal()?;
            commands::daemon::run(hal.as_ref(), cli.config.as_deref())?;
        }
        cli::Commands::Disable(args) => commands::disable::run(args.json)?,
        cli::Commands::Doctor(args) => commands::doctor::run(args.json, cli.config.as_deref())?,
        cli::Commands::Driver(args) => match args.command {
            cli::DriverCommand::SwapIn(args) => commands::driver::swap_in(args.json)?,
            cli::DriverCommand::SwapOut(args) => commands::driver::swap_out(args.json)?,
            cli::DriverCommand::RestoreEqMac(args) => commands::driver::restore_eqmac(args.json)?,
        },
        cli::Commands::Install(args) => {
            let hal = coreaudio::platform_hal()?;
            commands::install::run(hal.as_ref(), args.json)?;
        }
        cli::Commands::List(args) => {
            let hal = coreaudio::platform_hal()?;
            commands::list::run(
                hal.as_ref(),
                args.hdmi,
                args.json,
                args.discover,
                cli.config.as_deref(),
            )?;
        }
        cli::Commands::Pause(args) => commands::pause::run(args.json)?,
        cli::Commands::Picker(args) => {
            let hal = coreaudio::platform_hal()?;
            commands::picker::run(hal.as_ref(), args.json, args.index, cli.config.as_deref())?;
        }
        cli::Commands::Resume(args) => {
            let hal = coreaudio::platform_hal()?;
            commands::resume::run(hal.as_ref(), args.json, cli.config.as_deref())?;
        }
        cli::Commands::ScalarWebapiDevice(args) => match args.command {
            cli::ScalarWebapiDeviceCommand::Discover(args) => {
                commands::scalar_webapi_device::discover(
                    args.json,
                    args.timeout_ms,
                    cli.config.as_deref(),
                )?;
            }
        },
        cli::Commands::Status(args) => {
            let hal = coreaudio::platform_hal()?;
            commands::status::run(hal.as_ref(), args.json, cli.config.as_deref())?;
        }
        cli::Commands::Uninstall(args) => commands::uninstall::run(
            args.json,
            args.remove_config,
            args.keep_config,
            args.only_driver,
            args.no_restore_audio,
            args.purge_logs,
            args.purge,
            cli.config.as_deref(),
        )?,
        cli::Commands::Upgrade(args) => commands::upgrade::run(args.json, args.force)?,
    }

    Ok(())
}
