//! nusb-backed transport and device bring-up (FX2 RAM firmware, FPGA bitstream).

use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant};

use nusb::MaybeFuture;
use nusb::transfer::{Buffer, Bulk, ControlIn, ControlOut, ControlType, Out, Recipient};

use crate::device::{self, Identity, PID, REQ_EEPROM, Transport, VID};
use crate::error::{Error, Result};
use crate::firmware;

const TIMEOUT: Duration = Duration::from_millis(500);

pub struct Usb {
    dev: nusb::Device,
    pub(crate) intf: Option<nusb::Interface>,
    ep_out: Option<nusb::Endpoint<Bulk, Out>>,
}

impl Usb {
    /// Handle for control transfers. WinUSB only offers them on a claimed interface.
    #[cfg(windows)]
    fn ctrl(&self) -> Result<&nusb::Interface> {
        self.intf
            .as_ref()
            .ok_or_else(|| Error::Device("interface not claimed".into()))
    }

    #[cfg(not(windows))]
    fn ctrl(&self) -> Result<&nusb::Device> {
        Ok(&self.dev)
    }

    fn claim(&mut self) -> Result<()> {
        if self.intf.is_none() {
            let intf = self.dev.claim_interface(0).wait().map_err(claim_err)?;
            self.intf = Some(intf);
        }
        Ok(())
    }
}

/// Windows does not list a device that has no driver, so it looks like an unplugged one.
fn not_found() -> Error {
    let hint = if cfg!(windows) {
        "; if it is plugged in, it needs the WinUSB driver that KingstVIS installs"
    } else {
        ""
    };
    Error::Device(format!("no Kingst LA1010 found (USB 77a1:01a2){hint}"))
}

fn claim_err(e: nusb::Error) -> Error {
    if cfg!(windows) {
        usb_err(
            "claim interface 0 (close KingstVIS if it is running; the device needs the WinUSB driver that KingstVIS installs)",
            e,
        )
    } else {
        usb_err("claim interface 0", e)
    }
}

fn usb_err(what: &str, e: impl std::fmt::Display) -> Error {
    Error::Device(format!("{what}: {e}"))
}

impl Transport for Usb {
    fn ctrl_in(&self, request: u8, value: u16, index: u16, len: u16) -> Result<Vec<u8>> {
        let req = ControlIn {
            control_type: ControlType::Vendor,
            recipient: Recipient::Device,
            request,
            value,
            index,
            length: len,
        };
        let d = self
            .ctrl()?
            .control_in(req, TIMEOUT)
            .wait()
            .map_err(|e| usb_err(&format!("control in 0x{request:02x}"), e))?;
        if d.len() != usize::from(len) {
            return Err(Error::Device(format!(
                "control in 0x{request:02x}: got {} of {len} bytes",
                d.len()
            )));
        }
        Ok(d)
    }

    fn ctrl_out(&self, request: u8, value: u16, index: u16, data: &[u8]) -> Result<()> {
        let req = ControlOut {
            control_type: ControlType::Vendor,
            recipient: Recipient::Device,
            request,
            value,
            index,
            data,
        };
        self.ctrl()?
            .control_out(req, TIMEOUT)
            .wait()
            .map_err(|e| usb_err(&format!("control out 0x{request:02x}"), e))
    }

    fn bulk_out(&mut self, data: &[u8]) -> Result<()> {
        if self.ep_out.is_none() {
            let intf = self
                .intf
                .as_ref()
                .ok_or_else(|| Error::Device("interface not claimed".into()))?;
            self.ep_out = Some(
                intf.endpoint::<Bulk, Out>(0x02)
                    .map_err(|e| usb_err("open EP2", e))?,
            );
        }
        let ep = self.ep_out.as_mut().expect("just opened");
        let c = ep.transfer_blocking(Buffer::from(data.to_vec()), Duration::from_secs(1));
        c.status.map_err(|e| usb_err("bulk out EP2", e))?;
        if c.actual_len != data.len() {
            return Err(Error::Device(format!(
                "bulk out EP2: wrote {} of {} bytes",
                c.actual_len,
                data.len()
            )));
        }
        Ok(())
    }
}

fn open_raw() -> Result<Usb> {
    let info = nusb::list_devices()
        .wait()
        .map_err(|e| usb_err("list USB devices", e))?
        .find(|d| d.vendor_id() == VID && d.product_id() == PID)
        .ok_or_else(not_found)?;
    let dev = info.open().wait().map_err(|e| usb_err("open device", e))?;
    #[allow(unused_mut)]
    let mut usb = Usb {
        dev,
        intf: None,
        ep_out: None,
    };
    #[cfg(windows)]
    usb.claim()?;
    Ok(usb)
}

/// The EZ-USB loader stalls vendor requests other than 0xA0; our firmware answers EEPROM reads.
fn fx2_running(u: &Usb) -> bool {
    u.ctrl_in(REQ_EEPROM, 0x20, 0, 4).is_ok()
}

fn wait_reenumeration() -> Result<Usb> {
    sleep(Duration::from_millis(1800));
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let why = match open_raw() {
            Ok(u) if fx2_running(&u) => return Ok(u),
            Ok(_) => "firmware does not answer".to_string(),
            Err(e) => e.to_string(),
        };
        if Instant::now() > deadline {
            return Err(Error::Device(format!(
                "device not ready within 3 s after FX2 firmware upload: {why}"
            )));
        }
        sleep(Duration::from_millis(200));
    }
}

pub struct Opened {
    pub usb: Usb,
    pub id: Identity,
    pub fx2_loaded: bool,
    pub fpga_loaded: bool,
}

/// Find the analyzer, load FX2 firmware and FPGA bitstream if needed, leave it halted.
pub fn open(fw_dir: Option<&Path>) -> Result<Opened> {
    let mut usb = open_raw()?;
    let mut fx2_loaded = false;
    if !fx2_running(&usb) {
        let fw = firmware::load(firmware::FX2, fw_dir)?;
        // Windows configures the device itself and WinUSB cannot change it.
        #[cfg(not(windows))]
        usb.dev
            .set_configuration(1)
            .wait()
            .map_err(|e| usb_err("set configuration", e))?;
        device::fx2_upload(&usb, &fw)?;
        drop(usb);
        usb = wait_reenumeration()?;
        fx2_loaded = true;
    }
    usb.claim()?;
    let id = device::identify(&usb)?;
    let mut fpga_loaded = false;
    if !device::fpga_ready(&usb)? {
        let bits = firmware::load(&id.bitstream, fw_dir)?;
        device::fpga_upload(&mut usb, &bits)?;
        fpga_loaded = true;
    }
    device::halt(&usb)?;
    Ok(Opened {
        usb,
        id,
        fx2_loaded,
        fpga_loaded,
    })
}
