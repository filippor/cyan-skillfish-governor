use crate::app_error::{AppError, Result, combine_results};
use crate::config::GovernorParams;
use crate::gpu::Gpu;
use crate::gpu_frequency_fix::GpuFrequencyFix;
use crate::gpu_usage_fix::GpuUsageFix;
use log::{debug, error, info};
use std::ops::RangeInclusive;
use std::time::Duration;

const UP_EVENTS: i16 = 2;

pub struct Governor {
    params: GovernorParams,
    gpu: Gpu,
    gpu_usage_fix: Option<GpuUsageFix>,
    gpu_frequency_fix: Option<GpuFrequencyFix>,
    curr_freq: u32,
    target_freq: u32,
    status: i16,
    usage_fix_cycle: u32,
    thermal_limit: u32,
    requested_range: RangeInclusive<u32>,
    startup_initial_range: RangeInclusive<u32>,
    performance_mode: bool,
    test_mode: bool,
    consecutive_busy_samples: u32,
    target_cycle_interval: Duration,
}

impl Governor {
    pub fn new(
        params: GovernorParams,
        gpu: Gpu,
        gpu_usage_fix: Option<GpuUsageFix>,
        gpu_frequency_fix: Option<GpuFrequencyFix>,
    ) -> Result<Self> {
        // Read once so a missing or unreadable clock file still fails at start, but don't trust it as the
        // applied state: the firmware boot clock can already equal the target (e.g. a range fixed at 1500 MHz),
        // and then no write would ever send the safe-point voltage. Starting from 0 makes the first iteration
        // write the target clock and its voltage, as test mode does when it ends.
        gpu.get_freq()?;
        let curr_freq = 0;
        let target_freq = *params.allowed_frequency_range.start();
        let thermal_limit = *params.allowed_frequency_range.end();
        let requested_range = params.initial_frequency_range.clone();
        let startup_initial_range = params.initial_frequency_range.clone();
        let target_cycle_interval = params.adjustment_interval;
        Ok(Self {
            params,
            gpu,
            gpu_usage_fix,
            gpu_frequency_fix,
            curr_freq,
            target_freq,
            status: 0,
            usage_fix_cycle: 0,
            thermal_limit,
            requested_range,
            startup_initial_range,
            performance_mode: false,
            test_mode: false,
            consecutive_busy_samples: 0,
            target_cycle_interval,
        })
    }

    pub fn run_iteration(&mut self) -> Result<f32> {
        let (average_load, strategy_burst_length) =
            if !self.performance_mode || self.gpu_usage_fix.is_some() {
                self.gpu.poll_and_get_load()?
            } else {
                (1.0, 0)
            };

        // Busy-flag usage reports consecutive busy micro-samples directly;
        // kernel/process usage return 0. Track consecutive high-load control
        // iterations here so `timing.burst-samples` works with every usage
        // method, not just busy-flag.
        if !self.test_mode && average_load > self.params.up_thresh {
            self.consecutive_busy_samples = self.consecutive_busy_samples.saturating_add(1).min(64);
        } else {
            self.consecutive_busy_samples = 0;
        }
        let burst_length = strategy_burst_length.max(self.consecutive_busy_samples);

        if self.gpu_usage_fix.is_some() || self.gpu_frequency_fix.is_some() {
            self.usage_fix_cycle += 1;
            if self.performance_mode || self.usage_fix_cycle >= self.params.flush_every {
                if let Some(fix) = self.gpu_usage_fix.as_mut()
                    && let Err(err) = fix.set_usage_percent(average_load * 100.0)
                {
                    error!("GPU usage metrics fix write failed: {err}");
                }
                if let Some(fix) = self.gpu_frequency_fix.as_mut()
                    && let Err(err) = fix.update()
                {
                    error!("GPU frequency fix write failed: {err}");
                }
                self.usage_fix_cycle = 0;
            }
        }

        let temp = self.update_thermal_limit()?;
        if self.test_mode {
            return Ok(average_load);
        }
        let (next_target, next_status, should_apply_change) =
            compute_frequency_decision(FrequencyDecisionInputs {
                curr_freq: self.curr_freq,
                target_freq: self.target_freq,
                status: self.status,
                max_freq: self.max_freq(),
                requested_start: *self.requested_range.start(),
                performance_mode: self.performance_mode,
                average_load,
                burst_length,
                params: &self.params,
            });
        self.target_freq = next_target;
        self.status = next_status;

        if should_apply_change {
            debug!(
                "freq curr {} target {} temp {} load {:.2} status {}  burst_length {}, performance_mode {}",
                self.curr_freq,
                self.target_freq,
                temp,
                average_load,
                self.status,
                burst_length,
                self.performance_mode
            );
            self.gpu.change_freq(self.target_freq)?;
            self.status = 0;
            self.curr_freq = self.target_freq;
        }

        // Performance mode already flushes the overlays every iteration (see
        // above), so stretching the cycle by flush_every would only slow the
        // loop down 10x and delay thermal/D-Bus updates for no benefit.
        self.target_cycle_interval = self.params.adjustment_interval;

        Ok(average_load)
    }

