use crate::app_error::{AppError, Result};
use crate::config::{GpuSetMethod, GpuTempRead, GpuUsageMethod};
use cyan_skillfish_governor_smu::Bc250Smu;
use libdrm_amdgpu_sys::{AMDGPU::DeviceHandle, PCI::BUS_INFO};
use log::{debug, error, info, warn};

use std::{
    collections::BTreeMap, fs::File, io::Error as IoError, path::PathBuf, sync::Arc, time::Duration,
};

#[path = "gpu/kernel_freq_strategy.rs"]
mod kernel_freq_strategy;
use kernel_freq_strategy::KernelFreqStrategy;
#[path = "gpu/kernel_usage_strategy.rs"]
mod kernel_usage_strategy;
use kernel_usage_strategy::KernelUsageStrategy;
#[path = "gpu/process_usage_strategy.rs"]
mod process_usage_strategy;
use process_usage_strategy::ProcessUsageStrategy;
#[path = "gpu/sysfs_temp_strategy.rs"]
mod sysfs_temp_strategy;
use sysfs_temp_strategy::SysfsTempStrategy;

pub const SMU_BDF: &str = "0000:00:00.0";

trait FreqStrategy: Send {
    fn change_freq(&mut self, freq: u32, vol: u32) -> Result<()>;
    fn get_freq(&self) -> Result<u32>;
    
    fn shutdown(&mut self) -> Result<()> {
        Ok(())
    }
    fn clamp_safe_points(&self, safe_points: BTreeMap<u32, u32>) -> Result<BTreeMap<u32, u32>> {
        Ok(safe_points)
    }
}

trait MemoryFabricStrategy: Send {
    fn set_memory_fabric_profile(&self, perf_profile: u32) -> Result<()>;
}
trait UsageStrategy: Send {
    fn poll_and_get_load(&mut self) -> Result<(f32, u32)>;
}

trait TempStrategy: Send {
    fn read_temperature(&mut self) -> Result<u32>;
}

struct DrmTempStrategy {
    dev_handle: DeviceHandle,
}

impl TempStrategy for DrmTempStrategy {
    fn read_temperature(&mut self) -> Result<u32> {
        let temp = self
            .dev_handle
            .sensor_info(libdrm_amdgpu_sys::AMDGPU::SENSOR_INFO::SENSOR_TYPE::GPU_TEMP)
            .map_err(|errno| {
                let error = IoError::from_raw_os_error(errno);
                IoError::new(
                    error.kind(),
                    format!("failed to read GPU temperature through DRM sensor ioctl: {error}"),
                )
            })?;
        Ok(temp / 1000)
    }
}

pub struct Gpu {
    temp_strategy: Box<dyn TempStrategy + Send>,
    pub min_freq: u32,
    pub max_freq: u32,
    freq_strategy: Box<dyn FreqStrategy + Send>,
    memory_fabric_strategy: Box<dyn MemoryFabricStrategy + Send>,
    usage_strategy: Box<dyn UsageStrategy + Send>,
    safe_points: BTreeMap<u32, u32>,
    location: BUS_INFO,
    smu: Option<Arc<Bc250Smu>>,
}

