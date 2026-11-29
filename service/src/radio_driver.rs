//! Finds the Bluetooth adapter and switches it between the in-box WinUSB driver and its native driver. The adapter
//! taken over is stored in the registry, as Windows no longer lists it as a radio once it runs on WinUSB.
//!
//! Registry reads treat an unreadable key like a missing one (which never happens as LocalSystem);
//! registry writes return the Win32 error.
use std::{
    ffi::c_void,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use windows::{
    Win32::{
        Devices::{DeviceAndDriverInstallation::*, Properties::DEVPROPTYPE},
        Foundation::{CloseHandle, DEVPROPKEY, HANDLE},
        Storage::FileSystem::{CreateFileW, FILE_CREATION_DISPOSITION, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_MODE},
        System::{Environment::ExpandEnvironmentStringsW, IO::DeviceIoControl, Registry::*},
    },
    core::{BOOL, GUID, PCWSTR, PWSTR},
};

use crate::{
    log,
    win_usb::{DeviceError, error_code, wide},
};

pub const STATE_KEY: &str = r"SOFTWARE\Near\Service";
const ENUM_KEY: &str = r"SYSTEM\CurrentControlSet\Enum";
const RADIO_INTERFACE: GUID = GUID::from_u128(0x0850302A_B344_4FDA_9BE9_90576B8D46F0);
const USB_DEVICE_CLASS: GUID = GUID::from_u128(0x88bae032_5a81_49f0_bc3d_a4ff138216d6);
const USB_DEVICE_CLASS_STRING: &str = "{88bae032-5a81-49f0-bc3d-a4ff138216d6}";
const HUB_INTERFACE: GUID = GUID::from_u128(0xf18a0e88_c30c_11d0_8815_00a0c906bed8);
const USB_DEVICE_INTERFACE: &str = "{a5dcbf10-6530-11d2-901f-00c04fb951ed}";
const AAP_PREFIX: &str = r"BTHENUM\{74EC2172-0BAD-4D01-8F77-997B2BE0722A}";

// --- Registry ---------------------------------------------------------------------------------------------------------

/// A registry value: REG_EXPAND_SZ expanded, REG_NONE and unknown types as bytes.
#[derive(Clone, Debug)]
pub enum RegValue {
    String(String),
    MultiString(Vec<String>),
    DWord(i32),
    // REG_QWORD reads as bytes: nothing the service reads is a QWORD.
    Binary(Vec<u8>),
}

impl RegValue {
    pub fn as_string(&self) -> Option<&str> {
        if let RegValue::String(s) = self { Some(s) } else { None }
    }

    pub fn as_multi_string(&self) -> Option<&[String]> {
        if let RegValue::MultiString(s) = self { Some(s) } else { None }
    }

    pub fn as_dword(&self) -> Option<i32> {
        if let RegValue::DWord(v) = self { Some(*v) } else { None }
    }

    pub fn as_binary(&self) -> Option<&[u8]> {
        if let RegValue::Binary(b) = self { Some(b) } else { None }
    }
}

/// An open HKLM registry key, closed on drop. Errors are Win32 errors; a missing key or value is `Ok(None)`.
pub struct RegKey(isize);

const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_MORE_DATA: u32 = 234;
const ERROR_NO_MORE_ITEMS: u32 = 259;

fn from_wide(s: &[u16]) -> String {
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..end])
}

impl RegKey {
    fn hkey(&self) -> HKEY {
        HKEY(self.0 as *mut c_void)
    }

    fn open_in(parent: HKEY, path: &str, access: REG_SAM_FLAGS) -> Result<Option<RegKey>, u32> {
        let name = wide(path);
        let mut key = HKEY::default();
        match unsafe { RegOpenKeyExW(parent, PCWSTR(name.as_ptr()), None, access, &mut key) }.0 {
            0 => Ok(Some(RegKey(key.0 as isize))),
            ERROR_FILE_NOT_FOUND => Ok(None),
            e => Err(e),
        }
    }

    /// HKLM\`path` for reading (Registry.LocalMachine.OpenSubKey).
    pub fn open(path: &str) -> Result<Option<RegKey>, u32> {
        Self::open_in(HKEY_LOCAL_MACHINE, path, KEY_READ)
    }

    /// HKLM\`path` for reading and writing.
    pub fn open_writable(path: &str) -> Result<Option<RegKey>, u32> {
        Self::open_in(HKEY_LOCAL_MACHINE, path, KEY_READ | KEY_WRITE)
    }

