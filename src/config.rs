use crate::app_error::Result;
use crate::gpu::Gpu;
use log::{debug, info, warn};
use std::ops::RangeInclusive;
use std::{
    collections::BTreeMap,
    io::{Error as IoError, ErrorKind},
    time::Duration,
};
use toml::Table;

#[derive(Clone, Copy, Debug)]
pub enum GpuUsageMethod {
    BusyFlag,
    Process,
    Kernel,
}

impl GpuUsageMethod {
    pub fn as_config_value(self) -> &'static str {
        match self {
            Self::BusyFlag => "busy-flag",
            Self::Process => "process",
            Self::Kernel => "kernel",
        }
    }
}

/// Where the GPU temperature is read from.
///
/// Both sources resolve to the same sensor. The ioctl asks for
/// `AMDGPU_PP_SENSOR_GPU_TEMP` and hwmon's `temp1_input` asks for
/// `AMDGPU_PP_SENSOR_EDGE_TEMP`, and the kernel defines
/// `AMDGPU_PP_SENSOR_EDGE_TEMP = AMDGPU_PP_SENSOR_GPU_TEMP`, so both end up in
/// the same `cyan_skillfish_read_sensor` case returning the same millidegrees.
/// `Sysfs` exists so the governor does not have to hold a DRM device handle
/// open purely to read one integer per control loop.
#[derive(Clone, Copy, Debug)]
pub enum GpuTempRead {
    Drm,
    Sysfs,
}

impl GpuTempRead {
    pub fn as_config_value(self) -> &'static str {
        match self {
            Self::Drm => "drm",
            Self::Sysfs => "sysfs",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum GpuSetMethod {
    Smu,
    Kernel,
}

impl GpuSetMethod {
    pub fn as_config_value(self) -> &'static str {
        match self {
            Self::Smu => "smu",
            Self::Kernel => "kernel",
        }
    }
}

pub struct Config {
    pub timing: TimingConfig,
    pub load_target: LoadTargetConfig,
    pub frequency_thresholds: FrequencyThresholdConfig,
    pub temperature: TemperatureConfig,
    pub safe_points: BTreeMap<u32, u32>,
    pub gpu_usage: GpuUsageConfig,
    pub gpu: GpuConfig,
    pub dbus: DbusConfig,
    pub frequency_range: FrequencyRangeConfig,
    pub memory_fabric_profile: Option<MemoryFabricProfileConfig>,
}

pub struct TimingConfig {
    pub sampling_interval: Duration,
    pub adjustment_interval: Duration,
    pub ramp_rate: f32,
    pub ramp_rate_burst: f32,
    pub burst_samples: Option<u32>,
    pub down_events: i16,
}

pub struct LoadTargetConfig {
    pub up_thresh: f32,
    pub down_thresh: f32,
}

pub struct FrequencyThresholdConfig {
    pub significant_change: u32,
}

#[derive(Clone, Copy)]
pub struct TemperatureConfig {
    pub throttling_temp: Option<u32>,
    pub throttling_recovery_temp: Option<u32>,
}

pub struct GpuUsageConfig {
    pub fix_metrics: bool,
    pub fix_freq: bool,
    pub flush_every: u32,
    pub method: GpuUsageMethod,
    pub temp_read: GpuTempRead,
}

pub struct GpuConfig {
    pub set_method: GpuSetMethod,
}

pub struct DbusConfig {
    pub enabled: bool,
}

pub struct FrequencyRangeConfig {
    pub min: Option<u32>,
    pub max: Option<u32>,
}

#[derive(Clone)]
pub struct MemoryFabricProfileConfig {
    pub lower_utilization: f64,
    pub upper_utilization: f64,
    pub capacities: [MemoryFabricProfileCapacityConfig; 3],
}

#[derive(Clone, Copy)]
pub struct MemoryFabricProfileCapacityConfig {
    pub bandwidth_scale_gib: f64,
    pub core_bandwidth_scale_gib: f64,
}

pub struct GovernorParams {
    pub burst_freq_step: u32,
    pub freq_step: u32,
    pub allowed_frequency_range: RangeInclusive<u32>,
    pub initial_frequency_range: RangeInclusive<u32>,
    pub flush_every: u32,
    pub temperature: TemperatureConfig,
    pub significant_change: u32,
    pub burst_samples: Option<u32>,
    pub up_thresh: f32,
    pub down_thresh: f32,
    pub down_events: i16,
    pub adjustment_interval: Duration,
}

impl Config {
    pub fn new(config_text: std::io::Result<String>) -> Result<Config> {
        let config = config_text?.parse::<Table>()?;

        Ok(Config {
            timing: parse_timing_config(&config),
            load_target: parse_load_target_config(&config),
            frequency_thresholds: FrequencyThresholdConfig {
                significant_change: parse_significant_change(&config),
            },
            temperature: parse_temperature_config(&config),
            safe_points: parse_safe_points(&config)?,
            gpu_usage: parse_gpu_usage_config(&config),
            gpu: GpuConfig {
                set_method: parse_gpu_set_method(&config),
            },
            dbus: parse_dbus_config(&config),
            frequency_range: parse_frequency_range_config(&config),
            memory_fabric_profile: parse_memory_fabric_profile_config(&config),
        })
    }