impl Gpu {
    pub fn new(
        safe_points: BTreeMap<u32, u32>,
        gpu_set_method: GpuSetMethod,
        gpu_usage_method: GpuUsageMethod,
        gpu_temp_read: GpuTempRead,
        sampling_interval: Duration,
        enable_memory_fabric: bool,
    ) -> Result<Gpu> {
        let location = BUS_INFO {
            domain: 0,
            bus: 1,
            dev: 0,
            func: 0,
        };
        validate_device_identity(&location)?;
        info!(
            "GPU usage method: {} set method: {} temperature read: {}",
            gpu_usage_method.as_config_value(),
            gpu_set_method.as_config_value(),
            gpu_temp_read.as_config_value()
        );

        let smu = match gpu_set_method {
            GpuSetMethod::Smu => {
                let smu = Arc::new(Bc250Smu::new(SMU_BDF, true, true, 500)?);
                smu.check_test_message()?;
                info!("SMU communication verified");
                smu.set_gpu_max_temperature(80)?;
                smu.unforce_gfx_freq()?;
                smu.unforce_gfx_vid()?;
                Some(smu)
            }
            GpuSetMethod::Kernel => None,
        };

        let freq_strategy: Box<dyn FreqStrategy + Send> = match gpu_set_method {
            GpuSetMethod::Smu => Box::new(SmuFreqStrategy {
                smu: smu
                    .as_ref()
                    .expect("smu present for Smu set method")
                    .clone(),
                // Both were unforced above before this strategy existed.
                freq_forced: false,
                vid_forced: false,
            }),
            GpuSetMethod::Kernel => {
                Box::new(KernelFreqStrategy::new(location.get_drm_render_path()?)?)
            }
        };

        let memory_fabric_strategy: Box<dyn MemoryFabricStrategy + Send> = if enable_memory_fabric {
            Box::new(MemoryFabricSmuStrategy::new()?)
        } else {
            Box::new(EmptyMemoryFabricStrategy {})
        };

        let safe_points = freq_strategy.clamp_safe_points(safe_points)?;

        let usage_strategy: Box<dyn UsageStrategy + Send> = match gpu_usage_method {
            GpuUsageMethod::BusyFlag => Box::new(BusyFlagUsageStrategy::new(
                location.get_drm_render_path()?,
                sampling_interval,
            )?),
            GpuUsageMethod::Process => Box::new(ProcessUsageStrategy {
                render_node_path: location.get_drm_render_path()?,
                prev_gfx_time: None,
                prev_time: None,
            }),
            GpuUsageMethod::Kernel => {
                Box::new(KernelUsageStrategy::new(location.get_drm_render_path()?)?)
            }
        };

        Ok(Gpu {
            smu,
            temp_strategy: init_temp_strategy(gpu_temp_read, &location)?,
            min_freq: *safe_points
                .first_key_value()
                .ok_or_else(|| IoError::other("safe_points cannot be empty"))?
                .0,
            max_freq: *safe_points
                .last_key_value()
                .ok_or_else(|| IoError::other("safe_points cannot be empty"))?
                .0,
            freq_strategy,
            memory_fabric_strategy,
            usage_strategy,
            safe_points,
            location,
        })
    }

    pub fn get_sysfs_path(&self) -> PathBuf {
        self.location.get_sysfs_path()
    }

    pub fn safe_voltage_bounds(&self) -> (u32, u32) {
        let mut voltages = self.safe_points.values().copied();
        let min = voltages.next().unwrap_or(0);
        let max = voltages.last().unwrap_or(min);
        (min, max)
    }

    pub fn smu(&self) -> Option<Arc<Bc250Smu>> {
        self.smu.clone()
    }

    pub fn poll_and_get_load(&mut self) -> Result<(f32, u32)> {
        self.usage_strategy.poll_and_get_load()
    }

    pub fn read_temperature(&mut self) -> Result<u32> {
        self.temp_strategy.read_temperature()
    }

    pub fn change_freq(&mut self, freq: u32) -> Result<()> {
        let vol = voltage_for_freq(&self.safe_points, freq)?;
        self.freq_strategy.change_freq(freq, vol)
    }

    pub fn change_freq_vol(&mut self, freq: u32, vol: u32) -> Result<()> {
        self.freq_strategy.change_freq(freq, vol)
    }

    pub fn get_freq(&self) -> Result<u32> {
        self.freq_strategy.get_freq()
    }

    pub fn set_memory_fabric_profile(&self, perf_profile: u32) -> Result<()> {
        self.memory_fabric_strategy
            .set_memory_fabric_profile(perf_profile)
    }

    pub fn shutdown(&mut self) -> Result<()> {
        self.freq_strategy.shutdown()
    }
}

