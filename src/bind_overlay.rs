use log::{error, trace};
use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Seek, SeekFrom, Write},
    os::unix::fs::{FileExt, PermissionsExt},
    process::{Command, ExitStatus},
};

const FILE_PERMS: u32 = 0o644;

pub struct BindOverlay {
    file: File,
    target: String,
    mounted: bool,
    content_len: u64,
}

impl BindOverlay {
    pub fn create(temp_path: &str, target: &str, initial_content: &[u8]) -> io::Result<Self> {
        Self::unmount_stale(target)?;

        trace!("Creating bind overlay: {temp_path}");
        let _ = fs::remove_file(temp_path);
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(temp_path)
            .map_err(|error| {
                with_context(
                    error,
                    format!("failed to create overlay file '{temp_path}'"),
                )
            })?;
        fs::set_permissions(temp_path, Permissions::from_mode(FILE_PERMS)).map_err(|error| {
            with_context(
                error,
                format!("failed to set permissions on overlay file '{temp_path}'"),
            )
        })?;
        file.write_all(initial_content).map_err(|error| {
            with_context(
                error,
                format!("failed to initialize overlay file '{temp_path}'"),
            )
        })?;
        file.flush().map_err(|error| {
            with_context(error, format!("failed to flush overlay file '{temp_path}'"))
        })?;

        trace!("Binding {temp_path} to {target}");
        mount_bind(temp_path, target)?;
        if let Err(error) = fs::remove_file(temp_path) {
            let remove_err = with_context(
                error,
                format!("failed to remove temporary overlay file '{temp_path}'"),
            );
            // Mount already succeeded: undo it before returning so an Err never
            // leaks a live bind mount.
            let unmount_err = umount_bind(target).err();
            return Err(match unmount_err {
                Some(unmount_err) => io::Error::other(format!(
                    "{remove_err}; also failed to unmount '{target}': {unmount_err}"
                )),
                None => remove_err,
            });
        }

        Ok(Self {
            file,
            target: target.to_owned(),
            mounted: true,
            content_len: initial_content.len() as u64,
        })
    }

    /// Unmount a bind overlay left behind by a crashed predecessor, if any.
    ///
    /// A mount-table check keeps a clean startup from calling `umount` on a
    /// normal sysfs file, while a real unmount failure is reported instead of
    /// silently stacking a second mount on top of the stale one.
    pub fn unmount_stale(target: &str) -> io::Result<()> {
        if !is_mounted(target)? {
            return Ok(());
        }
        trace!("Unmounting stale bind: {target}");
        umount_bind(target)
    }

    pub fn replace(&mut self, content: &[u8]) -> io::Result<()> {
        // Fast path (the common case: fixed-size gpu_metrics and most
        // freq1_input writes): overwrite in place with pwrite. No seek,
        // truncate, or flush syscalls, and readers never observe an empty
        // or partial file between a truncate and the following write.
        if content.len() as u64 == self.content_len {
            return self.file.write_all_at(content, 0).map_err(|error| {
                with_context(
                    error,
                    format!("failed to write overlay for '{}'", self.target),
                )
            });
        }
        self.file.seek(SeekFrom::Start(0)).map_err(|error| {
            with_context(
                error,
                format!("failed to seek overlay for '{}'", self.target),
            )
        })?;
        self.file.set_len(0).map_err(|error| {
            with_context(
                error,
                format!("failed to truncate overlay for '{}'", self.target),
            )
        })?;
        self.file.write_all(content).map_err(|error| {
            with_context(
                error,
                format!("failed to write overlay for '{}'", self.target),
            )
        })?;
        self.file.flush().map_err(|error| {
            with_context(
                error,
                format!("failed to flush overlay for '{}'", self.target),
            )
        })?;
        self.content_len = content.len() as u64;
        Ok(())
    }

    /// Unmount the overlay. Idempotent: succeeds immediately once unmounted.
    pub fn shutdown(&mut self) -> io::Result<()> {
        if !self.mounted {
            return Ok(());
        }
        umount_bind(&self.target)?;
        self.mounted = false;
        Ok(())
    }
}

impl Drop for BindOverlay {
    fn drop(&mut self) {
        if self.mounted
            && let Err(error) = umount_bind(&self.target)
        {
            error!(
                "failed to unmount overlay '{}' on drop: {error}",
                self.target
            );
        }
    }
}

fn mount_bind(src: &str, dst: &str) -> io::Result<()> {
    let output = Command::new("mount")
        .args(["--bind", src, dst])
        .output()
        .map_err(|error| {
            with_context(error, format!("failed to run mount --bind '{src}' '{dst}'"))
        })?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(command_failed(
            &format!("mount --bind {src} {dst}"),
            output.status,
            &output.stderr,
        )))
    }
}

fn umount_bind(dst: &str) -> io::Result<()> {
    let output = Command::new("umount")
        .arg(dst)
        .output()
        .map_err(|error| with_context(error, format!("failed to run umount '{dst}'")))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(command_failed(
            &format!("umount {dst}"),
            output.status,
            &output.stderr,
        )))
    }
}

fn command_failed(cmd: &str, status: ExitStatus, stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    let stderr = stderr.trim();
    if stderr.is_empty() {
        format!("{cmd} failed: {status}")
    } else {
        format!("{cmd} failed ({status}): {stderr}")
    }
}

fn is_mounted(target: &str) -> io::Result<bool> {
    let mounts = fs::read_to_string("/proc/mounts")?;
    Ok(mounts
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some(target)))
}

fn with_context(error: io::Error, context: String) -> io::Error {
    io::Error::new(error.kind(), format!("{context}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::is_mounted;

    #[test]
    fn mount_table_detects_actual_mounts() {
        assert!(is_mounted("/").unwrap());
        assert!(!is_mounted("/nonexistent/cyan-skillfish-governor-mount-target").unwrap());
    }
}