    /// HKLM\`path`, created if missing (Registry.LocalMachine.CreateSubKey).
    pub fn create(path: &str) -> Result<RegKey, u32> {
        let name = wide(path);
        let mut key = HKEY::default();
        match unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(name.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_WRITE,
                None,
                &mut key,
                None,
            )
        }
        .0
        {
            0 => Ok(RegKey(key.0 as isize)),
            e => Err(e),
        }
    }

    pub fn open_subkey(&self, name: &str, writable: bool) -> Result<Option<RegKey>, u32> {
        Self::open_in(self.hkey(), name, if writable { KEY_READ | KEY_WRITE } else { KEY_READ })
    }

    pub fn subkey_names(&self) -> Result<Vec<String>, u32> {
        let mut names = Vec::new();
        let mut buffer = [0u16; 256];
        for index in 0.. {
            let mut length = buffer.len() as u32;
            match unsafe {
                RegEnumKeyExW(self.hkey(), index, Some(PWSTR(buffer.as_mut_ptr())), &mut length, None, None, None, None)
            }
            .0
            {
                0 => names.push(String::from_utf16_lossy(&buffer[..length as usize])),
                ERROR_NO_MORE_ITEMS => break,
                e => return Err(e),
            }
        }
        Ok(names)
    }

    pub fn value_names(&self) -> Result<Vec<String>, u32> {
        let mut names = Vec::new();
        let mut buffer = vec![0u16; 16384];
        for index in 0.. {
            let mut length = buffer.len() as u32;
            match unsafe {
                RegEnumValueW(self.hkey(), index, Some(PWSTR(buffer.as_mut_ptr())), &mut length, None, None, None, None)
            }
            .0
            {
                0 => names.push(String::from_utf16_lossy(&buffer[..length as usize])),
                ERROR_NO_MORE_ITEMS => break,
                e => return Err(e),
            }
        }
        Ok(names)
    }

    pub fn value(&self, name: &str) -> Result<Option<RegValue>, u32> {
        let name = wide(name);
        let mut kind = REG_VALUE_TYPE::default();
        let mut data: Vec<u8> = Vec::new();
        loop {
            let pointer = if data.is_empty() { None } else { Some(data.as_mut_ptr()) };
            let mut size = data.len() as u32;
            match unsafe { RegQueryValueExW(self.hkey(), PCWSTR(name.as_ptr()), None, Some(&mut kind), pointer, Some(&mut size)) }.0 {
                0 if pointer.is_some() || size == 0 => {
                    data.truncate(size as usize);
                    break;
                }
                // The size was asked for, or the value grew meanwhile.
                0 | ERROR_MORE_DATA => data = vec![0; size as usize],
                ERROR_FILE_NOT_FOUND => return Ok(None),
                e => return Err(e),
            }
        }
        let units = || -> Vec<u16> { data.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect() };
        Ok(Some(match kind {
            REG_SZ | REG_EXPAND_SZ => {
                let mut s = units();
                if s.last() == Some(&0) {
                    s.pop();
                }
                let text = String::from_utf16_lossy(&s);
                RegValue::String(if kind == REG_EXPAND_SZ { expand(&text) } else { text })
            }
            REG_MULTI_SZ => {
                let s = units();
                let mut parts: Vec<String> = s.split(|&c| c == 0).map(String::from_utf16_lossy).collect();
                // The terminating nulls leave empty strings at the end.
                while parts.last().is_some_and(|p| p.is_empty()) {
                    parts.pop();
                }
                RegValue::MultiString(parts)
            }
            REG_DWORD if data.len() >= 4 => RegValue::DWord(i32::from_le_bytes(data[..4].try_into().unwrap())),
            _ => RegValue::Binary(data),
        }))
    }

    fn set(&self, name: &str, kind: REG_VALUE_TYPE, data: &[u8]) -> Result<(), u32> {
        let name = wide(name);
        match unsafe { RegSetValueExW(self.hkey(), PCWSTR(name.as_ptr()), None, kind, Some(data)) }.0 {
            0 => Ok(()),
            e => Err(e),
        }
    }

    pub fn set_string(&self, name: &str, value: &str) -> Result<(), u32> {
        let bytes: Vec<u8> = wide(value).iter().flat_map(|c| c.to_le_bytes()).collect();
        self.set(name, REG_SZ, &bytes)
    }

    pub fn set_multi_string<S: AsRef<str>>(&self, name: &str, values: &[S]) -> Result<(), u32> {
        let mut units: Vec<u16> = Vec::new();
        for v in values {
            units.extend(v.as_ref().encode_utf16());
            units.push(0);
        }
        units.push(0);
        let bytes: Vec<u8> = units.iter().flat_map(|c| c.to_le_bytes()).collect();
        self.set(name, REG_MULTI_SZ, &bytes)
    }

    pub fn set_dword(&self, name: &str, value: i32) -> Result<(), u32> {
        self.set(name, REG_DWORD, &value.to_le_bytes())
    }

    /// Deletes the value; a missing one is no error (throwOnMissingValue: false).
    pub fn delete_value(&self, name: &str) -> Result<(), u32> {
        let name = wide(name);
        match unsafe { RegDeleteValueW(self.hkey(), PCWSTR(name.as_ptr())) }.0 {
            0 | ERROR_FILE_NOT_FOUND => Ok(()),
            e => Err(e),
        }
    }
}

impl Drop for RegKey {
    fn drop(&mut self) {
        let _ = unsafe { RegCloseKey(self.hkey()) };
    }
}

// Expands %VARIABLE% references.
fn expand(text: &str) -> String {
    let source = wide(text);
    let mut buffer = vec![0u16; 260];
    loop {
        let needed = unsafe { ExpandEnvironmentStringsW(PCWSTR(source.as_ptr()), Some(&mut buffer)) } as usize;
        if needed == 0 {
            return text.to_string();
        }
        if needed <= buffer.len() {
            return from_wide(&buffer);
        }
        buffer = vec![0u16; needed];
    }
}

fn open_or_none(path: &str) -> Option<RegKey> {
    RegKey::open(path).ok().flatten()
}

// --- Case-insensitive matching (device ids, services and GUIDs are ASCII) ----------------------------------------------