fn voltage_for_freq(safe_points: &BTreeMap<u32, u32>, freq: u32) -> Result<u32> {
    let mut prev_point: Option<(u32, u32)> = None;

    for (&next_freq, &next_vol) in safe_points {
        if next_freq == freq {
            return Ok(next_vol);
        }

        if next_freq > freq {
            let vol = match prev_point {
                Some((prev_freq, prev_vol)) => {
                    let freq_span = next_freq - prev_freq;
                    let freq_offset = freq - prev_freq;
                    let vol_delta = next_vol - prev_vol;
                    prev_vol + (vol_delta * freq_offset) / freq_span
                }
                None => {
                    return Err(
                        IoError::other("tried to set a frequency below min safe point").into(),
                    );
                }
            };

            return Ok(vol);
        }

        prev_point = Some((next_freq, next_vol));
    }

    Err(IoError::other("tried to set a frequency beyond max safe point").into())
}

const EXPECTED_VENDOR_ID: &str = "0x1002";
const EXPECTED_DEVICE_ID: &str = "0x13fe";
fn validate_device_identity(location: &BUS_INFO) -> Result<()> {
    let sysfs_path = location.get_sysfs_path();
    let vendor_path = sysfs_path.join("vendor");
    let vendor = std::fs::read_to_string(&vendor_path).map_err(|error| {
        IoError::new(
            error.kind(),
            format!(
                "failed to read GPU vendor ID from sysfs file '{}': {error}",
                vendor_path.display()
            ),
        )
    })?;
    let device_path = sysfs_path.join("device");
    let device = std::fs::read_to_string(&device_path).map_err(|error| {
        IoError::new(
            error.kind(),
            format!(
                "failed to read GPU device ID from sysfs file '{}': {error}",
                device_path.display()
            ),
        )
    })?;

    if vendor.trim() == EXPECTED_VENDOR_ID && device.trim() == EXPECTED_DEVICE_ID {
        return Ok(());
    }

    Err(AppError::from(
        "Cyan Skillfish GPU not found at expected PCI bus location",
    ))
}

fn init_temp_strategy(
    gpu_temp_read: GpuTempRead,
    location: &BUS_INFO,
) -> Result<Box<dyn TempStrategy + Send>> {
    if let GpuTempRead::Sysfs = gpu_temp_read {
        match SysfsTempStrategy::probe(&location.get_sysfs_path(), location.get_drm_render_path()?)
        {
            Ok(strategy) => {
                info!("reading GPU temperature from {}", strategy.path().display());
                return Ok(Box::new(strategy));
            }
            Err(e) => warn!(
                "gpu-usage.temp-read = \"sysfs\" is not usable: {e}; using the DRM ioctl instead"
            ),
        }
    }

    Ok(Box::new(DrmTempStrategy {
        dev_handle: init_device_handle(location.get_drm_render_path()?)?,
    }))
}

fn init_device_handle(render_path: PathBuf) -> Result<DeviceHandle> {
    let card = File::open(&render_path).map_err(|error| {
        IoError::new(
            error.kind(),
            format!(
                "failed to open DRM render node '{}' for GPU temperature read: {error}",
                render_path.display()
            ),
        )
    })?;
    let (dev_handle, _, _) = DeviceHandle::init_with_fd(&card).map_err(|error| {
        IoError::other(format!(
            "failed to initialize DRM render node '{}' for GPU temperature read: {error}",
            render_path.display()
        ))
    })?;
    Ok(dev_handle)
}

struct MemoryFabricSmuStrategy {
    smu: Bc250Smu,
}



impl MemoryFabricSmuStrategy {
    fn new() -> Result<Self> {
        let smu = Bc250Smu::new("0000:00:00.0", true, true, 500)?;
        smu.check_test_message()?;
        info!("SMU communication verified");
        smu.set_gpu_max_temperature(80)?;
        smu.unforce_gfx_freq()?;
        smu.unforce_gfx_vid()?;
        Ok(Self { smu })
    }
}

struct EmptyMemoryFabricStrategy {}
impl MemoryFabricStrategy  for EmptyMemoryFabricStrategy {
 fn set_memory_fabric_profile(&self, perf_profile: u32) -> Result<()> {   
        warn!("Don't set memory fabric performance profile to {perf_profile}");
        Ok(())
    }
}

