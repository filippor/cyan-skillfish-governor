use super::smu_errors::{Result, SmuError};
use super::transport::{Bc250PciTransport, read_reg_at, write_reg_at};
use std::sync::Arc;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmuStatus {
    Ok = 0x01,
    Failed = 0xFF,
    UnknownCmd = 0xFE,
    RejectedPrereq = 0xFD,
    RejectedBusy = 0xFC,
}

impl SmuStatus {
    pub fn from_u32(value: u32) -> Option<Self> {
        match value as u8 {
            0x01 => Some(Self::Ok),
            0xFF => Some(Self::Failed),
            0xFE => Some(Self::UnknownCmd),
            0xFD => Some(Self::RejectedPrereq),
            0xFC => Some(Self::RejectedBusy),
            _ => None,
        }
    }
}

pub struct Bc250Mailbox {
    transport: Arc<Bc250PciTransport>,
    cmd_addr: u32,
    rsp_addr: u32,
    arg_addr: u32,
    timeout: u32,
    // No per-mailbox lock: the transport mutex (held for the whole
    // with_locked_config closure) serializes every queue's register
    // sequences against each other, which a per-queue lock never did.
}

impl Bc250Mailbox {
    pub fn new(
        transport: Arc<Bc250PciTransport>,
        cmd_addr: u32,
        rsp_addr: u32,
        arg_addr: u32,
        timeout: u32,
    ) -> Self {
        Self {
            transport,
            cmd_addr,
            rsp_addr,
            arg_addr,
            timeout,
        }
    }

    pub fn send(&self, msg_id: u32, arg: u32, arg_high: Option<u32>) -> Result<SmuStatus> {
        let transport = &self.transport;

        transport.with_locked_config(|file| {
            write_reg_at(file, self.rsp_addr, 0)?;
            write_reg_at(file, self.arg_addr, arg)?;
            write_reg_at(file, self.arg_addr + 4, arg_high.unwrap_or(0))?;
            write_reg_at(file, self.cmd_addr, msg_id)?;

            wait_done_under_lock(file, self.rsp_addr, self.timeout)
        })
    }

    pub fn send_and_read_arg(
        &self,
        msg_id: u32,
        arg: u32,
        arg_high: Option<u32>,
    ) -> Result<(SmuStatus, u32)> {
        let transport = &self.transport;
        transport.with_locked_config(|file| {
            write_reg_at(file, self.rsp_addr, 0)?;
            write_reg_at(file, self.arg_addr, arg)?;
            write_reg_at(file, self.arg_addr + 4, arg_high.unwrap_or(0))?;
            write_reg_at(file, self.cmd_addr, msg_id)?;
            let status = wait_done_under_lock(file, self.rsp_addr, self.timeout)?;
            let value = read_reg_at(file, self.arg_addr)?;
            Ok((status, value))
        })
    }

    pub fn read_arg(&self) -> Result<u32> {
        self.transport.read_smu_reg(self.arg_addr)
    }

    pub fn read_arg_high(&self) -> Result<u32> {
        self.transport.read_smu_reg(self.arg_addr + 4)
    }
}

fn wait_done_under_lock(file: &std::fs::File, rsp_addr: u32, timeout: u32) -> Result<SmuStatus> {
    let mut remaining = timeout;

    while remaining > 0 {
        remaining -= 1;
        let status = read_reg_at(file, rsp_addr)?;

        if let Some(smu_status) = SmuStatus::from_u32(status) {
            return Ok(smu_status);
        }
        std::thread::yield_now();
    }

    Err(SmuError::Timeout)
}
