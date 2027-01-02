use crate::bind_overlay::BindOverlay;
use log::{debug, trace};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
};

const METRICS_FNAME: &str = "gpu_metrics";
const PATCHED_METRICS_PATH: &str = "/dev/shm/patched_gpu_metrics";

pub struct GpuUsageFix {
    real_file: File,
    real_metrics_path: PathBuf,
    overlay: BindOverlay,
    usage_offset: usize,
    // Scratch buffer sized to the kernel-reported structure_size, reused
    // across updates instead of allocating (and zero-padding) 128 bytes anew.
    raw: Vec<u8>,
}

/// Byte offset of `average_gfx_activity` (u16 percent) per gpu_metrics
/// (format_revision, content_revision), from the libdrm_amdgpu_sys bindings.
/// The BC250's Cyan Skillfish reports (2, 2) -> 0x1C, verified on hardware.
fn usage_offset_for_revision(format_revision: u8, content_revision: u8) -> Option<usize> {
    match (format_revision, content_revision) {
        (1, 0) => Some(0x1C),
        (1, 1..=3) => Some(0x10),
        (1, 4..=5) => Some(0x0C),
        (2, 0) => Some(0x28),
        (2, 1..=4) => Some(0x1C),
        (3, 0) => Some(0x2A),
        _ => None,
    }
}

/// Parse the metrics_table_header prefix: structure_size (u16 LE at 0..2),
/// then format_revision and content_revision. Returns
/// `(structure_size, usage_offset)`.
fn parse_metrics_header(header: &[u8]) -> Option<(usize, usize)> {
    let [lo, hi, format_revision, content_revision] = match header {
        [lo, hi, format_revision, content_revision, ..] => {
            [*lo, *hi, *format_revision, *content_revision]
        }
        _ => return None,
    };
    let structure_size = u16::from_le_bytes([lo, hi]) as usize;
    let usage_offset = usage_offset_for_revision(format_revision, content_revision)?;
    if structure_size < usage_offset + 2 {
        return None;
    }
    Some((structure_size, usage_offset))
}

/// Convert a percent load (0..=100, as passed by the governor) to the
/// `average_gfx_activity` u16. The kernel reports this field in centi-percent
/// (10000 = 100.00% full load, verified against `gpu_busy_percent` on BC250),
/// so scale the percentage by 100. Non-finite input becomes 0 rather than
/// propagating NaN into the metrics table.
fn percent_to_u16(percent: f32) -> u16 {
    if !percent.is_finite() {
        return 0;
    }
    (percent * 100.0).clamp(0.0, 10_000.0).round() as u16
}

