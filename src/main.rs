mod app_error;
mod bind_overlay;
mod config;
mod dbus;
mod governor;
mod gpu;
mod gpu_frequency_fix;
mod gpu_usage_fix;
mod memory_fabric_profile;
use app_error::{AppError, Result, combine_results, with_cleanup_error};
use clap::Parser;
use clap_verbosity_flag::{InfoLevel, Verbosity};
use config::{Config, GovernorParams};
use cyan_skillfish_governor_smu::Bc250Smu;
use governor::Governor;
use gpu::{Gpu, SMU_BDF};
use gpu_frequency_fix::GpuFrequencyFix;
use gpu_usage_fix::GpuUsageFix;
use log::{error, info};
use log::warn;
use memory_fabric_profile::MemoryFabricProfile;
use signal_hook::consts::signal::*;
use signal_hook::iterator::Signals;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const BUILD_VERSION: &str = env!("GIT_VERSION");

#[derive(Debug, Parser)]
#[command(name = "cyan-skillfish-governor-smu", version = BUILD_VERSION)]
#[command(about = "GPU frequency governor for AMD Cyan Skillfish APU")]
#[command(
    long_about = "Adaptive GPU frequency governor for AMD Cyan Skillfish APU\n\nFor detailed documentation and configuration options, see:\nhttps://github.com/filippor/cyan-skillfish-governor/blob/smu/README.md"
)]
struct Args {
    #[command(flatten)]
    verbose: Verbosity<InfoLevel>,
    #[arg(value_name = "CONFIG")]
    config_path: Option<String>,
}

fn main() -> Result<()> {
    let args = Args::parse();
    init_logger(args.verbose);

    let (shutdown_tx, shutdown_rx) = mpsc::channel::<()>();

    install_signal_handler(shutdown_tx)?;

    let config = load_config(args.config_path.as_deref())?;
    if config.memory_fabric_profile.is_some()
        && !matches!(config.gpu.set_method, config::GpuSetMethod::Smu)
    {
        return Err(AppError::from(
            "memory-fabric-profile requires gpu.set-method = \"smu\"",
        ));
    }
    if config.memory_fabric_profile.is_some() {
        warn!(
            "Experimental memory fabric profiles are enabled; SMU queue 3 message 0x1E is not fully understood and may cause a hardware reset"
        );
    }

    let gpu = Gpu::new(
        config.safe_points.clone(),
        config.gpu.set_method,
        config.gpu_usage.method,
        config.gpu_usage.temp_read,
        config.timing.sampling_interval,
    )?;
    let params: GovernorParams = config.to_governor_params(&gpu);
    let mut memory_fabric_profile = config.memory_fabric_profile.map(|profile| {
        MemoryFabricProfile::new(
            profile.lower_utilization,
            profile.upper_utilization,
            profile.capacities.map(|capacity| {
                (
                    capacity.bandwidth_scale_gib,
                    capacity.core_bandwidth_scale_gib,
                )
            }),
        )
    });

    let gpu_usage_fix = if config.gpu_usage.fix_metrics {
        info!("GPU usage metrics fix enabled");
        Some(GpuUsageFix::start(gpu.get_sysfs_path())?)
    } else {
        None
    };
    let gpu_frequency_fix = if config.gpu_usage.fix_freq {
        info!("GPU frequency fix enabled");
        let smu = match gpu.smu() {
            Some(smu) => smu,
            None => Arc::new(Bc250Smu::new(SMU_BDF, true, true, 500)?),
        };
        Some(GpuFrequencyFix::start(gpu.get_sysfs_path(), smu)?)
    } else {
        None
    };

    let governor = Arc::new(Mutex::new(Governor::new(
        params,
        gpu,
        gpu_usage_fix,
        gpu_frequency_fix,
    )?));

    let mut dbus_service = if config.dbus.enabled {
        match dbus::DbusService::start(Arc::clone(&governor)) {
            Ok(service) => {
                info!("D-Bus service listening enabled");
                Some(service)
            }
            Err(dbus_err) => {
                info!("Shutting down after failed D-Bus startup...");
                let cleanup = shutdown_service(None, &governor);
                return Err(with_cleanup_error(dbus_err, cleanup));
            }
        }
    } else {
        info!("D-Bus service listening disabled in configuration");
        None
    };

    let result = run_control_loop(&governor, &shutdown_rx);

    // Also on the error path: with set-method = "smu", shutdown() is what sends
    // UnforceGfxFreq/UnforceGfxVid, and a governor that exits on an error would
    // otherwise leave the forced clock and voltage held until the service
    // restart re-runs SmuFreqStrategy::new. The loop's error stays the exit
    // status; a shutdown error on top of it is logged rather than substituted.
    // When the loop succeeded, any shutdown failure is returned so main exits
    // non-zero instead of reporting a clean exit.
    info!("Shutting down gracefully...");
    let shutdown = shutdown_service(dbus_service.as_mut(), &governor);
    combine_run_and_shutdown(result, shutdown)
}