impl MemoryFabricStrategy  for MemoryFabricSmuStrategy {
 fn set_memory_fabric_profile(&self, perf_profile: u32) -> Result<()> {
        self.smu.q3_set_perf_profile_index(perf_profile)?;
        debug!("SMU set memory fabric performance profile to {perf_profile}");
        Ok(())
    }
}

struct SmuFreqStrategy {
    smu: Arc<Bc250Smu>,
    freq_forced: bool,
    vid_forced: bool,
}

/// Release a forced (clock, voltage) pair back to SMU automatic control.
///
/// Order matters: the clock is unforced first, and voltage stays forced while
/// the clock is still forced so the forced clock never runs on an automatic VID.
/// If the clock was never forced, releasing voltage needs no clock unforce at
/// all (which firmware may reject with a status error). State flags make the
/// call idempotent and let retries resume the failed step.
fn unforce_pair(
    freq_forced: &mut bool,
    vid_forced: &mut bool,
    mut unforce_freq: impl FnMut() -> Result<()>,
    mut unforce_vid: impl FnMut() -> Result<()>,
) -> Result<()> {
    if *freq_forced {
        unforce_freq().map_err(|err| {
            AppError::from(format!(
                "failed to unforce GPU frequency ({err}); GPU voltage kept forced so the forced clock keeps a matching voltage"
            ))
        })?;
        *freq_forced = false;
    }

    if *vid_forced && !*freq_forced {
        unforce_vid().map_err(|err| {
            AppError::from(format!(
                "failed to unforce GPU voltage ({err}); GPU frequency is unfixed but voltage remains forced"
            ))
        })?;
        *vid_forced = false;
    }

    Ok(())
}


impl FreqStrategy for SmuFreqStrategy {
    fn change_freq(&mut self, freq: u32, vol: u32) -> Result<()> {
        // Track each command as it succeeds so a partial failure still
        // triggers exactly the unforces needed on shutdown.
        self.smu.force_gfx_vid(vol)?;
        self.vid_forced = true;
        self.smu.force_gfx_freq(freq)?;
        self.freq_forced = true;
        debug!("SMU set frequency to {} MHz with voltage {} mV", freq, vol);
        Ok(())
    }

    fn get_freq(&self) -> Result<u32> {
        Ok(self.smu.get_gfx_frequency()?)
    }

   

    fn shutdown(&mut self) -> Result<()> {
        unforce_pair(
            &mut self.freq_forced,
            &mut self.vid_forced,
            || self.smu.unforce_gfx_freq().map_err(AppError::from),
            || self.smu.unforce_gfx_vid().map_err(AppError::from),
        )
    }
}

impl Drop for SmuFreqStrategy {
    fn drop(&mut self) {
        if let Err(err) = self.shutdown() {
            error!("GPU frequency/voltage unforce failed during drop cleanup: {err}");
        }
    }
}

struct BusyFlagUsageStrategy {
    dev_handle: DeviceHandle,
    samples: u64,
    sampling_interval: Duration,
}

impl BusyFlagUsageStrategy {
    fn new(render_path: PathBuf, sampling_interval: Duration) -> Result<Self> {
        Ok(Self {
            dev_handle: init_device_handle(render_path)?,
            samples: 0,
            sampling_interval,
        })
    }
}
// cyan_skillfish.gfx1013.mmGRBM_STATUS
const GRBM_STATUS_REG: u32 = 0x2004;
// cyan_skillfish.gfx1013.mmGRBM_STATUS.GUI_ACTIVE
const GPU_ACTIVE_BIT: u8 = 31;
impl UsageStrategy for BusyFlagUsageStrategy {
    fn poll_and_get_load(&mut self) -> Result<(f32, u32)> {
        for i in 0..64 {
            let res = self
                .dev_handle
                .read_mm_registers(GRBM_STATUS_REG)
                .map_err(|errno| {
                    let error = IoError::from_raw_os_error(errno);
                    IoError::new(
                        error.kind(),
                        format!(
                            "failed to read GPU busy status from DRM register 0x{GRBM_STATUS_REG:x}: {error}"
                        ),
                    )
                })?;
            let gpu_busy = (res & (1 << GPU_ACTIVE_BIT)) > 0;

            self.samples <<= 1;
            if gpu_busy {
                self.samples |= 1;
            }
            if i < 63 {
                std::thread::sleep(self.sampling_interval);
            }
        }

        let average_load = (self.samples.count_ones() as f32) / 64.0;
        let burst_length = (!self.samples).trailing_zeros();
        Ok((average_load, burst_length))
    }
}

