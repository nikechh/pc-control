//! Report-level access to a HID device, behind a trait so protocol code can be
//! tested with a scripted fake (PLAN.md, 10A).

use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct TransportError(pub String);

pub trait Transport {
    /// Send one report. Byte 0 is the report ID.
    fn write(&mut self, report: &[u8]) -> Result<(), TransportError>;

    /// Receive one input report into `buf`; `Ok(0)` means nothing arrived in time.
    fn read_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, TransportError>;
}

/// Exactly which HID collection may be opened (PLAN.md, S7).
#[derive(Debug, Clone, Copy)]
pub struct HidId {
    pub vendor: u16,
    pub product: u16,
    pub interface: i32,
    pub usage_page: u16,
    /// Only needed when several collections share a usage page.
    pub usage: Option<u16>,
}

#[cfg(windows)]
pub struct Hid(hidapi::HidDevice);

#[cfg(windows)]
impl Hid {
    /// Opens the collection matching `id`; `Ok(None)` if it isn't plugged in.
    pub fn open(id: HidId) -> Result<Option<Self>, TransportError> {
        // Listing reads every HID device's IDs; only the match below is opened for I/O.
        let api = hidapi::HidApi::new().map_err(hid_err)?;
        let found = api
            .device_list()
            .find(|d| {
                (d.vendor_id(), d.product_id()) == (id.vendor, id.product)
                    && d.interface_number() == id.interface
                    && d.usage_page() == id.usage_page
                    && id.usage.is_none_or(|u| u == d.usage())
            })
            .cloned();
        match found {
            Some(info) => Ok(Some(Self(info.open_device(&api).map_err(hid_err)?))),
            None => Ok(None),
        }
    }
}

#[cfg(windows)]
fn hid_err(e: hidapi::HidError) -> TransportError {
    TransportError(e.to_string())
}

#[cfg(windows)]
impl Transport for Hid {
    fn write(&mut self, report: &[u8]) -> Result<(), TransportError> {
        const ERROR_INVALID_FUNCTION: i32 = 1;
        match self.0.write(report) {
            Ok(_) => Ok(()),
            // Some HyperX dongles take commands only as feature reports on Windows
            // (HyperHeadset PR #20). Nothing was sent, so sending again is safe.
            Err(hidapi::HidError::IoError { error }) if error.raw_os_error() == Some(ERROR_INVALID_FUNCTION) => {
                self.0.send_feature_report(report).map_err(hid_err)
            }
            Err(e) => Err(hid_err(e)),
        }
    }

    fn read_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, TransportError> {
        let ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
        self.0.read_timeout(buf, ms).map_err(hid_err)
    }
}
