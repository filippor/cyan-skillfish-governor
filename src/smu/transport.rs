use super::smu_errors::{Result, SmuError};
use nix::fcntl::{Flock, FlockArg};
use std::fs::File;
use std::ops::Deref;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;

pub struct Bc250PciTransport {
    config_path: PathBuf,
    use_flock: bool,
    file: Option<File>,
}

impl Bc250PciTransport {
    pub fn new(bdf: &str, use_flock: bool) -> Self {
        let config_path = PathBuf::from(format!("/sys/bus/pci/devices/{}/config", bdf));
        Self {
            config_path,
            use_flock,
            file: None,
        }
    }

    pub fn open(&mut self) -> Result<()> {
        if self.file.is_none() {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.config_path)?;
            self.file = Some(file);
        }
        Ok(())
    }

    pub fn close(&mut self) {
        self.file = None;
    }

    pub(crate) fn with_locked_config<T>(&self, f: impl FnOnce(&File) -> Result<T>) -> Result<T> {
        let file = self.file.as_ref().ok_or(SmuError::TransportNotOpened)?;

        if self.use_flock {
            let cloned = file.try_clone()?;
            let locked = Flock::lock(cloned, FlockArg::LockExclusive)
                .map_err(|(_, e)| std::io::Error::from_raw_os_error(e as i32))?;
            f(locked.deref())
        } else {
            f(file)
        }
    }

    pub fn read_config32(&self, offset: u64) -> Result<u32> {
        self.with_locked_config(|file| {
            let mut buf = [0u8; 4];
            file.read_exact_at(&mut buf, offset)?;
            Ok(u32::from_le_bytes(buf))
        })
    }

    pub fn write_config32(&self, offset: u64, value: u32) -> Result<()> {
        self.with_locked_config(|file| {
            let buf = value.to_le_bytes();
            file.write_all_at(&buf, offset)?;
            Ok(())
        })
    }

    pub fn read_smu_reg(&self, reg: u32) -> Result<u32> {
        self.with_locked_config(|file| read_reg_at(file, reg))
    }

    pub fn write_smu_reg(&self, reg: u32, value: u32) -> Result<()> {
        self.with_locked_config(|file| write_reg_at(file, reg, value))
    }
}

pub(crate) fn read_reg_at(file: &File, reg: u32) -> Result<u32> {
    let mut buf = [0u8; 4];
    file.write_all_at(&reg.to_le_bytes(), 0xB8)?;
    file.read_exact_at(&mut buf, 0xBC)?;
    Ok(u32::from_le_bytes(buf))
}

pub(crate) fn write_reg_at(file: &File, reg: u32, value: u32) -> Result<()> {
    file.write_all_at(&reg.to_le_bytes(), 0xB8)?;
    file.write_all_at(&value.to_le_bytes(), 0xBC)?;
    Ok(())
}

impl Drop for Bc250PciTransport {
    fn drop(&mut self) {
        self.close();
    }
}
