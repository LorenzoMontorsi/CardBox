//! USB: the UHCI host controller of the PIIX3 (`uhci`) and the devices on
//! its root hub (`tablet`). Devices see single transactions; endpoint 0
//! control transfers and the standard requests are handled by
//! [`ControlPipe`].

pub mod tablet;
pub mod uhci;

pub const PID_SETUP: u8 = 0x2D;
pub const PID_IN: u8 = 0x69;
pub const PID_OUT: u8 = 0xE1;

/// Outcome of one transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbResult {
    /// Bytes moved (IN: written to the buffer).
    Ok(usize),
    /// Nothing to send now: the host retries later.
    Nak,
    /// Endpoint halted / request not supported.
    Stall,
}

pub trait UsbDevice: Send {
    /// Bus reset: back to address 0, unconfigured.
    fn reset(&mut self);
    fn address(&self) -> u8;
    /// One transaction on endpoint `ep`. IN fills `data` (up to its
    /// length, the maximum packet), SETUP/OUT read it.
    fn transfer(&mut self, pid: u8, ep: u8, data: &mut [u8]) -> UsbResult;
    /// Wants to wake a suspended bus (and the host allowed it to).
    fn wakes(&self) -> bool {
        false
    }

    /// Saves the device state for a saved machine.
    fn save(&self, _w: &mut crate::state::StateWriter) {}
    fn load(&mut self, _r: &mut crate::state::StateReader) -> crate::Result<()> {
        Ok(())
    }
}

/// The 8-byte SETUP packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Setup {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl Setup {
    fn parse(b: &[u8]) -> Option<Setup> {
        (b.len() >= 8).then(|| Setup {
            request_type: b[0],
            request: b[1],
            value: u16::from_le_bytes([b[2], b[3]]),
            index: u16::from_le_bytes([b[4], b[5]]),
            length: u16::from_le_bytes([b[6], b[7]]),
        })
    }

    fn device_to_host(&self) -> bool {
        self.request_type & 0x80 != 0
    }
}

/// Requests a device answers beyond the standard ones (descriptors and
/// class requests). `None` stalls the request.
pub trait ControlHandler {
    fn control(&mut self, setup: &Setup, data: &[u8], configuration: u8) -> Option<Vec<u8>>;
}

pub mod request {
    pub const GET_STATUS: u8 = 0;
    pub const CLEAR_FEATURE: u8 = 1;
    pub const SET_FEATURE: u8 = 3;
    pub const SET_ADDRESS: u8 = 5;
    pub const GET_DESCRIPTOR: u8 = 6;
    pub const GET_CONFIGURATION: u8 = 8;
    pub const SET_CONFIGURATION: u8 = 9;
    pub const GET_INTERFACE: u8 = 10;
    pub const SET_INTERFACE: u8 = 11;
}

/// Endpoint 0: SETUP, data and status stages.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub struct ControlPipe {
    address: u8,
    /// SET_ADDRESS takes effect after its status stage.
    pending_address: Option<u8>,
    configuration: u8,
    setup: Option<Setup>,
    data_in: Vec<u8>,
    in_pos: usize,
    data_out: Vec<u8>,
    stalled: bool,
    done: bool,
    /// The host allowed the device to wake it (not saved: see `Tablet`).
    #[serde(skip)]
    remote_wakeup: bool,
}

/// SET_FEATURE / CLEAR_FEATURE selector.
const DEVICE_REMOTE_WAKEUP: u16 = 1;

impl ControlPipe {
    pub fn reset(&mut self) {
        *self = ControlPipe::default();
    }

    pub fn address(&self) -> u8 {
        self.address
    }

    pub fn configuration(&self) -> u8 {
        self.configuration
    }

    fn execute(&mut self, setup: Setup, handler: &mut dyn ControlHandler) -> Option<Vec<u8>> {
        use request::*;
        let standard = setup.request_type & 0x60 == 0;
        if standard {
            match setup.request {
                GET_STATUS => {
                    let to_device = setup.request_type & 0x1F == 0;
                    let wake = (to_device && self.remote_wakeup) as u8;
                    return Some(vec![wake << 1, 0]);
                }
                CLEAR_FEATURE | SET_FEATURE => {
                    let to_device = setup.request_type & 0x1F == 0;
                    if to_device && setup.value == DEVICE_REMOTE_WAKEUP {
                        self.remote_wakeup = setup.request == SET_FEATURE;
                    }
                    return Some(Vec::new());
                }
                SET_INTERFACE => return Some(Vec::new()),
                SET_ADDRESS => {
                    self.pending_address = Some(setup.value as u8 & 0x7F);
                    return Some(Vec::new());
                }
                GET_CONFIGURATION => return Some(vec![self.configuration]),
                SET_CONFIGURATION => {
                    self.configuration = setup.value as u8;
                    return Some(Vec::new());
                }
                GET_INTERFACE => return Some(vec![0]),
                _ => {}
            }
        }
        handler.control(&setup, &self.data_out, self.configuration)
    }

    pub fn transfer(
        &mut self,
        pid: u8,
        data: &mut [u8],
        handler: &mut dyn ControlHandler,
    ) -> UsbResult {
        match pid {
            PID_SETUP => {
                let Some(setup) = Setup::parse(data) else {
                    return UsbResult::Stall;
                };
                self.setup = Some(setup);
                self.stalled = false;
                self.done = false;
                self.data_in.clear();
                self.data_out.clear();
                self.in_pos = 0;
                self.pending_address = None;
                if setup.device_to_host() || setup.length == 0 {
                    match self.execute(setup, handler) {
                        Some(mut v) => {
                            v.truncate(setup.length as usize);
                            self.data_in = v;
                            self.done = true;
                        }
                        None => self.stalled = true,
                    }
                }
                UsbResult::Ok(8)
            }
            _ if self.stalled => UsbResult::Stall,
            PID_IN => {
                let Some(setup) = self.setup else {
                    return UsbResult::Stall;
                };
                if setup.device_to_host() {
                    let rest = &self.data_in[self.in_pos.min(self.data_in.len())..];
                    let n = rest.len().min(data.len());
                    data[..n].copy_from_slice(&rest[..n]);
                    self.in_pos += n;
                    return UsbResult::Ok(n);
                }
                // Status stage of a host-to-device request.
                if !self.done {
                    self.done = true;
                    if self.execute(setup, handler).is_none() {
                        self.stalled = true;
                        return UsbResult::Stall;
                    }
                }
                if let Some(a) = self.pending_address.take() {
                    self.address = a;
                }
                UsbResult::Ok(0)
            }
            PID_OUT => {
                let Some(setup) = self.setup else {
                    return UsbResult::Stall;
                };
                if !setup.device_to_host() && !self.done {
                    self.data_out.extend_from_slice(data);
                }
                // Data stage of a host-to-device request, or the status
                // stage of a device-to-host one.
                UsbResult::Ok(data.len())
            }
            _ => UsbResult::Stall,
        }
    }
}