    pub fn set_memory_fabric_profile(&self, perf_profile: u32) -> Result<()> {
        self.gpu.set_memory_fabric_profile(perf_profile)
    }

    pub fn apply_enable_performance_mode_command(&mut self, value: bool) {
        info!(
            "Performance mode {}",
            if value { "enabled" } else { "disabled" }
        );
        self.performance_mode = value;
        self.test_mode = false;
        self.requested_range = if value {
            self.params.allowed_frequency_range.clone()
        } else {
            self.startup_initial_range.clone()
        };
        info!(
            "Updated performance mode: {} range : {}..={}",
            self.performance_mode,
            self.requested_range.start(),
            self.requested_range.end()
        );
    }

    pub fn apply_fixed_frequency_command(&mut self, frequency: u32) -> Result<()> {
        if !self.params.allowed_frequency_range.contains(&frequency) {
            return Err(format!(
                "fixed frequency {} out of allowed range {}..={} MHz",
                frequency,
                *self.params.allowed_frequency_range.start(),
                *self.params.allowed_frequency_range.end()
            )
            .into());
        }

        info!(
            "Performance mode enabled with fixed frequency request: {}",
            frequency
        );
        self.performance_mode = true;
        self.test_mode = false;
        self.requested_range = (*self.startup_initial_range.start()).min(frequency)..=frequency;
        Ok(())
    }

    pub fn apply_parameters_command(
        &mut self,
        min_freq: u32,
        max_freq: u32,
        load_min: f64,
        load_max: f64,
        throttling_temp: u32,
        recovery_temp: u32,
    ) -> Result<()> {
        // Apply atomically: a bad load target or temperature must not leave a
        // partially-updated range behind.
        let saved_params = self.params.clone();
        let saved_range = self.requested_range.clone();
        let saved_perf_mode = self.performance_mode;
        let saved_test_mode = self.test_mode;
        let result = self
            .apply_range_command(min_freq, max_freq)
            .and_then(|()| self.apply_load_target_command(load_min, load_max))
            .and_then(|()| {
                self.apply_temperature_thresholds_command(throttling_temp, recovery_temp)
            });
        if result.is_err() {
            self.params = saved_params;
            self.requested_range = saved_range;
            self.performance_mode = saved_perf_mode;
            self.test_mode = saved_test_mode;
        }
        result
    }