fn eq_ci(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn starts_with_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

// Byte index of the first match.
fn find_ci(s: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    s.as_bytes().windows(needle.len()).position(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

// --- Stored state -----------------------------------------------------------------------------------------------------

pub fn stored_instance() -> Option<String> {
    open_or_none(STATE_KEY)?.value("RadioInstanceId").ok().flatten()?.as_string().map(str::to_string)
}

pub fn set_stored_instance(value: Option<&str>) -> Result<(), u32> {
    let key = RegKey::create(STATE_KEY)?;
    match value {
        None => key.delete_value("RadioInstanceId"),
        Some(v) => key.set_string("RadioInstanceId", v),
    }
}

/// Every adapter instance Near bound to WinUSB, so each one gets its native driver back.
pub fn bound_instances() -> Vec<String> {
    open_or_none(STATE_KEY)
        .and_then(|k| k.value("BoundInstances").ok().flatten())
        .and_then(|v| v.as_multi_string().map(<[String]>::to_vec))
        .unwrap_or_default()
}

pub fn remember_bound(instance_id: &str) -> Result<(), u32> {
    let mut bound = bound_instances();
    if bound.iter().any(|b| eq_ci(b, instance_id)) {
        return Ok(());
    }
    let key = RegKey::create(STATE_KEY)?;
    bound.push(instance_id.to_string());
    key.set_multi_string("BoundInstances", &bound)
}

/// The instance has WinUSB as its driver, also while it is unplugged (read from its registry entry).
pub fn bound_to_win_usb(instance_id: &str) -> bool {
    open_or_none(&format!(r"{ENUM_KEY}\{instance_id}"))
        .and_then(|k| k.value("Service").ok().flatten())
        .is_some_and(|v| v.as_string().is_some_and(|s| eq_ci(s, "WinUSB")))
}

// WinUSB interface for a combined device's function, as the hub publishes USB_DEVICE_INTERFACE only for whole devices.
const FUNCTION_INTERFACE: &str = "{7b3c9a52-6e1d-4f0b-9c2a-5d8e1f4a6b37}";
const FUNCTION_INTERFACE_GUID: GUID = GUID::from_u128(0x7b3c9a52_6e1d_4f0b_9c2a_5d8e1f4a6b37);
const USB_DEVICE_INTERFACE_GUID: GUID = GUID::from_u128(0xa5dcbf10_6530_11d2_901f_00c04fb951ed);

/// WinUSB device path of a USB device instance (or of a combined device's function).
pub fn device_path(instance_id: &str) -> String {
    format!(
        r"\\?\{}#{}",
        instance_id.replace('\\', "#"),
        if is_function(instance_id) { FUNCTION_INTERFACE } else { USB_DEVICE_INTERFACE }
    )
}

// --- Device nodes -----------------------------------------------------------------------------------------------------

const CM_LOCATE_DEVNODE_PHANTOM: u32 = 1;

fn locate(instance_id: &str, flags: u32) -> Option<u32> {
    let id = wide(instance_id);
    let mut dev = 0u32;
    (unsafe { CM_Locate_DevNodeW(&mut dev, PCWSTR(id.as_ptr()), CM_LOCATE_DEVNODE_FLAGS(flags)) }.0 == 0).then_some(dev)
}

// (status, problem) of a devnode.
fn status(dev: u32) -> Option<(u32, u32)> {
    let mut status = CM_DEVNODE_STATUS_FLAGS(0);
    let mut problem = CM_PROB(0);
    (unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, dev, 0) }.0 == 0).then_some((status.0, problem.0))
}

fn parent(dev: u32) -> Option<u32> {
    let mut parent = 0u32;
    (unsafe { CM_Get_Parent(&mut parent, dev, 0) }.0 == 0).then_some(parent)
}

pub fn is_present(instance_id: &str) -> bool {
    locate(instance_id, 0).is_some()
}

/// Turned off in Device Manager (CM_PROB_DISABLED).
pub fn is_disabled(instance_id: &str) -> bool {
    locate(instance_id, 0).and_then(status).is_some_and(|(_, problem)| problem == 22)
}

pub fn is_on_win_usb(instance_id: &str) -> bool {
    get_service(instance_id).is_some_and(|s| eq_ci(&s, "WinUSB"))
}

/// New driver installed but not running (DN_NEED_RESTART), as something still has the adapter open.
pub fn needs_restart(instance_id: &str) -> bool {
    locate(instance_id, 0).and_then(status).is_some_and(|(status, _)| status & 0x0000_0100 /* DN_NEED_RESTART */ != 0)
}

/// Present, but its driver is not started or waits for a restart: its device interface will not appear on its own.
pub fn not_started(instance_id: &str) -> bool {
    const DN_STARTED: u32 = 0x8;
    const DN_NEED_RESTART: u32 = 0x100;
    locate(instance_id, 0).and_then(status).is_some_and(|(s, _)| s & DN_STARTED == 0 || s & DN_NEED_RESTART != 0)
}

/// The class of the WinUSB device interface `device_path` opens.
pub fn win_usb_interface_class(instance_id: &str) -> GUID {
    if is_function(instance_id) { FUNCTION_INTERFACE_GUID } else { USB_DEVICE_INTERFACE_GUID }
}

/// The adapter's WinUSB device interface exists, so it can be opened.
pub fn has_win_usb_interface(instance_id: &str) -> bool {
    !get_interfaces(&win_usb_interface_class(instance_id), Some(instance_id)).is_empty()
}

/// Some device has an interface of `class`.
pub fn interface_present(class: &GUID) -> bool {
    !get_interfaces(class, None).is_empty()
}

/// The instance's devnode status flags and problem code, for logs.
pub fn describe_state(instance_id: &str) -> String {
    let Some(dev) = locate(instance_id, 0) else { return "not present".into() };
    let Some((status, problem)) = status(dev) else { return "status unreadable".into() };
    format!(
        "devnode status 0x{status:08X}, problem {problem}, service {}",
        get_service_of(dev).unwrap_or_else(|| "none".into())
    )
}

/// Find's reason when no adapter can be taken over: only adapters not connected over USB (UART, SDIO).
pub const NOT_USB: &str = "not-usb";

/// Find's reason when there is no Bluetooth adapter at all.
pub const NO_ADAPTER: &str = "none";

/// The stored adapter if present, else a USB Bluetooth radio that is not a usbip-win2 device, preferring the one the
/// AirPods are paired on. None when there is none, with `NOT_USB` or `NO_ADAPTER` as the reason ("" otherwise).
pub fn find() -> (Option<String>, &'static str) {
    let mut reason = "";
    if let Some(stored) = stored_instance()
        && is_present(&stored)
    {
        return (Some(stored), reason);
    }
    // A previously bound adapter that is back runs on WinUSB, so Windows does not list it as a radio.
    for bound in bound_instances() {
        if is_present(&bound) && is_on_win_usb(&bound) {
            return (Some(bound), reason);
        }
    }
    let mut candidates: Vec<String> = Vec::new();
    reason = NO_ADAPTER;
    for path in get_interfaces(&RADIO_INTERFACE, None) {
        let Some(id) = get_interface_instance(&path) else { continue };
        if !starts_with_ci(&id, r"USB\VID_") {
            log::info("radio", format!("adapter {id} is not connected over USB"));
            reason = NOT_USB;
            continue;
        }
        if is_virtual(&id) {
            continue;
        }
        candidates.push(id);
    }
    if candidates.is_empty() {
        return (None, reason);
    }
    // Whole USB devices first; a combined device's Bluetooth function only when there is no other.
    candidates.sort_by_key(|id| is_function(id));
    for id in &candidates {
        if has_descendant(id, AAP_PREFIX, 3) {
            return (Some(id.clone()), reason);
        }
    }
    (Some(candidates.swap_remove(0)), reason)
}

/// The adapter is one function of a combined (composite) USB device: USB\VID_x&PID_y&MI_nn\...
pub fn is_function(instance_id: &str) -> bool {
    find_ci(instance_id, "&MI_").is_some()
}

/// Re-plugs the adapter by cycling its hub port, so it starts on its installed driver even while something has it
/// open. False when the hub refused.
pub fn cycle_port(instance_id: &str) -> bool {
    const IOCTL_USB_HUB_CYCLE_PORT: u32 = 0x0022_0444;
    let Some(mut dev) = locate(instance_id, 0) else { return false };
    // A function sits below its combined device (usbccgp), which owns the hub port: the whole device is re-plugged.
    if is_function(instance_id)
        && let Some(composite) = parent(dev)
    {
        dev = composite;
    }
    let Some(hub) = parent(dev) else { return false };
    let Some(hub_id) = get_instance_id(hub) else { return false };
    let mut port = 0u32;
    let mut size = 4u32;
    if unsafe {
        CM_Get_DevNode_Registry_PropertyW(
            dev,
            0x1D, // CM_DRP_ADDRESS: the hub port
            None,
            Some(&mut port as *mut u32 as *mut c_void),
            &mut size,
            0,
        )
    }
    .0 != 0
        || port == 0
    {
        return false;
    }
    for path in get_interfaces(&HUB_INTERFACE, Some(&hub_id)) {
        let name = wide(&path);
        let Ok(handle) = (unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                0x4000_0000, // GENERIC_WRITE
                FILE_SHARE_MODE(3),
                None,
                FILE_CREATION_DISPOSITION(3),
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        }) else {
            continue;
        };
        // USB_CYCLE_PORT_PARAMS: ConnectionIndex, StatusReturned.
        let mut p = [port, 0u32];
        let mut returned = 0u32;
        let result = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_USB_HUB_CYCLE_PORT,
                Some(p.as_ptr() as *const c_void),
                8,
                Some(p.as_mut_ptr() as *mut c_void),
                8,
                Some(&mut returned),
                None,
            )
        };
        let _ = unsafe { CloseHandle(handle) };
        let outcome = match &result {
            Ok(()) => "ok".to_string(),
            Err(e) => format!("Win32 error {}", error_code(e)),
        };
        log::info("radio", format!("re-plugged {instance_id} (hub {hub_id} port {port}): {outcome}"));
        return result.is_ok();
    }
    false
}