impl GpuUsageFix {
    pub fn start(path: PathBuf) -> io::Result<Self> {
        debug!("Searching {} file at {path:?}", METRICS_FNAME);
        let real_metrics_path_buf = path.join(METRICS_FNAME);
        let real_metrics_path = real_metrics_path_buf
            .as_path()
            .to_str()
            .ok_or_else(|| io::Error::other("metrics path contains invalid UTF-8"))?;

        BindOverlay::unmount_stale(real_metrics_path).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "failed to clear a stale bind overlay at '{}': {error}",
                    real_metrics_path_buf.display()
                ),
            )
        })?;

        trace!("Opening real metrics: {real_metrics_path}");
        let mut real_file = OpenOptions::new()
            .read(true)
            .open(&real_metrics_path_buf)
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "failed to open GPU metrics sysfs file '{}': {error}",
                        real_metrics_path_buf.display()
                    ),
                )
            })?;

        let seek_err = |error: io::Error| {
            io::Error::new(
                error.kind(),
                format!(
                    "failed to seek GPU metrics sysfs file '{}': {error}",
                    real_metrics_path_buf.display()
                ),
            )
        };
        let read_err = |error: io::Error| {
            io::Error::new(
                error.kind(),
                format!(
                    "failed to read GPU metrics sysfs file '{}': {error}",
                    real_metrics_path_buf.display()
                ),
            )
        };

        // The table size and the usage field offset both depend on the
        // kernel's gpu_metrics revision; read the header first (u16
        // structure_size, then format/content revisions) instead of
        // assuming a fixed 128-byte v1_0-shaped blob.
        real_file.seek(SeekFrom::Start(0)).map_err(seek_err)?;
        let mut header = [0u8; 4];
        real_file.read_exact(&mut header).map_err(read_err)?;
        let (structure_size, usage_offset) = parse_metrics_header(&header).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unrecognized GPU metrics header {:?} in '{}'",
                    header,
                    real_metrics_path_buf.display()
                ),
            )
        })?;

        let mut raw = vec![0u8; structure_size];
        real_file.seek(SeekFrom::Start(0)).map_err(seek_err)?;
        real_file.read_exact(&mut raw).map_err(read_err)?;

        let overlay = BindOverlay::create(PATCHED_METRICS_PATH, real_metrics_path, &raw)?;

        Ok(Self {
            real_file,
            real_metrics_path: real_metrics_path_buf,
            overlay,
            usage_offset,
            raw,
        })
    }

    pub fn set_usage_percent(&mut self, percent: f32) -> io::Result<()> {
        trace!("Set usage percent: {percent:.2}");

        let clamped = percent_to_u16(percent);

        self.real_file.seek(SeekFrom::Start(0)).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "failed to seek GPU metrics sysfs file '{}': {error}",
                    self.real_metrics_path.display()
                ),
            )
        })?;
        self.real_file.read_exact(&mut self.raw).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "failed to read GPU metrics sysfs file '{}': {error}",
                    self.real_metrics_path.display()
                ),
            )
        })?;

        self.raw[self.usage_offset] = (clamped & 0x00FF) as u8;
        self.raw[self.usage_offset + 1] = (clamped >> 8) as u8;

        self.overlay.replace(&self.raw)?;

        Ok(())
    }

    pub fn shutdown(&mut self) -> io::Result<()> {
        self.overlay.shutdown()
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_metrics_header, percent_to_u16, usage_offset_for_revision};

    #[test]
    fn bc250_revision_maps_to_offset_0x1c() {
        // Cyan Skillfish (BC250) reports format 2, content 2 (verified on device).
        assert_eq!(usage_offset_for_revision(2, 2), Some(0x1C));
        assert_eq!(usage_offset_for_revision(1, 0), Some(0x1C));
        assert_eq!(usage_offset_for_revision(1, 3), Some(0x10));
        assert_eq!(usage_offset_for_revision(1, 4), Some(0x0C));
        assert_eq!(usage_offset_for_revision(2, 0), Some(0x28));
        assert_eq!(usage_offset_for_revision(3, 0), Some(0x2A));
        assert_eq!(usage_offset_for_revision(9, 9), None);
    }

    #[test]
    fn header_parsing_uses_structure_size() {
        // BC250: structure_size=128, format=2, content=2.
        assert_eq!(parse_metrics_header(&[128, 0, 2, 2]), Some((128, 0x1C)));
        // Truncated table that cannot contain the usage field is rejected.
        assert_eq!(parse_metrics_header(&[10, 0, 2, 2]), None);
        assert_eq!(parse_metrics_header(&[1, 2]), None);
    }

    #[test]
    fn percent_conversion_clamps_to_abi_range() {
        assert_eq!(percent_to_u16(0.0), 0);
        assert_eq!(percent_to_u16(50.4), 5040);
        assert_eq!(percent_to_u16(99.6), 9960);
        assert_eq!(percent_to_u16(10_000.0), 10_000);
        assert_eq!(percent_to_u16(-3.0), 0);
        assert_eq!(percent_to_u16(f32::NAN), 0);
        assert_eq!(percent_to_u16(f32::INFINITY), 0);
    }
}