    pub fn apply_range_command(&mut self, min: u32, max: u32) -> Result<()> {
        self.test_mode = false;
        let (allowed_min, allowed_max) = (
            *self.params.allowed_frequency_range.start(),
            *self.params.allowed_frequency_range.end(),
        );

        if min != 0 && !(allowed_min..=allowed_max).contains(&min) {
            return Err(format!(
                "min {} out of allowed range {}..={} MHz",
                min, allowed_min, allowed_max
            )
            .into());
        }

        if max != 0 && !(allowed_min..=allowed_max).contains(&max) {
            return Err(format!(
                "max {} out of allowed range {}..={} MHz",
                max, allowed_min, allowed_max
            )
            .into());
        }

        if min != 0 && max != 0 && min > max {
            return Err(format!("invalid range: min {} > max {}", min, max).into());
        }

        match (min, max) {
            (0, 0) => {
                info!("Frequency range reset: restored initial limits");
                self.performance_mode = false;
                self.requested_range = self.startup_initial_range.clone();
                info!(
                    "Updated range : {}..={}",
                    self.requested_range.start(),
                    self.requested_range.end()
                );
            }
            (0, ma) if self.params.allowed_frequency_range.contains(&ma) => {
                info!(
                    "Upper limit set to {} MHz, lower limit reset to initial value",
                    ma
                );
                self.performance_mode = false;
                // If the initial lower bound exceeds `ma`, lower it so the
                // resulting range stays valid instead of inverted.
                let min = (*self.startup_initial_range.start()).min(ma);
                self.requested_range = min..=ma;
                info!(
                    "Updated range : {}..={}",
                    self.requested_range.start(),
                    self.requested_range.end()
                );
            }
            (mi, 0) if self.params.allowed_frequency_range.contains(&mi) => {
                info!(
                    "Lower limit set to {} MHz, upper limit reset to initial value",
                    mi
                );
                self.performance_mode = false;
                // Likewise keep the upper bound at or above `mi`.
                let max = (*self.startup_initial_range.end()).max(mi);
                self.requested_range = mi..=max;
                info!(
                    "Updated range : {}..={}",
                    self.requested_range.start(),
                    self.requested_range.end()
                );
            }
            (mi, ma)
                if self.params.allowed_frequency_range.contains(&mi)
                    && self.params.allowed_frequency_range.contains(&ma) =>
            {
                info!("Frequency range set: min={} MHz, max={} MHz", mi, ma);
                self.performance_mode = false;
                self.requested_range = mi..=ma;
                info!(
                    "Updated range : {}..={}",
                    self.requested_range.start(),
                    self.requested_range.end()
                );
            }
            _ => unreachable!("range validation should have rejected invalid input"),
        }
        Ok(())
    }
    pub fn target_cycle_interval(&self) -> Duration {
        self.target_cycle_interval
    }
    pub fn apply_load_target_command(&mut self, min: f64, max: f64) -> Result<()> {
        if !min.is_finite() || !max.is_finite() {
            return Err("load target values must be finite numbers".into());
        }
        if !(0.0..=1.0).contains(&min) || !(0.0..=1.0).contains(&max) {
            return Err("load target values must be between 0.0 and 1.0".into());
        }
        if min > max {
            return Err("load target min cannot be greater than max".into());
        }

        self.params.down_thresh = min as f32;
        self.params.up_thresh = max as f32;
        info!(
            "Load target updated at runtime: min={:.2}, max={:.2}",
            min, max
        );
        Ok(())
    }

    pub fn apply_temperature_thresholds_command(
        &mut self,
        throttling: u32,
        recovery: u32,
    ) -> Result<()> {
        // Validate all inputs using the same bounds as config.toml
        // (`temperature.throttling` accepts 0..=110, where 0 disables).
        if throttling != 0 && !(1..=110).contains(&throttling) {
            return Err(
                "temperature throttling must be between 1 and 110 Celsius, or 0 to ignore".into(),
            );
        }
        // Determine the effective throttling temperature for validation
        let effective_throttling = if throttling != 0 {
            Some(throttling)
        } else {
            self.params.temperature.throttling_temp
        };

        if recovery != 0 && recovery >= effective_throttling.unwrap_or(0) {
            return Err(
                "temperature recovery must be lower than throttling, or 0 to ignore".into(),
            );
        }

        // Only modify after all validations pass

        if throttling != 0 {
            self.params.temperature.throttling_temp = effective_throttling;
        }
        if recovery != 0 {
            self.params.temperature.throttling_recovery_temp = Some(recovery);
        }

        info!(
            "Temperature thresholds updated at runtime: throttling={}C, recovery={}C",
            self.params.temperature.throttling_temp.unwrap_or(0),
            self.params
                .temperature
                .throttling_recovery_temp
                .unwrap_or(0)
        );
        Ok(())
    }