/// Forgets non-present nodes below `instance_id`, as Windows numbers a new device ("2- AirPods Pro") while a node of
/// the same name exists. `audio_only` keeps device, HID and LE nodes, whose removal can unpair them. Present nodes are
/// never touched; returns how many were removed.
pub fn forget_hidden_subtree(instance_id: &str, include_root: bool, audio_only: bool) -> i32 {
    EnumIndex::read().map_or(0, |index| index.forget_hidden_subtree(instance_id, include_root, audio_only))
}

/// Every device instance id under Enum, read once for several `forget_hidden_subtree` calls (the walk takes ~80 ms).
/// Sorted by instance name, so a node's children (the instances whose name starts with its ParentIdPrefix) are one run.
pub struct EnumIndex {
    root: RegKey,
    // (instance name in upper case, instance id)
    instances: Vec<(String, String)>,
}

impl EnumIndex {
    pub fn read() -> Option<EnumIndex> {
        let root = open_or_none(ENUM_KEY)?;
        let mut all: Vec<String> = Vec::new();
        for enumerator in root.subkey_names().unwrap_or_default() {
            let Some(e) = root.open_subkey(&enumerator, false).ok().flatten() else { continue };
            for device in e.subkey_names().unwrap_or_default() {
                let Some(d) = e.open_subkey(&device, false).ok().flatten() else { continue };
                for instance in d.subkey_names().unwrap_or_default() {
                    all.push(format!(r"{enumerator}\{device}\{instance}"));
                }
            }
        }
        Some(EnumIndex { root, instances: index_instances(all) })
    }

    /// As `forget_hidden_subtree`, on this index.
    pub fn forget_hidden_subtree(&self, instance_id: &str, include_root: bool, audio_only: bool) -> i32 {
        let mut found: Vec<String> = Vec::new();
        self.collect(instance_id, !audio_only, &mut found);
        forget_found(found, instance_id, include_root)
    }

    // Children first, so a parent is removed after its subtree; `take` marks a subtree to forget.
    fn collect(&self, id: &str, take: bool, found: &mut Vec<String>) {
        let Some(key) = self.root.open_subkey(id, false).ok().flatten() else { return };
        let Some(prefix) = key.value("ParentIdPrefix").ok().flatten().and_then(|v| v.as_string().map(str::to_string))
        else {
            return;
        };
        for child in children(&self.instances, &prefix) {
            let take_child = take || is_audio_profile(child);
            self.collect(child, take_child, found);
            if take_child {
                found.push(child.to_string());
            }
        }
    }
}

fn index_instances(all: Vec<String>) -> Vec<(String, String)> {
    let mut instances: Vec<(String, String)> = all
        .into_iter()
        .map(|id| (id.rsplit('\\').next().unwrap_or_default().to_ascii_uppercase(), id))
        .collect();
    instances.sort_unstable();
    instances
}