    pub fn to_governor_params(&self, gpu: &Gpu) -> GovernorParams {
        let allowed_frequency_range = gpu.min_freq..=gpu.max_freq;
        let initial_frequency_range = resolve_initial_frequency_range(
            self.frequency_range.min,
            self.frequency_range.max,
            allowed_frequency_range.clone(),
        );
        let result = GovernorParams {
            burst_freq_step: freq_step_mhz(
                self.timing.ramp_rate_burst,
                self.timing.adjustment_interval,
            ),
            freq_step: freq_step_mhz(self.timing.ramp_rate, self.timing.adjustment_interval),
            allowed_frequency_range,
            initial_frequency_range,
            flush_every: self.gpu_usage.flush_every,
            temperature: self.temperature,
            significant_change: self.frequency_thresholds.significant_change,
            burst_samples: self.timing.burst_samples,
            up_thresh: self.load_target.up_thresh,
            down_thresh: self.load_target.down_thresh,
            down_events: self.timing.down_events,
            adjustment_interval: self.timing.adjustment_interval,
        };
        info!(
            "allowed frequency range {}..={}",
            result.allowed_frequency_range.start(),
            result.allowed_frequency_range.end()
        );
        info!(
            "initial frequency range: {}..={}",
            result.initial_frequency_range.start(),
            result.initial_frequency_range.end()
        );
        result
    }
}

/// Ramp step in MHz for one control iteration.
///
/// Computed from fractional milliseconds and rounded (with a minimum of
/// 1 MHz for any positive rate) so sub-millisecond intervals and small
/// rates do not silently truncate to a zero step, which would freeze the clock.
fn freq_step_mhz(rate_mhz_per_ms: f32, interval: Duration) -> u32 {
    if rate_mhz_per_ms <= 0.0 {
        return 0;
    }
    let step = (f64::from(rate_mhz_per_ms) * interval.as_secs_f64() * 1000.0).round();
    (step as u32).max(1)
}

fn parse_timing_config(config: &Table) -> TimingConfig {
    let timing = config.get("timing").and_then(|t| t.as_table());
    let intervals = nested_table(timing, "intervals");

    let sampling_interval = parse_integer_in_range_optional(
        intervals,
        "sample",
        "timing.intervals.sample",
        1..=i64::from(u32::MAX),
        Some(2000),
        Some(2000),
    )
    .unwrap() as u32;

    let adjustment_interval_default = i64::from(sampling_interval) * 10;
    let adjustment_interval = parse_integer_in_range_optional(
        intervals,
        "adjust",
        "timing.intervals.adjust",
        i64::from(sampling_interval)..=i64::MAX,
        Some(adjustment_interval_default),
        Some(adjustment_interval_default),
    )
    .unwrap() as u64;

    // 0 disables bursting (the ramp-rate warning below tells users to do exactly this).
    let burst_samples = parse_integer_in_range_optional(
        timing,
        "burst-samples",
        "timing.burst-samples",
        0..=64,
        None,
        None,
    )
    .and_then(|v| if v == 0 { None } else { Some(v as u32) });

    const I16_MAX: i64 = i16::MAX as i64;
    // At least 1: 0 would make `status <= -down_events` true at rest and
    // down-step the clock on every iteration regardless of load.
    let down_events = parse_integer_in_range_optional(
        timing,
        "down-events",
        "timing.down-events",
        1..=I16_MAX,
        Some(10),
        Some(10),
    )
    .unwrap() as i16;

    let ramp_rates = nested_table(timing, "ramp-rates");
    let ramp_rate = parse_float_in_range_optional(
        ramp_rates,
        "normal",
        "timing.ramp-rates.normal",
        0.0..=f64::MAX,
        Some(1.0),
        Some(1.0),
    )
    .unwrap() as f32;

    let ramp_rate_burst = parse_float_in_range_optional(
        ramp_rates,
        "burst",
        "timing.ramp-rates.burst",
        0.0..=f64::MAX,
        Some((200.0 * ramp_rate) as f64),
        Some((200.0 * ramp_rate) as f64),
    )
    .unwrap() as f32;

    let ramp_rate_burst = if burst_samples.is_some() && ramp_rate_burst <= ramp_rate {
        warn!(
            "timing.ramp-rates.burst must, if bursting is active, be greater than timing.ramp-rates.normal (if you want to turn bursting off, set timing.burst-samples = 0), replaced with the default value of 200 * timing.ramp-rates.normal"
        );
        200.0 * ramp_rate
    } else {
        ramp_rate_burst
    };

    TimingConfig {
        sampling_interval: Duration::from_micros(u64::from(sampling_interval)),
        adjustment_interval: Duration::from_micros(adjustment_interval),
        ramp_rate,
        ramp_rate_burst,
        burst_samples,
        down_events,
    }
}

fn parse_significant_change(config: &Table) -> u32 {
    let freq_threshs = config
        .get("frequency-thresholds")
        .and_then(|t| t.as_table());

    parse_integer_in_range_optional(
        freq_threshs,
        "adjust",
        "frequency-thresholds.adjust",
        1..=i64::from(u32::MAX),
        Some(10),
        Some(10),
    )
    .unwrap() as u32
}

fn parse_load_target_config(config: &Table) -> LoadTargetConfig {
    let load_threshs = config.get("load-target").and_then(|t| t.as_table());

    let up_thresh = parse_float_in_range_optional(
        load_threshs,
        "upper",
        "load-target.upper",
        0.0..=1.0,
        Some(0.95),
        Some(0.95),
    )
    .unwrap();

    let down_thresh = parse_float_in_range_optional(
        load_threshs,
        "lower",
        "load-target.lower",
        0.0..=1.0,
        Some((up_thresh - 0.15).max(0.0)),
        Some((up_thresh - 0.15).max(0.0)),
    )
    .unwrap();

    let down_thresh = if down_thresh > up_thresh {
        warn!("load-target.lower can't be greater than load-target.upper, clamping");
        up_thresh
    } else {
        down_thresh
    };

    LoadTargetConfig {
        up_thresh: up_thresh as f32,
        down_thresh: down_thresh as f32,
    }
}

fn parse_safe_points(config: &Table) -> Result<BTreeMap<u32, u32>> {
    if let Some(array) = config.get("safe-points") {
        let array = array.as_array().ok_or(IoError::new(
            ErrorKind::InvalidInput,
            "safe-points must be an array",
        ))?;
        if array.is_empty() {
            Err(IoError::new(
                ErrorKind::InvalidInput,
                "safe-points must not be empty",
            ))?;
        }

        let mut safe_points = BTreeMap::new();
        for (index, entry) in array.iter().enumerate() {
            let entry = entry.as_table().ok_or_else(|| {
                IoError::new(
                    ErrorKind::InvalidInput,
                    format!("safe-points[{index}] must be a table"),
                )
            })?;

            let frequency = parse_safe_point_value(entry, index, "frequency")?;
            let voltage = parse_safe_point_value(entry, index, "voltage")?;

            if safe_points.insert(frequency, voltage).is_some() {
                Err(IoError::new(
                    ErrorKind::InvalidInput,
                    format!("multiple supposedly safe voltages for {frequency} MHz"),
                ))?;
            }
        }

        validate_safe_points(&safe_points)?;
        Ok(safe_points)
    } else {
        warn!(
            "safe-points undefined, using conservative defaults:\n\
            * 350 MHz @ 700 mV\n\
            * 2000 MHz @ 1000 mV"
        );
        Ok(BTreeMap::from([(350, 700), (2000, 1000)]))
    }
}

fn parse_safe_point_value(entry: &Table, index: usize, key: &str) -> Result<u32> {
    let value = entry
        .get(key)
        .ok_or_else(|| {
            IoError::new(
                ErrorKind::InvalidInput,
                format!("safe-points[{index}].{key} must exist"),
            )
        })?
        .as_integer()
        .ok_or_else(|| {
            IoError::new(
                ErrorKind::InvalidInput,
                format!("safe-points[{index}].{key} must be an integer"),
            )
        })?;

    u32::try_from(value).map_err(|_| {
        IoError::new(
            ErrorKind::InvalidInput,
            format!(
                "safe-points[{index}].{key} must be between 0 and {} inclusive",
                u32::MAX
            ),
        )
        .into()
    })
}

fn validate_safe_points(safe_points: &BTreeMap<u32, u32>) -> Result<()> {
    let mut highest_pair = (0, 0);
    for (frequency, voltage) in safe_points {
        let pair = (*voltage, *frequency);
        if pair < highest_pair {
            Err(IoError::new(
                ErrorKind::InvalidInput,
                format!(
                    "supposedly safe voltage {voltage} mV for {frequency} MHz is lower than \
                    {} mV for {} MHz",
                    highest_pair.0, highest_pair.1,
                ),
            ))?;
        }
        highest_pair = pair;
    }
    if highest_pair.1 > 10000 || highest_pair.0 > 10000 {
        Err(IoError::new(
            ErrorKind::InvalidInput,
            format!(
                "safe point with frequency {} MHz and voltage {} mV is unrealistic",
                highest_pair.1, highest_pair.0,
            ),
        ))?;
    }
    Ok(())
}

fn parse_temperature_config(config: &Table) -> TemperatureConfig {
    let temperature = config.get("temperature").and_then(|t| t.as_table());

    // 0 disables throttling; an invalid value falls back to a safe enabled
    // default (85), never to disabled thermal protection.
    let throttling_temp = parse_integer_in_range_optional(
        temperature,
        "throttling",
        "temperature.throttling",
        0..=110,
        Some(85),
        Some(85),
    )
    .and_then(|v| if v == 0 { None } else { Some(v as u32) });

    let throttling_recovery_temp = throttling_temp.and_then(|max_recovery| {
        let max_allowed = i64::from(max_recovery.saturating_sub(1));
        // Accept kebab-case like the other keys, with the historical
        // underscore spelling kept working.
        let (key, display) = match temperature.and_then(|t| t.get("throttling-recovery")) {
            Some(_) => ("throttling-recovery", "temperature.throttling-recovery"),
            None => ("throttling_recovery", "temperature.throttling_recovery"),
        };
        parse_integer_in_range_optional(temperature, key, display, 1..=max_allowed, None, None)
            .map(|v| v as u32)
    });

    TemperatureConfig {
        throttling_temp,
        throttling_recovery_temp,
    }
}

fn parse_gpu_usage_config(config: &Table) -> GpuUsageConfig {
    let gpu_usage = config
        .get("gpu-usage")
        .or_else(|| config.get("gpu_usage"))
        .and_then(|t| t.as_table());

    // Missing is the normal default case (true); only warn on a present
    // value that is not a boolean.
    let gpu_metric_fix = match gpu_usage.and_then(|t| {
        t.get("fix-metrics")
            .or_else(|| t.get("fix-metric"))
            .or_else(|| t.get("fix_metric"))
    }) {
        Some(value) => value.as_bool().unwrap_or_else(|| {
            warn!("gpu-usage.fix-metrics must be a boolean true or false, replaced with the default value of true");
            true
        }),
        None => true,
    };

    let gpu_metric_fix_flush_every = parse_integer_in_range_optional(
        gpu_usage,
        "flush-every",
        "gpu-usage.flush-every",
        1..=i64::from(u32::MAX),
        Some(10),
        Some(10),
    )
    .unwrap() as u32;

    let gpu_freq_fix = gpu_usage
        .and_then(|t| t.get("fix-freq").or_else(|| t.get("fix_freq")))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let gpu_usage_method = match gpu_usage
        .and_then(|t| t.get("method"))
        .and_then(|v| v.as_str())
    {
        Some("busy-flag") => GpuUsageMethod::BusyFlag,
        Some("process") => GpuUsageMethod::Process,
        Some("kernel") => GpuUsageMethod::Kernel,
        Some(other) => {
            warn!(
                "gpu-usage.method '{}' is invalid, using default busy-flag",
                other
            );
            GpuUsageMethod::BusyFlag
        }
        _ => GpuUsageMethod::BusyFlag,
    };

    let gpu_temp_read = match gpu_usage
        .and_then(|t| t.get("temp-read").or_else(|| t.get("temp_read")))
        .and_then(|v| v.as_str())
    {
        Some("drm") => GpuTempRead::Drm,
        Some("sysfs") => GpuTempRead::Sysfs,
        Some(other) => {
            warn!(
                "gpu-usage.temp-read '{}' is invalid, using default drm",
                other
            );
            GpuTempRead::Drm
        }
        _ => GpuTempRead::Drm,
    };

    GpuUsageConfig {
        fix_metrics: gpu_metric_fix,
        fix_freq: gpu_freq_fix,
        flush_every: gpu_metric_fix_flush_every,
        method: gpu_usage_method,
        temp_read: gpu_temp_read,
    }
}

fn parse_gpu_set_method(config: &Table) -> GpuSetMethod {
    let gpu_section = config.get("gpu").and_then(|t| t.as_table());

    match gpu_section
        .and_then(|t| t.get("set-method"))
        .and_then(|v| v.as_str())
    {
        Some("smu") => GpuSetMethod::Smu,
        Some("kernel") => GpuSetMethod::Kernel,
        Some(other) => {
            warn!("gpu.set-method '{}' is invalid, using default smu", other);
            GpuSetMethod::Smu
        }
        _ => GpuSetMethod::Smu,
    }
}

fn parse_dbus_config(config: &Table) -> DbusConfig {
    let dbus = config.get("dbus").and_then(|t| t.as_table());

    let enabled = dbus
        .and_then(|t| t.get("enabled"))
        .ok_or("is missing")
        .and_then(|v| v.as_bool().ok_or("must be a boolean true or false"))
        .unwrap_or_else(|s| {
            warn!("dbus.enabled {s}, replaced with the default value of false");
            false
        });

    DbusConfig { enabled }
}

/// Resolve the configured `[frequency-range]` bounds against the hardware range.
/// Inverted bounds are swapped with a warning rather than producing an empty
/// range that would break the control loop and D-Bus range properties.
fn resolve_initial_frequency_range(
    min: Option<u32>,
    max: Option<u32>,
    allowed: RangeInclusive<u32>,
) -> RangeInclusive<u32> {
    let (low, high) = (*allowed.start(), *allowed.end());
    let (mut min, mut max) = (
        min.unwrap_or(low).clamp(low, high),
        max.unwrap_or(high).clamp(low, high),
    );
    if min > max {
        warn!(
            "frequency-range min ({min}) > max ({max}); swapping bounds to {max}..={min}"
        );
        std::mem::swap(&mut min, &mut max);
    }
    min..=max
}

fn parse_frequency_range_config(config: &Table) -> FrequencyRangeConfig {
    let freq_range = config
        .get("frequency-range")
        .or_else(|| config.get("frequency_range"))
        .and_then(|t| t.as_table());

    let min = parse_integer_in_range_optional(
        freq_range,
        "min",
        "frequency-range.min",
        0..=i64::from(u32::MAX),
        None,
        None,
    )
    .map(|v| v as u32);

    let max = parse_integer_in_range_optional(
        freq_range,
        "max",
        "frequency-range.max",
        0..=i64::from(u32::MAX),
        None,
        None,
    )
    .map(|v| v as u32);

    FrequencyRangeConfig { min, max }
}

fn parse_memory_fabric_profile_config(config: &Table) -> Option<MemoryFabricProfileConfig> {
    let profile = config
        .get("memory-fabric-profile")
        .and_then(|value| value.as_table());
    let enabled = profile
        .and_then(|table| table.get("enabled"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    if !enabled {
        return None;
    }

    let upper_utilization = parse_float_in_range_optional(
        profile,
        "upper-utilization",
        "memory-fabric-profile.upper-utilization",
        0.0..=1.0,
        Some(0.70),
        Some(0.70),
    )
    .unwrap();
    let lower_utilization = parse_float_in_range_optional(
        profile,
        "lower-utilization",
        "memory-fabric-profile.lower-utilization",
        0.0..=1.0,
        Some(0.60),
        Some(0.60),
    )
    .unwrap()
    .min(upper_utilization);
    let legacy_bandwidth_scale_gib = parse_legacy_memory_fabric_scale(
        profile,
        "bandwidth-scale-gib",
        "memory-fabric-profile.bandwidth-scale-gib",
    );
    let legacy_core_bandwidth_scale_gib = parse_legacy_memory_fabric_scale(
        profile,
        "core-bandwidth-scale-gib",
        "memory-fabric-profile.core-bandwidth-scale-gib",
    );
    let capacities = [
        parse_memory_fabric_profile_capacity(
            profile,
            1,
            legacy_bandwidth_scale_gib.unwrap_or(4.0),
            legacy_core_bandwidth_scale_gib.unwrap_or(2.3),
        ),
        parse_memory_fabric_profile_capacity(
            profile,
            2,
            legacy_bandwidth_scale_gib.unwrap_or(12.4),
            legacy_core_bandwidth_scale_gib.unwrap_or(6.1),
        ),
        parse_memory_fabric_profile_capacity(
            profile,
            3,
            legacy_bandwidth_scale_gib.unwrap_or(18.1),
            legacy_core_bandwidth_scale_gib.unwrap_or(4.4),
        ),
    ];
    Some(MemoryFabricProfileConfig {
        lower_utilization,
        upper_utilization,
        capacities,
    })
}

fn parse_legacy_memory_fabric_scale(
    profile: Option<&Table>,
    key: &str,
    config_key: &str,
) -> Option<f64> {
    profile.and_then(|table| table.get(key))?;
    parse_float_in_range_optional(profile, key, config_key, 0.1..=1000.0, None, None)
}

fn parse_memory_fabric_profile_capacity(
    profile: Option<&Table>,
    profile_index: u32,
    default_bandwidth: f64,
    default_core_bandwidth: f64,
) -> MemoryFabricProfileCapacityConfig {
    let bandwidth_key = format!("profile-{profile_index}-bandwidth-scale-gib");
    let core_bandwidth_key = format!("profile-{profile_index}-core-bandwidth-scale-gib");
    let bandwidth_scale_gib = parse_float_in_range_optional(
        profile,
        &bandwidth_key,
        &format!("memory-fabric-profile.{bandwidth_key}"),
        0.1..=1000.0,
        Some(default_bandwidth),
        Some(default_bandwidth),
    )
    .unwrap();
    let core_bandwidth_scale_gib = parse_float_in_range_optional(
        profile,
        &core_bandwidth_key,
        &format!("memory-fabric-profile.{core_bandwidth_key}"),
        0.1..=1000.0,
        Some(default_core_bandwidth),
        Some(default_core_bandwidth),
    )
    .unwrap();
    MemoryFabricProfileCapacityConfig {
        bandwidth_scale_gib,
        core_bandwidth_scale_gib,
    }
}

fn nested_table<'a>(table: Option<&'a Table>, key: &str) -> Option<&'a Table> {
    table
        .and_then(|t| t.get(key))
        .and_then(|value| value.as_table())
}

fn integer_value(table: Option<&Table>, key: &str) -> std::result::Result<i64, &'static str> {
    table
        .and_then(|t| t.get(key))
        .ok_or("is missing")
        .and_then(|value| value.as_integer().ok_or("must be an integer"))
}