    pub fn apply_test_mode_command(&mut self, frequency: u32, voltage: u32) -> Result<()> {
        if !self.params.allowed_frequency_range.contains(&frequency)
            || frequency < self.gpu.min_freq
            || frequency > self.gpu.max_freq
        {
            return Err(format!(
                "test mode frequency {} outside allowed range {}..={} MHz",
                frequency, self.gpu.min_freq, self.gpu.max_freq
            )
            .into());
        }
        let (min_vol, max_vol) = self.gpu.safe_voltage_bounds();
        if !(min_vol..=max_vol).contains(&voltage) {
            return Err(format!(
                "test mode voltage {} outside safe voltage range {}..={} mV",
                voltage, min_vol, max_vol
            )
            .into());
        }
        self.gpu.change_freq_vol(frequency, voltage)?;
        self.test_mode = true;
        self.curr_freq = 0; // Force update when test disabled
        info!(
            "Test mode enabled with fixed frequency {} MHz and voltage {} mV",
            frequency, voltage
        );
        Ok(())
    }

    /// Run every cleanup step even when an earlier one fails, and return all
    /// failures to the caller instead of swallowing them into `Ok(())`.
    pub fn shutdown(&mut self) -> Result<()> {
        let usage_fix = self.gpu_usage_fix.as_mut().map_or(Ok(()), |fix| {
            fix.shutdown().map_err(|err| {
                AppError::from(format!("GPU usage metrics fix cleanup failed: {err}"))
            })
        });
        let frequency_fix = self.gpu_frequency_fix.as_mut().map_or(Ok(()), |fix| {
            fix.shutdown()
                .map_err(|err| AppError::from(format!("GPU frequency fix cleanup failed: {err}")))
        });
        let gpu = self
            .gpu
            .shutdown()
            .map_err(|err| AppError::from(format!("GPU frequency/voltage restore failed: {err}")));

        combine_results([usage_fix, frequency_fix, gpu])
    }

    pub fn performance_mode_enabled(&self) -> bool {
        self.performance_mode
    }

    pub fn startup_initial_range(&self) -> RangeInclusive<u32> {
        self.startup_initial_range.clone()
    }

    pub fn current_range(&self) -> (u32, u32) {
        (*self.requested_range.start(), *self.requested_range.end())
    }

    pub fn allowed_range(&self) -> (u32, u32) {
        (
            *self.params.allowed_frequency_range.start(),
            *self.params.allowed_frequency_range.end(),
        )
    }

    pub fn load_target(&self) -> (f64, f64) {
        (
            f64::from(self.params.down_thresh),
            f64::from(self.params.up_thresh),
        )
    }

    pub fn temperature_thresholds(&self) -> (Option<u32>, Option<u32>) {
        (
            self.params.temperature.throttling_temp,
            self.params.temperature.throttling_recovery_temp,
        )
    }

    fn max_freq(&self) -> u32 {
        self.thermal_limit.min(*self.requested_range.end())
    }

    fn update_thermal_limit(&mut self) -> Result<u32> {
        let temp = self.gpu.read_temperature()?;
        let thermal_limit = next_thermal_limit(
            self.thermal_limit,
            *self.params.allowed_frequency_range.start()..=*self.requested_range.end(),
            temp,
            &self.params,
        );
        if thermal_limit != self.thermal_limit {
            debug!("thermal limit {thermal_limit} MHz at temp {temp}");
            self.thermal_limit = thermal_limit;
        }

        Ok(temp)
    }
}