// The instances whose name starts with "<prefix>&".
fn children<'a>(instances: &'a [(String, String)], prefix: &str) -> impl Iterator<Item = &'a str> {
    let prefix = format!("{}&", prefix.to_ascii_uppercase());
    let start = instances.partition_point(|(name, _)| name.as_str() < prefix.as_str());
    instances[start..].iter().take_while(move |(name, _)| name.starts_with(&prefix)).map(|(_, id)| id.as_str())
}

fn forget_found(mut found: Vec<String>, instance_id: &str, include_root: bool) -> i32 {
    if include_root {
        found.push(instance_id.to_string());
    }
    let mut removed = 0;
    for id in &found {
        // Hidden only: a normal locate fails, a phantom locate succeeds.
        if locate(id, 0).is_none()
            && let Some(dev) = locate(id, CM_LOCATE_DEVNODE_PHANTOM)
            && unsafe { CM_Uninstall_DevNode(dev, 0) }.0 == 0
        {
            removed += 1;
        }
    }
    removed
}

const PAIRED_DEVICES_KEY: &str = r"SYSTEM\CurrentControlSet\Services\BTHPORT\Parameters\Devices";

/// Copies the Device ID of LE devices paired on the virtual adapter from their node names into the pairing, where
/// Windows stores it only for the native adapter; without it their HID part fails to start. Returns how many, or the
/// Win32 error of a registry access that failed.
pub fn carry_le_device_ids() -> Result<i32, u32> {
    let services = RegKey::open(&format!(r"{ENUM_KEY}\BTHLEDevice"))?;
    let paired = RegKey::open_writable(PAIRED_DEVICES_KEY)?;
    let (Some(services), Some(paired)) = (services, paired) else { return Ok(0) };
    let mut carried = 0;
    for name in services.subkey_names()? {
        let Some(m) = le_device_id(&name) else { continue };
        let Some(device) = paired.open_subkey(&m.address, true)? else { continue };
        if device.value("VID")?.is_some() {
            continue;
        }
        device.set_dword("VIDType", m.source)?;
        device.set_dword("VID", m.vid)?;
        device.set_dword("PID", m.pid)?;
        device.set_dword("Version", m.rev)?;
        carried += 1;
    }
    Ok(carried)
}

struct LeDeviceId {
    source: i32,
    vid: i32,
    pid: i32,
    rev: i32,
    address: String,
}

// The regex `_Dev_VID&(?<source>[0-9a-f]{2})(?<vid>[0-9a-f]{4})_PID&(?<pid>[0-9a-f]{4})_REV&(?<rev>[0-9a-f]{4})_
// (?<address>[0-9a-f]{12})$`, case-insensitive. Every part has a fixed length, so it matches exactly when the name's
// last 46 characters do.
fn le_device_id(name: &str) -> Option<LeDeviceId> {
    // '#' = one hex digit: source 9..11, vid 11..15, pid 20..24, rev 29..33, address 34..46.
    const TEMPLATE: &str = "_Dev_VID&######_PID&####_REV&####_############";
    let chars: Vec<char> = name.chars().collect();
    let tail = chars.get(chars.len().checked_sub(TEMPLATE.len())?..)?;
    for (t, &c) in TEMPLATE.chars().zip(tail) {
        let ok = match t {
            '#' => c.is_ascii_hexdigit(),
            _ => t.eq_ignore_ascii_case(&c),
        };
        if !ok {
            return None;
        }
    }
    let tail: String = tail.iter().collect();
    let hex = |range: std::ops::Range<usize>| i32::from_str_radix(&tail[range], 16).ok();
    Some(LeDeviceId {
        source: hex(9..11)?,
        vid: hex(11..15)?,
        pid: hex(20..24)?,
        rev: hex(29..33)?,
        address: tail[34..46].to_string(),
    })
}

/// Forgets the hidden twins on the other adapter of a device removed in Settings, which would keep its pairing alive.
/// Ignores devices that are only not present; returns how many nodes were forgotten.
pub fn forget_twins_of_removed(removed_id: &str) -> i32 {
    let Some(slash) = removed_id.rfind('\\') else { return 0 };
    let device = &removed_id[..slash];
    if !starts_with_ci(device, r"BTHLE\DEV_") && !starts_with_ci(device, r"BTHENUM\DEV_") {
        return 0;
    }
    let Some(instances) = open_or_none(&format!(r"{ENUM_KEY}\{device}")) else { return 0 };
    if instances.open_subkey(&removed_id[slash + 1..], false).ok().flatten().is_some() {
        return 0;
    }
    let mut forgotten = 0;
    for instance in instances.subkey_names().unwrap_or_default() {
        let twin = format!(r"{device}\{instance}");
        if !is_present(&twin) {
            forgotten += forget_hidden_subtree(&twin, true, false);
        }
    }
    forgotten
}

// --- Notifications ----------------------------------------------------------------------------------------------------

/// A CM_Register_Notification registration: `dispose` unregisters it, also on drop. Never
/// dispose it from inside its own callback.
pub struct Watch {
    inner: Mutex<Option<WatchInner>>,
}

// The CM_NOTIFY_FILTER size Windows expects.
const _: () = assert!(size_of::<CM_NOTIFY_FILTER>() == 416);

struct WatchInner {
    notify: isize,
    context: usize,
    free: unsafe fn(usize),
}

impl Watch {
    pub fn dispose(&self) {
        let Some(w) = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
        if w.notify != 0 {
            let _ = unsafe { CM_Unregister_Notification(HCMNOTIFICATION(w.notify as *mut c_void)) };
        }
        unsafe { (w.free)(w.context) };
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.dispose();
    }
}

unsafe fn free_box<T>(context: usize) {
    drop(unsafe { Box::from_raw(context as *mut T) });
}