fn number_value(table: Option<&Table>, key: &str) -> std::result::Result<f64, &'static str> {
    let value = table.and_then(|t| t.get(key)).ok_or("is missing")?;
    value
        .as_float()
        .or_else(|| value.as_integer().map(|integer| integer as f64))
        .ok_or("must be a number")
}

macro_rules! impl_parse_in_range_optional {
    ($func_name:ident, $value_getter:ident, $type:ty) => {
        fn $func_name<R: std::ops::RangeBounds<$type> + std::fmt::Debug>(
            table: Option<&Table>,
            key: &str,
            config_key: &str,
            range: R,
            missing_value: Option<$type>,
            default: Option<$type>,
        ) -> Option<$type> {
            let is_missing = table.and_then(|t| t.get(key)).is_none();
            if is_missing {
                // Absent optional keys are the normal case (built-in defaults
                // apply); keep the startup log quiet and reserve warnings for
                // present-but-invalid values below.
                debug!(
                    "{} is missing{}",
                    config_key,
                    missing_value
                        .map(|d| format!(", using default {d}"))
                        .unwrap_or_else(|| ", disabled".to_string())
                );
                return missing_value;
            }
            match $value_getter(table, key) {
                Ok(v) if range.contains(&v) => Some(v),
                Ok(v) => {
                    warn!(
                        "{} = {} must be between {} and {}, using default value of {}",
                        config_key,
                        v,
                        range_min(&range),
                        range_max(&range),
                        default
                            .map(|d| format!("{d}"))
                            .unwrap_or_else(|| "none".to_string())
                    );
                    default
                }
                Err(s) => {
                    warn!(
                        "{} = {}, using default value of {}",
                        config_key,
                        s,
                        default
                            .map(|d| format!("{d}"))
                            .unwrap_or_else(|| "none".to_string())
                    );
                    default
                }
            }
        }
    };
}