fn next_thermal_limit(
    thermal_limit: u32,
    range: RangeInclusive<u32>,
    temp: u32,
    params: &GovernorParams,
) -> u32 {
    let Some(throttling_temp) = params.temperature.throttling_temp else {
        return thermal_limit;
    };
    let max_freq = thermal_limit.min(*range.end());
    // Without an explicit recovery temperature, recover as soon as the GPU is
    // back at/below the throttling temperature instead of latching forever.
    let cooled_down = match params.temperature.throttling_recovery_temp {
        Some(recovery_temp) => temp < recovery_temp,
        None => temp <= throttling_temp,
    };
    if temp > throttling_temp {
        if max_freq > range.start().saturating_add(params.significant_change) {
            max_freq - params.significant_change
        } else {
            thermal_limit
        }
    } else if cooled_down {
        *params.allowed_frequency_range.end()
    } else {
        thermal_limit
    }
}

struct FrequencyDecisionInputs<'a> {
    curr_freq: u32,
    target_freq: u32,
    status: i16,
    max_freq: u32,
    requested_start: u32,
    performance_mode: bool,
    average_load: f32,
    burst_length: u32,
    params: &'a GovernorParams,
}

fn compute_frequency_decision(inputs: FrequencyDecisionInputs) -> (u32, i16, bool) {
    let FrequencyDecisionInputs {
        curr_freq,
        mut target_freq,
        mut status,
        max_freq,
        requested_start,
        performance_mode,
        average_load,
        burst_length,
        params,
    } = inputs;
    if performance_mode {
        target_freq = max_freq;
        return (target_freq, status, curr_freq != target_freq);
    }

    let burst = average_load >= 0.99
        || params
            .burst_samples
            .is_some_and(|burst_samples| burst_length >= burst_samples);
    // Ramp steps come from user config and can be huge; never overflow u32
    // (a wrapped down-step would clamp straight to max_freq).
    let down_events = params.down_events.max(1);
    if burst {
        target_freq = target_freq.saturating_add(params.burst_freq_step);
    } else {
        if average_load > params.up_thresh && status <= UP_EVENTS {
            // Count consecutive high-load samples; UP_EVENTS samples are
            // required before stepping up.
            status = status.saturating_add(1);
        } else if average_load < params.down_thresh && curr_freq > requested_start {
            status = status.saturating_sub(1);
        } else if status < 0 {
            status = status.saturating_add(1);
        } else if status > 0 {
            status = status.saturating_sub(1);
        }
        // Bound the counter: when a step is not applied (below
        // significant_change) status is not reset, and unbounded decrement
        // would eventually overflow i16.
        status = status.clamp(-down_events, UP_EVENTS);

        if status <= -down_events {
            target_freq = target_freq.saturating_sub(params.freq_step);
        } else if status >= UP_EVENTS {
            target_freq = target_freq.saturating_add(params.freq_step);
        }
    }

    target_freq = target_freq.clamp(requested_start.min(max_freq), max_freq);

    let hit_bounds = target_freq == requested_start || target_freq == max_freq;
    let big_change = curr_freq.abs_diff(target_freq) >= params.significant_change;

    let should_apply_change = curr_freq != target_freq && (burst || hit_bounds || big_change);
    (target_freq, status, should_apply_change)
}

#[cfg(test)]
mod tests {
    use super::{
        FrequencyDecisionInputs, Governor, UP_EVENTS, compute_frequency_decision, next_thermal_limit,
    };
    use crate::config::{GovernorParams, TemperatureConfig};
    use crate::gpu::test_support::{StubState, stub_gpu};
    use std::sync::{Arc, Mutex};