fn register<T>(filter: &CM_NOTIFY_FILTER, context: Box<T>, callback: PCM_NOTIFY_CALLBACK) -> (Watch, u32) {
    let context = Box::into_raw(context) as usize;
    let mut notify = HCMNOTIFICATION::default();
    let cr = unsafe { CM_Register_Notification(filter, Some(context as *const c_void), callback, &mut notify) }.0;
    let watch = Watch {
        inner: Mutex::new(Some(WatchInner {
            notify: if cr == 0 { notify.0 as isize } else { 0 },
            context,
            free: free_box::<T>,
        })),
    };
    (watch, cr)
}

type OnRemoved = Arc<dyn Fn(&str) + Send + Sync>;

/// Calls `on_removed` on a new thread for every Bluetooth device node Windows removes.
pub fn watch_removed_bluetooth_devices(on_removed: impl Fn(&str) + Send + Sync + 'static) -> Watch {
    // CM_NOTIFY_FILTER: cbSize, Flags (CM_NOTIFY_FILTER_FLAG_ALL_DEVICE_INSTANCES), FilterType (2 = DEVICEINSTANCE).
    let filter = CM_NOTIFY_FILTER {
        cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
        Flags: 0x2,
        FilterType: CM_NOTIFY_FILTER_TYPE(2),
        ..Default::default()
    };
    let context: Box<OnRemoved> = Box::new(Arc::new(on_removed));
    let (watch, cr) = register(&filter, context, Some(on_instance_notify));
    if cr != 0 {
        log::warn("radio", format!("removed Bluetooth devices not watched: CONFIGRET {cr}"));
        watch.dispose();
    }
    watch
}

unsafe extern "system" fn on_instance_notify(
    _notify: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    data: *const CM_NOTIFY_EVENT_DATA,
    _size: u32,
) -> u32 {
    // CM_NOTIFY_ACTION_DEVICEINSTANCEREMOVED; CM_NOTIFY_EVENT_DATA has the instance id at offset 8.
    if action.0 == 9 {
        let start = unsafe { (data as *const u8).add(8) as *const u16 };
        let mut len = 0;
        while unsafe { *start.add(len) } != 0 {
            len += 1;
        }
        let id = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(start, len) });
        if starts_with_ci(&id, r"BTHLE\DEV_") || starts_with_ci(&id, r"BTHENUM\DEV_") {
            let on_removed = unsafe { &*(context as *const OnRemoved) }.clone();
            let _ = std::thread::Builder::new().name("removed device".into()).spawn(move || on_removed(&id));
        }
    }
    0
}

type OnArrival = Box<dyn Fn() + Send + Sync>;

/// Calls `on_arrival` (on Windows' notification thread: it must return at once) whenever a device interface of `class`
/// arrives. A watch that failed to register never calls: callers also check the state themselves.
pub fn watch_interface_arrival(class: GUID, on_arrival: impl Fn() + Send + Sync + 'static) -> Watch {
    // FilterType 0 = DEVICEINTERFACE, with the class in the union.
    let filter = CM_NOTIFY_FILTER {
        cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
        FilterType: CM_NOTIFY_FILTER_TYPE(0),
        u: CM_NOTIFY_FILTER_0 { DeviceInterface: CM_NOTIFY_FILTER_0_0 { ClassGuid: class } },
        ..Default::default()
    };
    let context: Box<OnArrival> = Box::new(Box::new(on_arrival));
    let (watch, cr) = register(&filter, context, Some(on_interface_notify));
    if cr != 0 {
        log::warn("radio", format!("device interface {class:?} not watched: CONFIGRET {cr}"));
        watch.dispose();
    }
    watch
}

unsafe extern "system" fn on_interface_notify(
    _notify: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    _data: *const CM_NOTIFY_EVENT_DATA,
    _size: u32,
) -> u32 {
    // CM_NOTIFY_ACTION_DEVICEINTERFACEARRIVAL.
    if action.0 == 0 {
        (unsafe { &*(context as *const OnArrival) })();
    }
    0
}

// Classic Bluetooth audio profiles: Windows creates one node per profile of a paired device,
// BTHENUM\{<16-bit UUID>-0000-1000-8000-00805f9b34fb}_..., and the audio endpoints below them.
const AUDIO_PROFILES: [&str; 10] = [
    "0000110a", "0000110b", // A2DP source, sink
    "0000110c", "0000110e", "0000110f", // AVRCP target, remote control, controller
    "0000111e", "0000111f", // Hands-Free, Hands-Free gateway
    "00001108", "00001112", "00001131", // Headset, headset gateway, headset HS
];

fn is_audio_profile(instance_id: &str) -> bool {
    let chars: Vec<char> = instance_id.chars().collect();
    if !starts_with_ci(instance_id, r"BTHENUM\{") || chars.len() < 17 {
        return false;
    }
    let uuid: String = chars[9..17].iter().collect();
    AUDIO_PROFILES.iter().any(|p| eq_ci(&uuid, p))
}

/// Other nodes of the adapter's USB model (for a function, the whole device's), e.g. the virtual adapter's.
pub fn other_instances(instance_id: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let Some(slash) = instance_id.rfind('\\') else { return ids };
    let mut device = instance_id[..slash].to_string();
    if let Some(function) = find_ci(&device, "&MI_") {
        device.truncate(function);
    }
    let Some(key) = open_or_none(&format!(r"{ENUM_KEY}\{device}")) else { return ids };
    for instance in key.subkey_names().unwrap_or_default() {
        let id = format!(r"{device}\{instance}");
        if !eq_ci(&id, instance_id) {
            ids.push(id);
        }
    }
    ids
}

// --- Driver install ---------------------------------------------------------------------------------------------------

/// Binds the in-box WinUSB driver. Returns whether Windows asked for a restart.
pub fn bind_win_usb(instance_id: &str) -> Result<bool, DeviceError> {
    log::info("radio", format!("binding WinUSB to {instance_id}"));
    if is_function(instance_id) {
        let key = RegKey::create(&format!(r"{ENUM_KEY}\{instance_id}\Device Parameters")).map_err(DeviceError::Win32)?;
        key.set_multi_string("DeviceInterfaceGUIDs", &[FUNCTION_INTERFACE]).map_err(DeviceError::Win32)?;
    }
    install(instance_id, true)
}