impl_parse_in_range_optional!(parse_integer_in_range_optional, integer_value, i64);
impl_parse_in_range_optional!(parse_float_in_range_optional, number_value, f64);

fn range_min<T, R>(range: &R) -> String
where
    T: std::fmt::Display,
    R: std::ops::RangeBounds<T>,
{
    match range.start_bound() {
        std::ops::Bound::Included(m) => format!("{} (included)", m),
        std::ops::Bound::Excluded(m) => format!("{} (excluded)", m),
        std::ops::Bound::Unbounded => "unbounded".into(),
    }
}

fn range_max<T, R>(range: &R) -> String
where
    T: std::fmt::Display,
    R: std::ops::RangeBounds<T>,
{
    match range.end_bound() {
        std::ops::Bound::Included(m) => format!("{} (included)", m),
        std::ops::Bound::Excluded(m) => format!("{} (excluded)", m),
        std::ops::Bound::Unbounded => "unbounded".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Config, GpuSetMethod, GpuUsageMethod, freq_step_mhz, resolve_initial_frequency_range,
    };
    use std::time::Duration;

    fn parse_config(text: &str) -> Config {
        Config::new(Ok(text.to_string())).expect("config should parse")
    }

    #[test]
    fn defaults_are_applied_for_empty_config() {
        let cfg = parse_config("");

        assert_eq!(cfg.timing.sampling_interval.as_micros(), 2000);
        assert_eq!(cfg.timing.adjustment_interval.as_micros(), 20000);
        assert_eq!(cfg.timing.burst_samples, None);
        assert_eq!(cfg.timing.down_events, 10);
        assert!((cfg.load_target.up_thresh - 0.95).abs() < f32::EPSILON);
        assert!((cfg.load_target.down_thresh - 0.80).abs() < f32::EPSILON);
        assert_eq!(cfg.frequency_thresholds.significant_change, 10);
        assert_eq!(cfg.temperature.throttling_temp, Some(85));
        assert!(cfg.gpu_usage.fix_metrics);
        assert_eq!(cfg.gpu_usage.flush_every, 10);
        assert!(matches!(cfg.gpu_usage.method, GpuUsageMethod::BusyFlag));
        assert!(matches!(cfg.gpu.set_method, GpuSetMethod::Smu));
        assert_eq!(cfg.safe_points.get(&350), Some(&700));
        assert_eq!(cfg.safe_points.get(&2000), Some(&1000));
        assert!(cfg.memory_fabric_profile.is_none());
    }

    #[test]
    fn parses_memory_fabric_profile() {
        let cfg = parse_config(
            r#"
            [memory-fabric-profile]
            enabled = true
            lower-utilization = 0.55
            upper-utilization = 0.75
            profile-1-bandwidth-scale-gib = 4.1
            profile-1-core-bandwidth-scale-gib = 2.4
            profile-2-bandwidth-scale-gib = 12.5
            profile-2-core-bandwidth-scale-gib = 6.2
            profile-3-bandwidth-scale-gib = 18.2
            profile-3-core-bandwidth-scale-gib = 4.5
            "#,
        );
        let profile = cfg.memory_fabric_profile.unwrap();

        assert_eq!(profile.lower_utilization, 0.55);
        assert_eq!(profile.upper_utilization, 0.75);
        assert_eq!(profile.capacities[0].bandwidth_scale_gib, 4.1);
        assert_eq!(profile.capacities[0].core_bandwidth_scale_gib, 2.4);
        assert_eq!(profile.capacities[1].bandwidth_scale_gib, 12.5);
        assert_eq!(profile.capacities[1].core_bandwidth_scale_gib, 6.2);
        assert_eq!(profile.capacities[2].bandwidth_scale_gib, 18.2);
        assert_eq!(profile.capacities[2].core_bandwidth_scale_gib, 4.5);
    }

    #[test]
    fn memory_fabric_profile_uses_default_thresholds() {
        let cfg = parse_config(
            r#"
            [memory-fabric-profile]
            enabled = true
            "#,
        );
        let profile = cfg.memory_fabric_profile.unwrap();

        assert_eq!(profile.lower_utilization, 0.60);
        assert_eq!(profile.upper_utilization, 0.70);
        assert_eq!(profile.capacities[0].bandwidth_scale_gib, 4.0);
        assert_eq!(profile.capacities[0].core_bandwidth_scale_gib, 2.3);
        assert_eq!(profile.capacities[1].bandwidth_scale_gib, 12.4);
        assert_eq!(profile.capacities[1].core_bandwidth_scale_gib, 6.1);
        assert_eq!(profile.capacities[2].bandwidth_scale_gib, 18.1);
        assert_eq!(profile.capacities[2].core_bandwidth_scale_gib, 4.4);
    }

    #[test]
    fn memory_fabric_profile_accepts_legacy_global_scales() {
        let cfg = parse_config(
            r#"
            [memory-fabric-profile]
            enabled = true
            bandwidth-scale-gib = 6.5
            core-bandwidth-scale-gib = 4.5
            "#,
        );
        let profile = cfg.memory_fabric_profile.unwrap();

        for capacity in profile.capacities {
            assert_eq!(capacity.bandwidth_scale_gib, 6.5);
            assert_eq!(capacity.core_bandwidth_scale_gib, 4.5);
        }
    }

    #[test]
    fn parses_explicit_nested_config_values() {
        let cfg = parse_config(
            r#"
            [timing.intervals]
            sample = 3000
            adjust = 15000

            [timing.ramp-rates]
            normal = 2.5
            burst = 5.0

            [timing]
            burst-samples = 32
            down-events = 7

            [frequency-thresholds]
            adjust = 25

            [load-target]
            upper = 0.9
            lower = 0.7

            [temperature]
            throttling = 85
            throttling_recovery = 80

            [gpu-usage]
            fix-metrics = false
            flush-every = 15
            method = "process"

            [gpu]
            set-method = "kernel"

            [[safe-points]]
            frequency = 500
            voltage = 750

            [[safe-points]]
            frequency = 1800
            voltage = 950
            "#,
        );

        assert_eq!(cfg.timing.sampling_interval.as_micros(), 3000);
        assert_eq!(cfg.timing.adjustment_interval.as_micros(), 15000);
        assert!((cfg.timing.ramp_rate - 2.5).abs() < f32::EPSILON);
        assert!((cfg.timing.ramp_rate_burst - 5.0).abs() < f32::EPSILON);
        assert_eq!(cfg.timing.burst_samples, Some(32));
        assert_eq!(cfg.timing.down_events, 7);
        assert_eq!(cfg.frequency_thresholds.significant_change, 25);
        assert!((cfg.load_target.up_thresh - 0.9).abs() < f32::EPSILON);
        assert!((cfg.load_target.down_thresh - 0.7).abs() < f32::EPSILON);
        assert_eq!(cfg.temperature.throttling_temp, Some(85));
        assert_eq!(cfg.temperature.throttling_recovery_temp, Some(80));
        assert!(!cfg.gpu_usage.fix_metrics);
        assert_eq!(cfg.gpu_usage.flush_every, 15);
        assert!(matches!(cfg.gpu_usage.method, GpuUsageMethod::Process));
        assert!(matches!(cfg.gpu.set_method, GpuSetMethod::Kernel));
        assert_eq!(cfg.safe_points.get(&500), Some(&750));
        assert_eq!(cfg.safe_points.get(&1800), Some(&950));
    }

    #[test]
    fn safe_points_must_not_be_empty() {
        let err = match Config::new(Ok("safe-points = []".to_string())) {
            Ok(_) => panic!("must fail"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("safe-points must not be empty"));
    }

    #[test]
    fn duplicate_safe_point_frequency_is_rejected() {
        let err = match Config::new(Ok(r#"
            [[safe-points]]
            frequency = 1000
            voltage = 900

            [[safe-points]]
            frequency = 1000
            voltage = 950
            "#
        .to_string()))
        {
            Ok(_) => panic!("must fail"),
            Err(err) => err,
        };

        assert!(
            err.to_string()
                .contains("multiple supposedly safe voltages for 1000 MHz")
        );
    }

    #[test]
    fn decreasing_voltage_with_higher_frequency_is_rejected() {
        let err = match Config::new(Ok(r#"
            [[safe-points]]
            frequency = 1000
            voltage = 950

            [[safe-points]]
            frequency = 1500
            voltage = 900
            "#
        .to_string()))
        {
            Ok(_) => panic!("must fail"),
            Err(err) => err,
        };

        assert!(err.to_string().contains(
            "supposedly safe voltage 900 mV for 1500 MHz is lower than 950 mV for 1000 MHz"
        ));
    }

    #[test]
    fn parse_integer_in_range_or_default_returns_value_when_in_range() {
        let config_text = r#"
            [timing.intervals]
            sample = 5000
        "#;
        let config = parse_config(config_text);
        assert_eq!(config.timing.sampling_interval.as_micros(), 5000);
    }

    #[test]
    fn parse_integer_in_range_or_default_returns_default_when_missing() {
        let config_text = "";
        let config = parse_config(config_text);
        assert_eq!(config.timing.sampling_interval.as_micros(), 2000);
    }

    #[test]
    fn parse_integer_in_range_or_default_returns_default_when_out_of_range() {
        let config_text = r#"
            [timing.intervals]
            sample = 0
        "#;
        let config = parse_config(config_text);
        assert_eq!(config.timing.sampling_interval.as_micros(), 2000);
    }

    #[test]
    fn parse_optional_integer_in_range_or_default_returns_value_when_in_range() {
        let config_text = r#"
            [timing]
            burst-samples = 50
        "#;
        let config = parse_config(config_text);
        assert_eq!(config.timing.burst_samples, Some(50));
    }

    #[test]
    fn parse_optional_integer_clamped_returns_value_when_in_range() {
        let config_text = r#"
            [temperature]
            throttling = 100
        "#;
        let config = parse_config(config_text);
        assert_eq!(config.temperature.throttling_temp, Some(100));
    }

    #[test]
    fn parse_optional_integer_falls_back_to_safe_default_when_out_of_range() {
        // An invalid throttling temperature must never silently disable
        // thermal protection; it falls back to the safe default instead.
        let config_text = r#"
            [temperature]
            throttling = 200
        "#;
        let config = parse_config(config_text);
        assert_eq!(config.temperature.throttling_temp, Some(85));

        let config_text = r#"
            [temperature]
            throttling = -10
        "#;
        let config = parse_config(config_text);
        assert_eq!(config.temperature.throttling_temp, Some(85));
    }

    #[test]
    fn parse_temperature_zero_disables_throttling_and_110_is_accepted() {
        let config = parse_config("[temperature]\nthrottling = 0\n");
        assert_eq!(config.temperature.throttling_temp, None);

        let config = parse_config("[temperature]\nthrottling = 110\n");
        assert_eq!(config.temperature.throttling_temp, Some(110));
    }

    #[test]
    fn parse_burst_samples_zero_disables_bursting() {
        let config = parse_config("[timing]\nburst-samples = 0\n");
        assert_eq!(config.timing.burst_samples, None);

        let config = parse_config("[timing]\nburst-samples = 4\n");
        assert_eq!(config.timing.burst_samples, Some(4));
    }

    #[test]
    fn parse_load_target_accepts_inclusive_bounds() {
        let config = parse_config("[load-target]\nupper = 1.0\nlower = 0.0\n");
        assert_eq!(config.load_target.up_thresh, 1.0);
        assert_eq!(config.load_target.down_thresh, 0.0);
    }

    #[test]
    fn freq_step_never_truncates_to_zero_for_positive_rates() {
        // Sub-millisecond interval and small rate: must still step by >= 1 MHz.
        assert_eq!(freq_step_mhz(0.4, Duration::from_micros(500)), 1);
        assert_eq!(freq_step_mhz(0.04, Duration::from_millis(20)), 1);
        // Normal case: 1 MHz/ms over 20 ms.
        assert_eq!(freq_step_mhz(1.0, Duration::from_millis(20)), 20);
        // Zero rate stays zero.
        assert_eq!(freq_step_mhz(0.0, Duration::from_millis(20)), 0);
    }

    #[test]
    fn parse_optional_integer_clamped_returns_default_when_missing() {
        let config_text = "";
        let config = parse_config(config_text);
        assert_eq!(config.temperature.throttling_temp, Some(85));
    }

    #[test]
    fn parse_frequency_range_returns_none_when_missing() {
        let config_text = "";
        let config = parse_config(config_text);
        assert_eq!(config.frequency_range.min, None);
        assert_eq!(config.frequency_range.max, None);
    }

    #[test]
    fn resolve_initial_frequency_range_swaps_inverted_bounds_and_clamps() {
        let allowed = 500..=2230;
        assert_eq!(
            resolve_initial_frequency_range(Some(1800), Some(900), allowed.clone()),
            900..=1800
        );
        assert_eq!(
            resolve_initial_frequency_range(Some(100), Some(9000), allowed.clone()),
            500..=2230
        );
        assert_eq!(
            resolve_initial_frequency_range(Some(1200), None, allowed.clone()),
            1200..=2230
        );
        assert_eq!(resolve_initial_frequency_range(None, None, allowed), 500..=2230);
    }

    #[test]
    fn parse_frequency_range_with_explicit_values() {
        let config_text = r#"
            [frequency-range]
            min = 500
            max = 1800
        "#;
        let config = parse_config(config_text);
        assert_eq!(config.frequency_range.min, Some(500));
        assert_eq!(config.frequency_range.max, Some(1800));
    }

    #[test]
    fn parse_frequency_range_with_only_min() {
        let config_text = r#"
            [frequency-range]
            min = 700
        "#;
        let config = parse_config(config_text);
        assert_eq!(config.frequency_range.min, Some(700));
        assert_eq!(config.frequency_range.max, None);
    }

    #[test]
    fn parse_frequency_range_with_only_max() {
        let config_text = r#"
            [frequency-range]
            max = 1500
        "#;
        let config = parse_config(config_text);
        assert_eq!(config.frequency_range.min, None);
        assert_eq!(config.frequency_range.max, Some(1500));
    }

    #[test]
    fn parse_frequency_range_with_underscore_section_name() {
        let config_text = r#"
            [frequency_range]
            min = 600
            max = 1700
        "#;
        let config = parse_config(config_text);
        assert_eq!(config.frequency_range.min, Some(600));
        assert_eq!(config.frequency_range.max, Some(1700));
    }

    #[test]
    fn parse_gpu_usage_underscore_section_and_key_aliases() {
        let config_text = r#"
            [gpu_usage]
            fix_metric = false
            flush-every = 7
            method = "process"
        "#;
        let config = parse_config(config_text);
        assert!(!config.gpu_usage.fix_metrics);
        assert_eq!(config.gpu_usage.flush_every, 7);
        assert!(matches!(config.gpu_usage.method, GpuUsageMethod::Process));
    }
}