    fn governor_with_stub() -> (Governor, Arc<Mutex<StubState>>) {
        let (gpu, state) = stub_gpu(StubState {
            freq: 500,
            temp: 60,
            load: 0.5,
            ..Default::default()
        });
        let governor = Governor::new(sample_params(), gpu, None, None).unwrap();
        (governor, state)
    }

    fn sample_params() -> GovernorParams {
        GovernorParams {
            burst_freq_step: 50,
            freq_step: 10,
            allowed_frequency_range: 300..=1200,
            initial_frequency_range: 400..=1000,
            flush_every: 10,
            temperature: TemperatureConfig {
                throttling_temp: Some(85),
                throttling_recovery_temp: Some(80),
            },
            significant_change: 10,
            burst_samples: Some(3),
            up_thresh: 0.95,
            down_thresh: 0.80,
            down_events: 10,
            adjustment_interval: std::time::Duration::from_micros(20_000),
        }
    }

    #[test]
    fn range_wildcards_never_produce_an_inverted_range() {
        let (mut gov, _) = governor_with_stub();
        // Initial range is 400..=1000, allowed is 300..=1200.
        gov.apply_range_command(0, 350).unwrap();
        assert!(gov.current_range().0 <= gov.current_range().1);
        assert_eq!(gov.current_range().1, 350);

        gov.apply_range_command(0, 1200).unwrap();
        assert_eq!(gov.current_range(), (400, 1200));

        gov.apply_range_command(1100, 0).unwrap();
        assert!(gov.current_range().0 <= gov.current_range().1);
        assert_eq!(gov.current_range().0, 1100);

        gov.apply_range_command(0, 0).unwrap();
        assert_eq!(gov.current_range(), (400, 1000));
    }

    #[test]
    fn fixed_frequency_below_initial_start_does_not_invert_range() {
        let (mut gov, _) = governor_with_stub();
        gov.apply_fixed_frequency_command(350).unwrap();
        assert!(gov.performance_mode_enabled());
        assert!(gov.current_range().0 <= gov.current_range().1);
        assert_eq!(gov.current_range().1, 350);
    }

    #[test]
    fn apply_parameters_is_atomic_when_a_later_argument_is_invalid() {
        let (mut gov, _) = governor_with_stub();
        let before = (
            gov.current_range(),
            gov.load_target(),
            gov.temperature_thresholds(),
        );
        assert!(gov
            .apply_parameters_command(500, 900, 0.9, 0.1, 85, 80)
            .is_err());
        assert_eq!(
            (
                gov.current_range(),
                gov.load_target(),
                gov.temperature_thresholds(),
            ),
            before
        );
    }

    #[test]
    fn test_mode_rejects_frequency_and_voltage_outside_safe_bounds() {
        let (mut gov, state) = governor_with_stub();
        assert!(gov.apply_test_mode_command(200, 700).is_err());
        assert!(gov.apply_test_mode_command(2000, 700).is_err());
        assert!(gov.apply_test_mode_command(1000, 2000).is_err());
        assert!(state.lock().unwrap().changes.is_empty());
        gov.apply_test_mode_command(1000, 900).unwrap();
        assert_eq!(state.lock().unwrap().changes.last(), Some(&(1000, 900)));
    }

    #[test]
    fn burst_samples_triggers_burst_for_any_usage_method() {
        let mut p = sample_params();
        p.burst_samples = Some(3);
        p.burst_freq_step = 50;
        p.freq_step = 10;
        p.up_thresh = 0.6;
        p.down_thresh = 0.45;
        let (gpu, state) = stub_gpu(StubState {
            freq: 500,
            temp: 60,
            load: 0.9,
            burst_length: 0, // kernel / process usage strategies report 0
            ..Default::default()
        });
        let mut gov = Governor::new(p, gpu, None, None).unwrap();
        // First iteration applies the minimum target; then sustained high load
        // for 3 consecutive control iterations must enter burst mode.
        for _ in 0..5 {
            gov.run_iteration().unwrap();
        }
        let changes = &state.lock().unwrap().changes;
        assert!(changes.iter().any(|&(f, _)| f > 400 + 50), "expected burst step, got {changes:?}");
    }