/// Installs the best-ranked compatible (native) driver again. Returns whether Windows asked for a restart.
pub fn restore_native(instance_id: &str) -> Result<bool, DeviceError> {
    log::info("radio", format!("restoring the native driver on {instance_id}"));
    install(instance_id, false)
}

/// Sets CONFIGFLAG_REINSTALL on an unplugged instance, so Windows installs its native driver on re-plug.
pub fn mark_for_reinstall(instance_id: &str) -> bool {
    const CM_DRP_CONFIGFLAGS: u32 = 0x0B;
    const CONFIGFLAG_REINSTALL: u32 = 0x20;
    let Some(dev) = locate(instance_id, CM_LOCATE_DEVNODE_PHANTOM) else { return false };
    let mut flags = 0u32;
    let mut size = 4u32;
    // No ConfigFlags value yet reads as 0.
    let _ = unsafe {
        CM_Get_DevNode_Registry_PropertyW(dev, CM_DRP_CONFIGFLAGS, None, Some(&mut flags as *mut u32 as *mut c_void), &mut size, 0)
    };
    flags |= CONFIGFLAG_REINSTALL;
    unsafe { CM_Set_DevNode_Registry_PropertyW(dev, CM_DRP_CONFIGFLAGS, Some(&flags as *const u32 as *const c_void), 4, 0) }.0
        == 0
}

struct DeviceInfoList(HDEVINFO);