/// Hardware-free GPU double for unit-testing the governor state machine.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    #[derive(Default, Debug)]
    pub(crate) struct StubState {
        pub(crate) freq: u32,
        pub(crate) temp: u32,
        pub(crate) load: f32,
        pub(crate) burst_length: u32,
        pub(crate) changes: Vec<(u32, u32)>,
        pub(crate) shutdown_calls: usize,
    }

    struct StubFreq {
        state: Arc<Mutex<StubState>>,
    }
    impl FreqStrategy for StubFreq {
        fn change_freq(&mut self, freq: u32, vol: u32) -> Result<()> {
            let mut s = self.state.lock().unwrap();
            s.freq = freq;
            s.changes.push((freq, vol));
            Ok(())
        }
        fn shutdown(&mut self) -> Result<()> {
            self.state.lock().unwrap().shutdown_calls += 1;
            Ok(())
        }
        fn get_freq(&self) -> Result<u32> {
            Ok(self.state.lock().unwrap().freq)
        }
        fn clamp_safe_points(&self, safe_points: BTreeMap<u32, u32>) -> Result<BTreeMap<u32, u32>> {
            Ok(safe_points)
        }
    }

    struct StubUsage {
        state: Arc<Mutex<StubState>>,
    }
    impl UsageStrategy for StubUsage {
        fn poll_and_get_load(&mut self) -> Result<(f32, u32)> {
            let s = self.state.lock().unwrap();
            Ok((s.load, s.burst_length))
        }
    }

    struct StubTemp {
        state: Arc<Mutex<StubState>>,
    }
    impl TempStrategy for StubTemp {
        fn read_temperature(&mut self) -> Result<u32> {
            Ok(self.state.lock().unwrap().temp)
        }
    }

    pub(crate) fn stub_gpu(initial_state: StubState) -> (Gpu, Arc<Mutex<StubState>>) {
        let state = Arc::new(Mutex::new(initial_state));
        let mut safe_points = BTreeMap::new();
        safe_points.insert(300, 700);
        safe_points.insert(1200, 1085);
        let gpu = Gpu {
            temp_strategy: Box::new(StubTemp {
                state: state.clone(),
            }),
            min_freq: 300,
            max_freq: 1200,
            freq_strategy: Box::new(StubFreq {
                state: state.clone(),
            }),
            usage_strategy: Box::new(StubUsage {
                state: state.clone(),
            }),
            safe_points,
            location: BUS_INFO {
                domain: 0,
                bus: 1,
                dev: 0,
                func: 0,
            },
            smu: None,
        };
        (gpu, state)
    }
}