    #[test]
    fn first_iteration_writes_when_fixed_range_equals_boot_clock() {
        let p = sample_params();
        // Fixed range 1000..=1000, governor just started (curr_freq 0): the target must be applied.
        let (target, _, should_apply) = compute_frequency_decision(FrequencyDecisionInputs {
            curr_freq: 0,
            target_freq: 300,
            status: 0,
            max_freq: 1000,
            requested_start: 1000,
            performance_mode: false,
            average_load: 0.5,
            burst_length: 0,
            params: &p,
        });
        assert_eq!(target, 1000);
        assert!(should_apply);
        // Had curr_freq been read from the clock file (already 1000), nothing would be written.
        let (_, _, should_apply) = compute_frequency_decision(FrequencyDecisionInputs {
            curr_freq: 1000,
            target_freq: 300,
            status: 0,
            max_freq: 1000,
            requested_start: 1000,
            performance_mode: false,
            average_load: 0.5,
            burst_length: 0,
            params: &p,
        });
        assert!(!should_apply);
    }

    #[test]
    fn run_iteration_decision_perf_mode_targets_max() {
        let p = sample_params();
        let (target, status, should_apply) = compute_frequency_decision(FrequencyDecisionInputs {
            curr_freq: 600,
            target_freq: 600,
            status: 0,
            max_freq: 1000,
            requested_start: 400,
            performance_mode: true,
            average_load: 0.1,
            burst_length: 0,
            params: &p,
        });

        assert_eq!(target, 1000);
        assert_eq!(status, 0);
        assert!(should_apply);
    }

    #[test]
    fn run_iteration_decision_burst_increases_target() {
        let p = sample_params();
        let (target, _status, should_apply) = compute_frequency_decision(FrequencyDecisionInputs {
            curr_freq: 600,
            target_freq: 600,
            status: 0,
            max_freq: 1000,
            requested_start: 400,
            performance_mode: false,
            average_load: 1.0,
            burst_length: 0,
            params: &p,
        });

        assert_eq!(target, 650);
        assert!(should_apply);
    }

    #[test]
    fn run_iteration_decision_down_events_reduce_target() {
        let p = sample_params();
        let (target, status, should_apply) = compute_frequency_decision(FrequencyDecisionInputs {
            curr_freq: 700,
            target_freq: 700,
            status: -9,
            max_freq: 1000,
            requested_start: 400,
            performance_mode: false,
            average_load: 0.2,
            burst_length: 0,
            params: &p,
        });

        assert_eq!(status, -10);
        assert_eq!(target, 690);
        assert!(should_apply);
    }

    #[test]
    fn run_iteration_decision_no_big_change_no_burst_no_apply() {
        let p = sample_params();
        let (target, status, should_apply) = compute_frequency_decision(FrequencyDecisionInputs {
            curr_freq: 700,
            target_freq: 700,
            status: 0,
            max_freq: 1000,
            requested_start: 400,
            performance_mode: false,
            average_load: 0.85,
            burst_length: 0,
            params: &p,
        });

        assert_eq!(target, 700);
        assert_eq!(status, 0);
        assert!(!should_apply);
    }

    #[test]
    fn up_step_requires_two_consecutive_high_load_samples() {
        let p = sample_params();
        let step = |status| {
            compute_frequency_decision(FrequencyDecisionInputs {
                curr_freq: 600,
                target_freq: 600,
                status,
                max_freq: 1000,
                requested_start: 400,
                performance_mode: false,
                average_load: 0.97,
                burst_length: 0,
                params: &p,
            })
        };
        // First high-load sample only counts; second reaches the threshold.
        assert_eq!(step(0), (600, 1, false));
        assert_eq!(step(1), (610, 2, true));
    }