/// Close D-Bus first so no client can re-force clocks or change governor state
/// after cleanup starts, then clean up governor hardware and overlays. Every
/// step runs even if a previous one failed.
fn shutdown_service(
    mut dbus_service: Option<&mut dbus::DbusService>,
    governor: &Arc<Mutex<Governor>>,
) -> Result<()> {
    let dbus_result = match dbus_service.as_mut() {
        Some(service) => service.shutdown(),
        None => Ok(()),
    };
    let governor_result = {
        // A poisoned lock means a thread panicked while holding it; cleanup of
        // the governor inside is still needed and safe to attempt.
        let mut governor = governor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        governor.shutdown()
    };
    combine_results([dbus_result, governor_result])
}

fn combine_run_and_shutdown(result: Result<()>, shutdown: Result<()>) -> Result<()> {
    match (result, shutdown) {
        (Ok(()), shutdown) => shutdown,
        (Err(loop_err), Err(shutdown_err)) => {
            error!("shutdown after a failed control loop also failed: {shutdown_err}");
            Err(loop_err)
        }
        (result, Ok(())) => result,
    }
}

/// The control loop, until a signal or the first error. Separate from main so
/// the shutdown runs whichever way it ends.
fn run_control_loop(governor: &Arc<Mutex<Governor>>, shutdown_rx: &Receiver<()>) -> Result<()> {
    loop {
        let loop_start = Instant::now();

        if shutdown_rx.try_recv().is_ok() {
            return Ok(());
        }

        let target_cycle_interval = {
            let mut governor = governor
                .lock()
                .map_err(|_| AppError::from("governor lock poisoned"))?;
            let gpu_load = governor.run_iteration()?;

            if let Some(memory_fabric_profile) = memory_fabric_profile.as_mut()
                && let Some(perf_profile) = memory_fabric_profile.sample(gpu_load)?
            {
                governor.set_memory_fabric_profile(perf_profile)?;
                info!("Memory fabric performance profile changed to {perf_profile}");
            }

            governor.target_cycle_interval()
        };
        let elapsed = loop_start.elapsed();
        if elapsed < target_cycle_interval {
            // Wait on the shutdown channel rather than sleeping blindly: a
            // large `timing.intervals.adjust` must not make SIGTERM/SIGINT
            // ineffective for the duration of the interval.
            match shutdown_rx.recv_timeout(target_cycle_interval - elapsed) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
    let mut governor = governor.lock().expect("governor lock poisoned");
    if let Some(perf_profile) = memory_fabric_profile
        .as_mut()
        .and_then(MemoryFabricProfile::reset)
    {
        governor.set_memory_fabric_profile(perf_profile)?;
    }
    governor.shutdown()?;
}

fn init_logger(verbose: Verbosity<InfoLevel>) {
    let _ = env_logger::Builder::new()
        .filter_level(verbose.log_level_filter())
        .format_timestamp_millis()
        .try_init();
}

fn install_signal_handler(shutdown_tx: Sender<()>) -> Result<()> {
    let mut signals = Signals::new([SIGINT, SIGTERM])?;
    std::thread::spawn(move || {
        for _sig in signals.forever() {
            let _ = shutdown_tx.send(());
        }
    });

    Ok(())
}

fn load_config(config_path: Option<&str>) -> Result<Config> {
    let config_text = config_path
        .map(|path| {
            std::fs::read_to_string(path).map_err(|error| {
                std::io::Error::new(
                    error.kind(),
                    format!("failed to read configuration file '{path}': {error}"),
                )
            })
        })
        .unwrap_or_else(|| Ok(String::new()));
    match Config::new(config_text) {
        Err(AppError::Toml(parse_error)) => {
            error!("Invalid TOML configuration: {parse_error}");
            Err(AppError::Toml(parse_error))
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::{AppError, Result, combine_run_and_shutdown};

    #[test]
    fn clean_loop_with_failed_shutdown_returns_shutdown_error() {
        let result = combine_run_and_shutdown(Ok(()), Err(AppError::from("umount failed")));
        assert_eq!(result.unwrap_err().to_string(), "umount failed");
    }

    #[test]
    fn clean_loop_and_clean_shutdown_succeed() {
        assert!(combine_run_and_shutdown(Ok(()), Ok(())).is_ok());
    }

    #[test]
    fn failed_loop_error_stays_primary_when_shutdown_also_fails() {
        let result: Result<()> = combine_run_and_shutdown(
            Err(AppError::from("SMU write failed")),
            Err(AppError::from("unforce failed")),
        );
        assert_eq!(result.unwrap_err().to_string(), "SMU write failed");
    }

    #[test]
    fn failed_loop_with_clean_shutdown_returns_loop_error() {
        let result: Result<()> =
            combine_run_and_shutdown(Err(AppError::from("SMU write failed")), Ok(()));
        assert_eq!(result.unwrap_err().to_string(), "SMU write failed");
    }
}
