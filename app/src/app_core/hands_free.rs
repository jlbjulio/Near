//! Enables or disables the Hands-Free (HFP, 0x111E) service of one paired device. Blocking; call off the UI thread.
use crate::app_core::native::{self, BluetoothDeviceInfo};
use std::fmt;
use windows::{Win32::Foundation::HANDLE, core::GUID};

const SERVICE: GUID = GUID::from_u128(0x0000111E_0000_1000_8000_00805F9B34FB);

/// Why `set_enabled` failed.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum HandsFreeError {
    /// The device is not paired on any radio.
    NotPaired,
    /// Windows rejected the change.
    Win32 { native_error_code: i32, message: String },
}

impl fmt::Display for HandsFreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotPaired => f.write_str("Windows could not find this paired AirPods device on any Bluetooth radio."),
            Self::Win32 { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for HandsFreeError {}

/// `changing` runs just before Windows is asked to change the service (not when it is already in that state).
pub fn set_enabled(address: u64, enabled: bool, changing: Option<&dyn Fn()>) -> Result<(), HandsFreeError> {
    let Some((radio, device)) = native::try_find_paired_device(address) else {
        return Err(HandsFreeError::NotPaired);
    };
    let _radio = Radio(radio);
    let (known, current, _) = try_is_enabled(radio, &device);
    if known && current == enabled {
        return Ok(());
    }
    if let Some(changing) = changing {
        changing();
    }
    let result = native::bluetooth_set_service_state(radio, &device, &SERVICE, enabled as u32);
    // Windows may report the already-applied state as E_INVALIDARG, or race the state query and return
    // ERROR_INVALID_PARAMETER; confirm the requested state before treating the latter as done.
    if result == native::ERROR_SUCCESS || result == native::E_INVALID_ARG {
        return Ok(());
    }
    if result == native::ERROR_INVALID_PARAMETER {
        let (known, current, _) = try_is_enabled(radio, &device);
        if known && current == enabled {
            return Ok(());
        }
    }
    let mut query_result = 0;
    if !enabled {
        let (known, current, result) = try_is_enabled(radio, &device);
        query_result = result;
        if known && !current {
            return Ok(());
        }
    }
    let details = if enabled { String::new() } else { format!(" Profile-state query returned 0x{query_result:08X}.") };
    Err(HandsFreeError::Win32 {
        native_error_code: result as i32,
        message: format!(
            "Windows could not {} Hands-Free Telephony for this device.{details}",
            if enabled { "enable" } else { "disable" }
        ),
    })
}

struct Radio(HANDLE);

impl Drop for Radio {
    fn drop(&mut self) {
        native::close_handle(self.0);
    }
}

/// (known, enabled, last result).
fn try_is_enabled(radio: HANDLE, device: &BluetoothDeviceInfo) -> (bool, bool, u32) {
    let mut count = 0u32;
    let mut result = native::bluetooth_enumerate_installed_services(radio, device, &mut count, None);
    if result == native::ERROR_NOT_FOUND {
        return (true, false, result);
    }
    if result != native::ERROR_SUCCESS && result != native::ERROR_MORE_DATA {
        return (false, false, result);
    }
    if count == 0 {
        return (result == native::ERROR_SUCCESS, false, result);
    }
    for _ in 0..3 {
        let mut services = vec![GUID::zeroed(); count as usize];
        let mut capacity = count;
        result = native::bluetooth_enumerate_installed_services(radio, device, &mut capacity, Some(&mut services));
        if result == native::ERROR_NOT_FOUND {
            return (true, false, result);
        }
        if result == native::ERROR_MORE_DATA {
            count = if capacity > count { capacity } else { count + 1 };
            continue;
        }
        if result != native::ERROR_SUCCESS {
            return (false, false, result);
        }
        let enabled = services[..capacity.min(count) as usize].contains(&SERVICE);
        return (true, enabled, result);
    }
    (false, false, result)
}