impl Drop for DeviceInfoList {
    fn drop(&mut self) {
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

fn win32(e: windows::core::Error) -> DeviceError {
    DeviceError::Win32(error_code(&e))
}

fn install(instance_id: &str, win_usb: bool) -> Result<bool, DeviceError> {
    const SPDIT_CLASSDRIVER: u32 = 1;
    const SPDIT_COMPATDRIVER: u32 = 2;
    const DI_ENUMSINGLEINF: u32 = 0x0001_0000;
    const DI_FLAGSEX_ALLOWEXCLUDEDDRVS: u32 = 0x0000_0800;
    let set = DeviceInfoList(unsafe { SetupDiCreateDeviceInfoList(None, None) }.map_err(win32)?);
    let set = set.0;
    let id = wide(instance_id);
    let mut dev = SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
    unsafe { SetupDiOpenDeviceInfoW(set, PCWSTR(id.as_ptr()), None, 0, Some(&mut dev)) }.map_err(win32)?;
    let mut p = SP_DEVINSTALL_PARAMS_W { cbSize: size_of::<SP_DEVINSTALL_PARAMS_W>() as u32, ..Default::default() };
    unsafe { SetupDiGetDeviceInstallParamsW(set, Some(&dev), &mut p) }.map_err(win32)?;
    let mut kind = SPDIT_COMPATDRIVER;
    if win_usb {
        p.Flags.0 |= DI_ENUMSINGLEINF;
        p.FlagsEx.0 |= DI_FLAGSEX_ALLOWEXCLUDEDDRVS;
        let path: Vec<u16> = expand(r"%SystemRoot%\INF\winusb.inf").encode_utf16().collect();
        for (i, c) in p.DriverPath.iter_mut().enumerate() {
            *c = path.get(i).copied().unwrap_or(0);
        }
        kind = SPDIT_CLASSDRIVER;
        // WinUSB is a class driver of setup class USBDevice; the adapter is class Bluetooth. Switch the class
        // first, as Device Manager's "pick from a list" does. The native driver brings its own class back.
        let guid: Vec<u8> = wide(USB_DEVICE_CLASS_STRING).iter().flat_map(|c| c.to_le_bytes()).collect();
        unsafe { SetupDiSetDeviceRegistryPropertyW(set, &mut dev, SETUP_DI_REGISTRY_PROPERTY(0x8) /* SPDRP_CLASSGUID */, Some(&guid)) }
            .map_err(win32)?;
        dev.ClassGuid = USB_DEVICE_CLASS;
    }
    unsafe { SetupDiSetDeviceInstallParamsW(set, Some(&dev), &p) }.map_err(win32)?;
    unsafe { SetupDiBuildDriverInfoList(set, Some(&mut dev), SETUP_DI_DRIVER_TYPE(kind)) }.map_err(win32)?;
    if win_usb {
        let mut pick: Option<SP_DRVINFO_DATA_V2_W> = None;
        for i in 0.. {
            let mut di = SP_DRVINFO_DATA_V2_W { cbSize: size_of::<SP_DRVINFO_DATA_V2_W>() as u32, ..Default::default() };
            if unsafe { SetupDiEnumDriverInfoW(set, Some(&dev), SETUP_DI_DRIVER_TYPE(kind), i, &mut di) }.is_err() {
                break;
            }
            if find_ci(&from_wide(&di.Description), "WinUsb").is_some() {
                pick = Some(di);
                break;
            }
        }
        let Some(mut sel) = pick else {
            return Err(DeviceError::InvalidOperation("winusb.inf offers no WinUsb Device driver".into()));
        };
        unsafe { SetupDiSetSelectedDriverW(set, Some(&mut dev), Some(&mut sel)) }.map_err(win32)?;
    } else {
        unsafe { SetupDiCallClassInstaller(DI_FUNCTION(0x17) /* DIF_SELECTBESTCOMPATDRV */, set, Some(&dev)) }
            .map_err(win32)?;
    }
    let mut chosen = SP_DRVINFO_DATA_V2_W { cbSize: size_of::<SP_DRVINFO_DATA_V2_W>() as u32, ..Default::default() };
    unsafe { SetupDiGetSelectedDriverW(set, Some(&dev), &mut chosen) }.map_err(win32)?;
    let mut reboot = BOOL(0);
    unsafe { DiInstallDevice(None, set, &dev, Some(&chosen), DIINSTALLDEVICE_FLAGS(0), Some(&mut reboot)) }.map_err(win32)?;
    let restart = reboot.0 != 0;
    log::info(
        "radio",
        format!(
            "installed \"{}\" on {instance_id}, restart needed: {}",
            from_wide(&chosen.Description),
            if restart { "True" } else { "False" }
        ),
    );
    Ok(restart)
}

// usbip-win2's virtual devices hang under its UDE host controller (service usbip2_ude).
fn is_virtual(instance_id: &str) -> bool {
    let Some(mut dev) = locate(instance_id, 0) else { return false };
    for _ in 0..4 {
        let Some(parent) = parent(dev) else { break };
        if get_service_of(parent).is_some_and(|s| eq_ci(&s, "usbip2_ude")) {
            return true;
        }
        dev = parent;
    }
    false
}

fn has_descendant(instance_id: &str, prefix: &str, depth: i32) -> bool {
    locate(instance_id, 0).is_some_and(|dev| walk(dev, depth, prefix))
}

fn walk(node: u32, left: i32, prefix: &str) -> bool {
    let mut child = 0u32;
    if left == 0 || unsafe { CM_Get_Child(&mut child, node, 0) }.0 != 0 {
        return false;
    }
    loop {
        if get_instance_id(child).is_some_and(|id| starts_with_ci(&id, prefix)) || walk(child, left - 1, prefix) {
            return true;
        }
        let mut sibling = 0u32;
        if unsafe { CM_Get_Sibling(&mut sibling, child, 0) }.0 != 0 {
            return false;
        }
        child = sibling;
    }
}

fn get_service(instance_id: &str) -> Option<String> {
    locate(instance_id, 0).and_then(get_service_of)
}

fn get_service_of(dev: u32) -> Option<String> {
    let mut buffer = [0u16; 256];
    let mut size = (buffer.len() * 2) as u32;
    (unsafe {
        CM_Get_DevNode_Registry_PropertyW(dev, 5 /* CM_DRP_SERVICE */, None, Some(buffer.as_mut_ptr() as *mut c_void), &mut size, 0)
    }
    .0 == 0)
        .then(|| from_wide(&buffer))
}

fn get_instance_id(dev: u32) -> Option<String> {
    let mut buffer = [0u16; 201];
    (unsafe { CM_Get_Device_IDW(dev, &mut buffer, 0) }.0 == 0).then(|| from_wide(&buffer))
}

fn get_interface_instance(path: &str) -> Option<String> {
    let key = DEVPROPKEY { fmtid: GUID::from_u128(0x78c34fc8_104a_4aca_9ea4_524d52996e57), pid: 256 };
    let name = wide(path);
    let mut id = [0u16; 201];
    let mut size = (id.len() * 2) as u32;
    let mut kind = DEVPROPTYPE(0);
    let cr = unsafe {
        CM_Get_Device_Interface_PropertyW(PCWSTR(name.as_ptr()), &key, &mut kind, Some(id.as_mut_ptr() as *mut u8), &mut size, 0)
    };
    (cr.0 == 0 && kind.0 == 0x12).then(|| from_wide(&id))
}

fn get_interfaces(class: &GUID, device_id: Option<&str>) -> Vec<String> {
    let id = device_id.map(wide);
    let id = id.as_ref().map_or(PCWSTR::null(), |w| PCWSTR(w.as_ptr()));
    let mut length = 0u32;
    if unsafe { CM_Get_Device_Interface_List_SizeW(&mut length, class, id, CM_GET_DEVICE_INTERFACE_LIST_FLAGS(0)) }.0 != 0
        || length <= 1
    {
        return Vec::new();
    }
    let mut buffer = vec![0u16; length as usize];
    if unsafe { CM_Get_Device_Interface_ListW(class, id, &mut buffer, CM_GET_DEVICE_INTERFACE_LIST_FLAGS(0)) }.0 != 0 {
        return Vec::new();
    }
    buffer.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

// --- Removal of the adapter -------------------------------------------------------------------------------------------

struct RemovalContext {
    on_remove: Box<dyn Fn() + Send + Sync>,
    fired: AtomicBool,
}

/// Runs `on_remove` once when Windows wants to remove the device behind `handle` (the device file's HANDLE value, see
/// `WinUsbDevice::file`). It must close the handle before returning, or Windows refuses the removal; dispose the watch
/// only after that.
pub fn watch_removal(handle: isize, on_remove: impl Fn() + Send + Sync + 'static) -> Watch {
    // CM_NOTIFY_FILTER: cbSize, Flags, FilterType (1 = DEVICEHANDLE), Reserved, then the handle in the union.
    let filter = CM_NOTIFY_FILTER {
        cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
        FilterType: CM_NOTIFY_FILTER_TYPE(1),
        u: CM_NOTIFY_FILTER_0 { DeviceHandle: CM_NOTIFY_FILTER_0_1 { hTarget: HANDLE(handle as *mut c_void) } },
        ..Default::default()
    };
    let context = Box::new(RemovalContext { on_remove: Box::new(on_remove), fired: AtomicBool::new(false) });
    let (watch, cr) = register(&filter, context, Some(on_notify));
    if cr != 0 {
        log::warn("radio", format!("removal of the adapter not watched: CONFIGRET {cr}"));
        watch.dispose();
    }
    watch
}

unsafe extern "system" fn on_notify(
    _notify: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    _data: *const CM_NOTIFY_EVENT_DATA,
    _size: u32,
) -> u32 {
    // CM_NOTIFY_ACTION_DEVICEQUERYREMOVE (2) or DEVICEREMOVEPENDING (4, already unplugged).
    if action.0 == 2 || action.0 == 4 {
        let watch = unsafe { &*(context as *const RemovalContext) };
        if !watch.fired.swap(true, Ordering::SeqCst) {
            (watch.on_remove)();
        }
    }
    0
}