    #[test]
    fn huge_ramp_steps_saturate_instead_of_wrapping() {
        let mut p = sample_params();
        p.burst_freq_step = u32::MAX;
        p.freq_step = u32::MAX;

        let (target, _, _) = compute_frequency_decision(FrequencyDecisionInputs {
            curr_freq: 600,
            target_freq: 600,
            status: 0,
            max_freq: 1000,
            requested_start: 400,
            performance_mode: false,
            average_load: 1.0,
            burst_length: 0,
            params: &p,
        });
        assert_eq!(target, 1000, "burst overflow must clamp to max_freq");

        let (target, _, _) = compute_frequency_decision(FrequencyDecisionInputs {
            curr_freq: 600,
            target_freq: 600,
            status: -10,
            max_freq: 1000,
            requested_start: 400,
            performance_mode: false,
            average_load: 0.2,
            burst_length: 0,
            params: &p,
        });
        assert_eq!(
            target, 400,
            "down-step underflow must clamp to requested_start"
        );
    }

    #[test]
    fn status_is_bounded_so_unapplied_steps_cannot_drift() {
        let p = sample_params();
        let (_, status, _) = compute_frequency_decision(FrequencyDecisionInputs {
            curr_freq: 700,
            target_freq: 700,
            status: i16::MIN,
            max_freq: 1000,
            requested_start: 400,
            performance_mode: false,
            average_load: 0.2,
            burst_length: 0,
            params: &p,
        });
        assert_eq!(status, -p.down_events);

        let (_, status, _) = compute_frequency_decision(FrequencyDecisionInputs {
            curr_freq: 700,
            target_freq: 700,
            status: i16::MAX,
            max_freq: 1000,
            requested_start: 400,
            performance_mode: false,
            average_load: 0.97,
            burst_length: 0,
            params: &p,
        });
        assert_eq!(status, UP_EVENTS);
    }

    #[test]
    fn thermal_limit_recovers_without_recovery_temp_once_cool() {
        let mut p = sample_params();
        p.temperature.throttling_recovery_temp = None;

        // Throttled to 900, still above throttling temp: no recovery.
        assert_eq!(next_thermal_limit(900, 300..=1000, 86, &p), 890);
        // Back at the throttling temperature: recover (no hysteresis configured).
        assert_eq!(next_thermal_limit(900, 300..=1000, 85, &p), 1200);
    }

    #[test]
    fn thermal_limit_drops_below_the_current_maximum_when_too_hot() {
        let p = sample_params();

        assert_eq!(next_thermal_limit(1200, 300..=1000, 86, &p), 990);
        assert_eq!(next_thermal_limit(990, 300..=1000, 86, &p), 980);
    }

    #[test]
    fn thermal_limit_stops_above_the_lowest_clock() {
        let p = sample_params();

        assert_eq!(next_thermal_limit(310, 300..=1000, 86, &p), 310);
    }

    #[test]
    fn thermal_limit_does_not_overflow_with_huge_significant_change() {
        let mut p = sample_params();
        p.significant_change = u32::MAX;

        assert_eq!(next_thermal_limit(1200, 300..=1000, 86, &p), 1200);
    }

    #[test]
    fn thermal_limit_holds_between_recovery_and_throttling() {
        let p = sample_params();

        assert_eq!(next_thermal_limit(900, 300..=1000, 82, &p), 900);
    }

    #[test]
    fn thermal_limit_lifts_once_cooled_to_recovery() {
        let p = sample_params();

        assert_eq!(next_thermal_limit(900, 300..=1000, 79, &p), 1200);
    }

    #[test]
    fn thermal_limit_stays_lifted_while_warm_so_a_raised_request_applies() {
        let p = sample_params();

        let limit = next_thermal_limit(1200, 300..=800, 82, &p);

        assert_eq!(limit.min(1000), 1000);
    }
}