#[cfg(test)]
mod tests {
    use super::{AppError, Result, unforce_pair, voltage_for_freq};
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    #[test]
    fn unforce_pair_unfroces_clock_then_voltage_and_is_idempotent() {
        let calls = RefCell::new(Vec::new());
        let (mut freq_forced, mut vid_forced) = (true, true);

        unforce_pair(
            &mut freq_forced,
            &mut vid_forced,
            || {
                calls.borrow_mut().push("freq");
                Ok(())
            },
            || {
                calls.borrow_mut().push("vid");
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(&*calls.borrow(), &["freq", "vid"]);
        assert!(!freq_forced && !vid_forced);

        // Second shutdown (or drop backstop) must not send more SMU commands.
        unforce_pair(
            &mut freq_forced,
            &mut vid_forced,
            || -> Result<()> {
                calls.borrow_mut().push("unexpected freq");
                Ok(())
            },
            || -> Result<()> {
                calls.borrow_mut().push("unexpected vid");
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(&*calls.borrow(), &["freq", "vid"]);
    }

    #[test]
    fn unforce_pair_keeps_voltage_forced_when_clock_unforce_fails() {
        let calls = RefCell::new(Vec::new());
        let (mut freq_forced, mut vid_forced) = (true, true);

        let err = unforce_pair(
            &mut freq_forced,
            &mut vid_forced,
            || {
                calls.borrow_mut().push("freq");
                Err(AppError::from("clock rejected"))
            },
            || {
                calls.borrow_mut().push("vid");
                Ok(())
            },
        )
        .unwrap_err();

        assert_eq!(
            &*calls.borrow(),
            &["freq"],
            "voltage unforce must not run on a forced clock"
        );
        assert!(freq_forced && vid_forced);
        assert!(err.to_string().contains("clock rejected"));
        assert!(err.to_string().contains("voltage kept forced"));

        // Retry only needs to redo the failed clock unforce, then release voltage.
        unforce_pair(
            &mut freq_forced,
            &mut vid_forced,
            || {
                calls.borrow_mut().push("freq");
                Ok(())
            },
            || {
                calls.borrow_mut().push("vid");
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(&*calls.borrow(), &["freq", "freq", "vid"]);
        assert!(!freq_forced && !vid_forced);
    }

    #[test]
    fn unforce_pair_reports_voltage_failure_after_clock_released_and_can_retry() {
        let mut vid_attempts = 0;
        let (mut freq_forced, mut vid_forced) = (true, true);

        let err = unforce_pair(
            &mut freq_forced,
            &mut vid_forced,
            || Ok(()),
            || {
                vid_attempts += 1;
                Err(AppError::from("vid busy"))
            },
        )
        .unwrap_err();

        assert_eq!(vid_attempts, 1);
        assert!(!freq_forced && vid_forced);
        assert!(err.to_string().contains("vid busy"));
        assert!(err.to_string().contains("voltage remains forced"));

        // Frequency unforce is skipped on retry; only voltage is retried.
        unforce_pair(
            &mut freq_forced,
            &mut vid_forced,
            || -> Result<()> { Err(AppError::from("must not unforce freq again")) },
            || {
                vid_attempts += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(vid_attempts, 2);
        assert!(!freq_forced && !vid_forced);
    }

    #[test]
    fn unforce_pair_releases_voltage_without_unforcing_an_unforced_clock() {
        let calls = RefCell::new(Vec::new());
        let (mut freq_forced, mut vid_forced) = (false, true);

        unforce_pair(
            &mut freq_forced,
            &mut vid_forced,
            || -> Result<()> {
                calls.borrow_mut().push("unexpected freq");
                Ok(())
            },
            || {
                calls.borrow_mut().push("vid");
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(&*calls.borrow(), &["vid"]);
        assert!(!freq_forced && !vid_forced);

        // Nothing forced at all: no SMU command should be sent.
        unforce_pair(
            &mut freq_forced,
            &mut vid_forced,
            || -> Result<()> {
                calls.borrow_mut().push("unexpected freq");
                Ok(())
            },
            || -> Result<()> {
                calls.borrow_mut().push("unexpected vid");
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(&*calls.borrow(), &["vid"]);
    }

    #[test]
    fn voltage_for_freq_interpolates_between_safe_points() {
        let safe_points = BTreeMap::from([(800, 700), (950, 850), (1000, 900)]);

        assert_eq!(voltage_for_freq(&safe_points, 900).unwrap(), 800);
    }
    #[test]
    fn voltage_for_freq_use_safe_points() {
        let safe_points = BTreeMap::from([(800, 700), (950, 850), (1000, 900)]);

        assert_eq!(voltage_for_freq(&safe_points, 950).unwrap(), 850);
    }

    #[test]
    fn voltage_for_freq_rejects_frequency_below_min_safe_point() {
        let safe_points = BTreeMap::from([(800, 700), (950, 850), (1000, 900)]);

        assert!(voltage_for_freq(&safe_points, 750).is_err());
    }

    #[test]
    fn voltage_for_freq_rejects_frequency_above_max_safe_point() {
        let safe_points = BTreeMap::from([(800, 700), (1000, 900)]);

        assert!(voltage_for_freq(&safe_points, 1100).is_err());
    }
}
