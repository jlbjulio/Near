//! Win32 and Bluetooth calls the app shares: device lookup, service state, KS one-shot disconnect, Hands-Free mic
//! check, FTZ/DAZ, and the COM helpers (ensure_mta, find_container_id).
#![allow(dead_code)]

use crate::app_core::log;
use std::{
    ffi::c_void,
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use windows::{
    Win32::{
        Devices::{
            Bluetooth::{
                BLUETOOTH_ADDRESS, BLUETOOTH_ADDRESS_0, BLUETOOTH_DEVICE_INFO, BLUETOOTH_FIND_RADIO_PARAMS,
                BluetoothEnumerateInstalledServices, BluetoothFindFirstRadio, BluetoothFindNextRadio,
                BluetoothFindRadioClose, BluetoothGetDeviceInfo, BluetoothSetServiceState,
            },
            DeviceAndDriverInstallation::{
                CM_GET_DEVICE_INTERFACE_LIST_FLAGS, CM_Get_DevNode_PropertyW, CM_Get_Device_ID_List_SizeW,
                CM_Get_Device_ID_ListW, CM_Get_Device_Interface_List_SizeW, CM_Get_Device_Interface_ListW,
                CM_LOCATE_DEVNODE_FLAGS, CM_Locate_DevNodeW,
                CM_MapCrToWin32Err, CM_NOTIFY_ACTION, CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER, CM_NOTIFY_FILTER_0,
                CM_NOTIFY_FILTER_0_1, CM_NOTIFY_FILTER_TYPE, CM_Register_Notification, CM_Unregister_Notification,
                CONFIGRET, HCMNOTIFICATION,
            },
            Properties::DEVPROPTYPE,
        },
        Foundation::{
            CloseHandle as Win32CloseHandle, DEVPROPKEY, GetLastError, HANDLE, HLOCAL,
            LocalFree, PROPERTYKEY, S_OK,
        },
        Media::{
            Audio::{
                AudioSessionStateActive, DEVICE_STATE, DEVICE_STATE_ACTIVE, DEVICE_STATE_UNPLUGGED, IAudioSessionManager2,
                IDeviceTopology, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eAll, eCapture,
            },
            KernelStreaming::{
                IKsControl, KSIDENTIFIER, KSIDENTIFIER_0, KSIDENTIFIER_0_0, KSPROPERTY_BTAUDIO,
                KSPROPERTY_ONESHOT_DISCONNECT, KSPROPERTY_ONESHOT_RECONNECT, KSPROPSETID_BtAudio,
            },
        },
        Security::Cryptography::{CRYPT_INTEGER_BLOB, CryptProtectData, CryptUnprotectData},
        Storage::FileSystem::{
            CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        },
        System::{
            Com::{
                CLSCTX_ALL, CoCreateInstance, CoIncrementMTAUsage, STGM_READ,
                StructuredStorage::{PROPVARIANT, PropVariantClear},
            },
            SystemInformation::GetSystemCpuSetInformation,
            Threading::{
                AvSetMmThreadCharacteristicsW, GetCurrentProcess, GetCurrentThread, PROCESS_INFORMATION_CLASS,
                SetProcessDefaultCpuSets, SetProcessInformation, SetThreadInformation, SetThreadSelectedCpuSets,
                THREAD_INFORMATION_CLASS,
            },
            Variant::VT_CLSID,
        },
    },
    core::{GUID, HRESULT, PCWSTR, w},
};

pub const ERROR_SUCCESS: u32 = 0;
pub const ERROR_INVALID_PARAMETER: u32 = 87;
pub const ERROR_MORE_DATA: u32 = 234;
pub const ERROR_SERVICE_DOES_NOT_EXIST: u32 = 1060;
pub const ERROR_DEVICE_NOT_CONNECTED: u32 = 1167;
pub const ERROR_NOT_FOUND: u32 = 1168;
pub const E_INVALID_ARG: u32 = 0x80070057;

const FILE_READ_ATTRIBUTES: u32 = 0x80;

const CR_SUCCESS: CONFIGRET = CONFIGRET(0);
const CR_BUFFER_SMALL: CONFIGRET = CONFIGRET(0x1A);

pub const RADIO_INTERFACE: GUID = GUID::from_u128(0x0850302A_B344_4FDA_9BE9_90576B8D46F0);
pub const HCI_EVENT: GUID = GUID::from_u128(0xFC240062_1541_49BE_B463_84C4DCD7BF7F);
// AAP service devnodes: Windows creates one per paired AirPods and radio, driver or not.
// The instance id ends in "&" + address + "_C...".
pub const AAP_SERVICE_PREFIX: &str = r"BTHENUM\{74EC2172-0BAD-4D01-8F77-997B2BE0722A}";

/// A COM object shared across threads. Only for agile / both-threaded objects (MMDevice API, audio endpoint volume),
/// used from MTA threads.
pub struct Agile<T>(pub T);
unsafe impl<T> Send for Agile<T> {}
unsafe impl<T> Sync for Agile<T> {}

pub fn close_handle(handle: HANDLE) -> bool {
    unsafe { Win32CloseHandle(handle).is_ok() }
}

fn last_error() -> u32 {
    unsafe { GetLastError().0 }
}

#[repr(C)]
struct PowerThrottlingState {
    version: u32,
    control_mask: u32,
    state_mask: u32,
}

/// False opts the process out of EcoQoS throttling; true lets Windows decide again.
pub fn set_speed_throttling(allowed: bool) {
    // ProcessPowerThrottling = 4. ControlMask 1 with StateMask 0 disables throttling; ControlMask 0 restores the default.
    let state = PowerThrottlingState { version: 1, control_mask: if allowed { 0 } else { 1 }, state_mask: 0 };
    let ok = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            PROCESS_INFORMATION_CLASS(4),
            &state as *const _ as *const c_void,
            size_of::<PowerThrottlingState>() as u32,
        )
        .is_ok()
    };
    if !ok {
        log::warn(
            "native",
            format!("power throttling {} not set: Win32 error {}", if allowed { "default" } else { "off" }, last_error()),
        );
    }
}

// CPU set IDs of the highest efficiency class (performance cores); None when every core has the same class.
fn performance_cpu_sets() -> Option<&'static [u32]> {
    static SETS: OnceLock<Option<Vec<u32>>> = OnceLock::new();
    SETS.get_or_init(read_performance_cpu_sets).as_deref()
}

/// True restricts every thread of the process without its own CPU sets (thread pool, ONNX Runtime and DeepFilter
/// workers) to performance cores; false lets Windows schedule them anywhere again. Nothing on CPUs without E-cores.
pub fn set_performance_cores_only(on: bool) {
    let Some(ids) = performance_cpu_sets() else {
        return;
    };
    let ok = unsafe { SetProcessDefaultCpuSets(GetCurrentProcess(), if on { Some(ids) } else { None }).as_bool() };
    if !ok {
        log::warn(
            "native",
            format!("performance cores {} not set: Win32 error {}", if on { "only" } else { "default" }, last_error()),
        );
    }
}

/// Makes the calling thread a real-time audio thread for its lifetime: MMCSS "Pro Audio" priority, no power
/// throttling, and performance cores only.
pub fn make_audio_thread() {
    let mut task_index = 0u32;
    if unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index) }.is_err() {
        log::warn("native", format!("MMCSS Pro Audio not set: Win32 error {}", last_error()));
    }
    // ThreadPowerThrottling = 3; ControlMask EXECUTION_SPEED with StateMask 0 = never throttled (HighQoS).
    let state = PowerThrottlingState { version: 1, control_mask: 1, state_mask: 0 };
    let ok = unsafe {
        SetThreadInformation(
            GetCurrentThread(),
            THREAD_INFORMATION_CLASS(3),
            &state as *const _ as *const c_void,
            size_of::<PowerThrottlingState>() as u32,
        )
        .is_ok()
    };
    if !ok {
        log::warn("native", format!("thread power throttling not disabled: Win32 error {}", last_error()));
    }
    let Some(ids) = performance_cpu_sets() else {
        return;
    };
    if !unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids) }.as_bool() {
        log::warn("native", format!("thread CPU sets not set: Win32 error {}", last_error()));
    }
}

// SYSTEM_CPU_SET_INFORMATION entries: Size u32 @0, Type u32 @4 (0 = CpuSetInformation), Id u32 @8,
// EfficiencyClass u8 @18 (higher = faster).
fn read_performance_cpu_sets() -> Option<Vec<u32>> {
    let mut length = 0u32;
    unsafe {
        let _ = GetSystemCpuSetInformation(None, 0, &mut length, None, None);
    }
    // u64 storage keeps the entries aligned.
    let mut storage = vec![0u64; (length as usize).div_ceil(8)];
    let ok = unsafe {
        GetSystemCpuSetInformation(Some(storage.as_mut_ptr().cast()), length, &mut length, None, None).as_bool()
    };
    if !ok {
        log::warn("native", format!("CPU sets not read: Win32 error {}", last_error()));
        return None;
    }
    let buffer = unsafe { std::slice::from_raw_parts(storage.as_ptr() as *const u8, length as usize) };
    let read_u32 = |at: usize| u32::from_le_bytes(buffer[at..at + 4].try_into().unwrap());
    let mut ids = Vec::new();
    let mut best = 0u8;
    let mut mixed = false;
    let mut offset = 0usize;
    while offset + 19 <= length as usize {
        let size = read_u32(offset) as i32;
        if size <= 0 {
            break;
        }
        if read_u32(offset + 4) == 0 {
            let efficiency = buffer[offset + 18];
            if !ids.is_empty() && efficiency != best {
                mixed = true;
            }
            if ids.is_empty() || efficiency > best {
                best = efficiency;
                ids.clear();
            }
            if efficiency == best {
                ids.push(read_u32(offset + 8));
            }
        }
        offset += size as usize;
    }
    log::info(
        "native",
        &if mixed {
            format!("performance cores: {} CPU sets of efficiency class {}", ids.len(), best)
        } else {
            "no efficiency cores".to_string()
        },
    );
    if mixed { Some(ids) } else { None }
}

// ---- Configuration manager ----

pub const CM_NOTIFY_FILTER_TYPE_DEVICE_INTERFACE: i32 = 0;
pub const CM_NOTIFY_FILTER_TYPE_DEVICE_HANDLE: i32 = 1;
pub const CM_NOTIFY_FILTER_TYPE_DEVICE_INSTANCE: i32 = 2;
pub const CM_NOTIFY_FILTER_FLAG_ALL_DEVICE_INSTANCES: u32 = 0x2;
pub const CM_NOTIFY_ACTION_INTERFACE_ARRIVAL: i32 = 0;
pub const CM_NOTIFY_ACTION_INTERFACE_REMOVAL: i32 = 1;
pub const CM_NOTIFY_ACTION_DEVICE_REMOVE_COMPLETE: i32 = 5;
pub const CM_NOTIFY_ACTION_DEVICE_CUSTOM_EVENT: i32 = 6;
pub const CM_NOTIFY_ACTION_DEVICE_INSTANCE_ENUMERATED: i32 = 7;
pub const CM_NOTIFY_ACTION_DEVICE_INSTANCE_STARTED: i32 = 8;
pub const CM_NOTIFY_ACTION_DEVICE_INSTANCE_REMOVED: i32 = 9;

// CM_NOTIFY_EVENT_DATA (x64): FilterType @0, ClassGuid/EventGuid @8, SymbolicLink @24 (interface),
// NameOffset @24, DataSize @28, Data @32 (handle), InstanceId @8 (instance).
pub const EVENT_GUID_OFFSET: usize = 8;
pub const SYMBOLIC_LINK_OFFSET: usize = 24;
pub const EVENT_DATA_SIZE_OFFSET: usize = 28;
pub const EVENT_DATA_OFFSET: usize = 32;
pub const INSTANCE_ID_OFFSET: usize = 8;

/// A CM_Register_Notification callback: (notify, context, action, event data, event data size) -> 0.
pub type NotifyCallback = unsafe extern "system" fn(
    HCMNOTIFICATION,
    *const c_void,
    CM_NOTIFY_ACTION,
    *const CM_NOTIFY_EVENT_DATA,
    u32,
) -> u32;

/// Reads a NUL-terminated UTF-16 string at `p`.
///
/// # Safety
/// `p` must point to a NUL-terminated UTF-16 string.
pub unsafe fn read_wide(p: *const u16) -> String {
    let mut length = 0;
    while unsafe { *p.add(length) } != 0 {
        length += 1;
    }
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, length) })
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

// Splits a REG_MULTI_SZ-style list (strings separated by NUL, ended by an empty one).
fn split_multi(buffer: &[u16]) -> Vec<String> {
    let mut list = Vec::new();
    let mut rest = buffer;
    while let Some(end) = rest.iter().position(|&c| c == 0) {
        if end == 0 {
            break;
        }
        list.push(String::from_utf16_lossy(&rest[..end]));
        rest = &rest[end + 1..];
    }
    list
}

/// Unregisters a notification from one of the register functions; 0 is ignored by the callers.
pub fn cm_unregister_notification(notify: isize) -> u32 {
    unsafe { CM_Unregister_Notification(HCMNOTIFICATION(notify as *mut c_void)).0 }
}

fn register(filter: &CM_NOTIFY_FILTER, context: *const c_void, callback: NotifyCallback) -> isize {
    let mut notify = HCMNOTIFICATION::default();
    let result = unsafe { CM_Register_Notification(filter, Some(context), Some(callback), &mut notify) };
    if result == CR_SUCCESS { notify.0 as isize } else { 0 }
}

fn new_filter(filter_type: i32, flags: u32, u: CM_NOTIFY_FILTER_0) -> CM_NOTIFY_FILTER {
    CM_NOTIFY_FILTER {
        cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
        Flags: flags,
        FilterType: CM_NOTIFY_FILTER_TYPE(filter_type),
        Reserved: 0,
        u,
    }
}

pub fn get_interfaces(interface_class: &GUID) -> Vec<String> {
    loop {
        let mut length = 0u32;
        if unsafe {
            CM_Get_Device_Interface_List_SizeW(
                &mut length,
                interface_class,
                PCWSTR::null(),
                CM_GET_DEVICE_INTERFACE_LIST_FLAGS(0),
            )
        } != CR_SUCCESS
            || length <= 1
        {
            return Vec::new();
        }
        let mut buffer = vec![0u16; length as usize];
        let result = unsafe {
            CM_Get_Device_Interface_ListW(
                interface_class,
                PCWSTR::null(),
                &mut buffer,
                CM_GET_DEVICE_INTERFACE_LIST_FLAGS(0),
            )
        };
        if result == CR_BUFFER_SMALL {
            continue;
        }
        if result != CR_SUCCESS {
            return Vec::new();
        }
        return split_multi(&buffer);
    }
}

/// Registers for custom events (HCI link changes) of the device at `path`.
pub fn register_handle_notification(path: &str, context: *const c_void, callback: NotifyCallback) -> isize {
    let path = wide(path);
    let Ok(handle) = (unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }) else {
        return 0;
    };
    let mut u = CM_NOTIFY_FILTER_0::default();
    u.DeviceHandle = CM_NOTIFY_FILTER_0_1 { hTarget: handle };
    let filter = new_filter(CM_NOTIFY_FILTER_TYPE_DEVICE_HANDLE, 0, u);
    // The handle may be closed once registration returns.
    let notify = register(&filter, context, callback);
    close_handle(handle);
    notify
}

const CM_GETIDLIST_FILTER_ENUMERATOR: u32 = 0x1;
const CM_GETIDLIST_FILTER_PRESENT: u32 = 0x100;
const CM_LOCATE_DEVNODE_NORMAL: u32 = 0;
const CM_LOCATE_DEVNODE_PHANTOM: u32 = 1;
const DEVPROP_TYPE_BYTE: u32 = 0x03;
const DEVPROP_TYPE_UINT16: u32 = 0x05;
const DEVPROP_TYPE_FILETIME: u32 = 0x10;
const DEVPROP_TYPE_STRING: u32 = 0x12;
const DEVPROP_TYPE_GUID: u32 = 0x0D;
const MAX_DEVICE_ID_LENGTH: usize = 200;

const FIRST_INSTALL_DATE: DEVPROPKEY =
    DEVPROPKEY { fmtid: GUID::from_u128(0x83da6326_97a6_4088_9453_a1923f573b29), pid: 101 };
const INSTALL_DATE: DEVPROPKEY =
    DEVPROPKEY { fmtid: GUID::from_u128(0x83da6326_97a6_4088_9453_a1923f573b29), pid: 100 };
const DEVICE_INSTANCE_ID: DEVPROPKEY =
    DEVPROPKEY { fmtid: GUID::from_u128(0x78c34fc8_104a_4aca_9ea4_524d52996e57), pid: 256 };
const DEVPKEY_DEVICE_CONTAINER_ID: DEVPROPKEY =
    DEVPROPKEY { fmtid: GUID::from_u128(0x8c7ed206_3f8a_4827_b3ab_ae9e1faefc6c), pid: 2 };
const PKEY_DEVICE_CONTAINER_ID: PROPERTYKEY =
    PROPERTYKEY { fmtid: GUID::from_u128(0x8c7ed206_3f8a_4827_b3ab_ae9e1faefc6c), pid: 2 };

fn locate(id: &str, flags: u32) -> Option<u32> {
    let id = wide(id);
    let mut dev_inst = 0u32;
    (unsafe { CM_Locate_DevNodeW(&mut dev_inst, PCWSTR(id.as_ptr()), CM_LOCATE_DEVNODE_FLAGS(flags)) } == CR_SUCCESS)
        .then_some(dev_inst)
}

/// Install dates of the device's BTHENUM\DEV_<MAC> entries, present or not (one per radio instance used). The usbip
/// radio is a new devnode at every takeover, so only the entries that outlive it (the native radio's) keep a date;
/// removing the pair in Settings forgets every entry, and pairing again creates a newer one.
pub fn get_device_entry_dates(address: u64) -> Vec<SystemTime> {
    get_device_ids(&format!("BTHENUM\\DEV_{address:012X}\\"), CM_GETIDLIST_FILTER_ENUMERATOR)
        .iter()
        .filter_map(|id| locate(id, CM_LOCATE_DEVNODE_PHANTOM))
        .filter_map(|dev_inst| read_file_time(dev_inst, &FIRST_INSTALL_DATE).or_else(|| read_file_time(dev_inst, &INSTALL_DATE)))
        .collect()
}

/// Bluetooth SIG company ID from the device's Device ID record (Apple 0x004C, Samsung 0x0075), read from any of its
/// BTHENUM\DEV_<MAC> entries; None when it has no record or the ID was assigned by the USB-IF.
pub fn bluetooth_vendor_id(address: u64) -> Option<u16> {
    const VENDOR_ID_SOURCE: DEVPROPKEY =
        DEVPROPKEY { fmtid: GUID::from_u128(0x2bd67d8b_8beb_48d5_87e0_6cda3428040a), pid: 6 };
    const VENDOR_ID: DEVPROPKEY = DEVPROPKEY { fmtid: GUID::from_u128(0x2bd67d8b_8beb_48d5_87e0_6cda3428040a), pid: 7 };
    const BLUETOOTH_SIG: u8 = 1;
    get_device_ids(&format!("BTHENUM\\DEV_{address:012X}\\"), CM_GETIDLIST_FILTER_ENUMERATOR).iter().find_map(|id| {
        let dev_inst = locate(id, CM_LOCATE_DEVNODE_PHANTOM)?;
        let source: u8 = read_property(dev_inst, &VENDOR_ID_SOURCE, DEVPROP_TYPE_BYTE)?;
        (source == BLUETOOTH_SIG).then(|| read_property::<u16>(dev_inst, &VENDOR_ID, DEVPROP_TYPE_UINT16)).flatten()
    })
}

/// Whether Windows lists a service entry (BTHENUM\{uuid}..., present or not) of the device: one exists for every
/// service record it found at pairing, driver or not, so no radio traffic is needed.
pub fn has_service_entry(address: u64, service: &GUID) -> bool {
    any_service_entry(address, service, CM_GETIDLIST_FILTER_ENUMERATOR)
}

/// Whether the device's service entry is present: Windows removes it while the service is turned off for the device
/// (Services tab of the device, or BluetoothSetServiceState).
pub fn has_present_service_entry(address: u64, service: &GUID) -> bool {
    any_service_entry(address, service, CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT)
}

fn any_service_entry(address: u64, service: &GUID, filter: u32) -> bool {
    let suffix = format!("&{address:012X}_");
    get_device_ids(&service_prefix(service), filter).iter().any(|id| id.to_ascii_uppercase().contains(&suffix))
}

fn service_prefix(service: &GUID) -> String {
    format!("BTHENUM\\{{{service:?}}}")
}

fn read_property<T: Copy + Default>(dev_inst: u32, key: &DEVPROPKEY, expected: u32) -> Option<T> {
    let mut value = T::default();
    let mut size = size_of::<T>() as u32;
    let mut kind = DEVPROPTYPE::default();
    (unsafe { CM_Get_DevNode_PropertyW(dev_inst, key, &mut kind, Some((&mut value as *mut T).cast()), &mut size, 0) }
        == CR_SUCCESS
        && kind.0 == expected
        && size == size_of::<T>() as u32)
        .then_some(value)
}

/// Present BTHENUM instance ids starting with `prefix`, ignoring case.
pub fn get_present_device_ids(prefix: &str) -> Vec<String> {
    get_device_ids(prefix, CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT)
}

fn starts_with_ignore_case(text: &str, prefix: &str) -> bool {
    text.len() >= prefix.len()
        && text.is_char_boundary(prefix.len())
        && text[..prefix.len()].eq_ignore_ascii_case(prefix)
}

pub(crate) fn bthenum_ids(flags: u32) -> Result<Vec<String>, CONFIGRET> {
    loop {
        let mut length = 0u32;
        let result = unsafe { CM_Get_Device_ID_List_SizeW(&mut length, w!("BTHENUM"), flags) };
        if result != CR_SUCCESS {
            return Err(result);
        }
        if length <= 1 {
            return Ok(Vec::new());
        }
        let mut buffer = vec![0u16; length as usize];
        let result = unsafe { CM_Get_Device_ID_ListW(w!("BTHENUM"), &mut buffer, flags) };
        if result == CR_BUFFER_SMALL {
            continue;
        }
        if result != CR_SUCCESS {
            return Err(result);
        }
        return Ok(split_multi(&buffer));
    }
}

fn get_device_ids(prefix: &str, flags: u32) -> Vec<String> {
    bthenum_ids(flags)
        .unwrap_or_default()
        .into_iter()
        .filter(|id| starts_with_ignore_case(id, prefix))
        .collect()
}

fn new_device_info(address: u64) -> BluetoothDeviceInfo {
    BluetoothDeviceInfo {
        dwSize: size_of::<BluetoothDeviceInfo>() as u32,
        Address: BLUETOOTH_ADDRESS { Anonymous: BLUETOOTH_ADDRESS_0 { ullLong: address } },
        ..Default::default()
    }
}

/// DateTime.FromFileTimeUtc: 100 ns ticks since 1601-01-01 UTC.
pub fn from_file_time(value: i64) -> SystemTime {
    const UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;
    let ticks = value - UNIX_EPOCH_TICKS;
    if ticks >= 0 {
        UNIX_EPOCH + Duration::from_nanos(ticks as u64 * 100)
    } else {
        UNIX_EPOCH - Duration::from_nanos(ticks.unsigned_abs() * 100)
    }
}

fn read_file_time(dev_inst: u32, key: &DEVPROPKEY) -> Option<SystemTime> {
    let mut value = 0i64;
    let mut size = size_of::<i64>() as u32;
    let mut kind = DEVPROPTYPE::default();
    (unsafe { CM_Get_DevNode_PropertyW(dev_inst, key, &mut kind, Some((&mut value as *mut i64).cast()), &mut size, 0) }
        == CR_SUCCESS
        && kind.0 == DEVPROP_TYPE_FILETIME
        && size == size_of::<i64>() as u32)
        .then(|| from_file_time(value))
}

pub fn register_interface_notification(interface_class: &GUID, context: *const c_void, callback: NotifyCallback) -> isize {
    let mut u = CM_NOTIFY_FILTER_0::default();
    u.DeviceInterface.ClassGuid = *interface_class;
    register(&new_filter(CM_NOTIFY_FILTER_TYPE_DEVICE_INTERFACE, 0, u), context, callback)
}

/// Registers for events of every device instance (ALL_DEVICE_INSTANCES requires an empty instance id).
/// Callers filter by the id at `INSTANCE_ID_OFFSET`.
pub fn register_device_instance_notification(context: *const c_void, callback: NotifyCallback) -> isize {
    register(
        &new_filter(
            CM_NOTIFY_FILTER_TYPE_DEVICE_INSTANCE,
            CM_NOTIFY_FILTER_FLAG_ALL_DEVICE_INSTANCES,
            CM_NOTIFY_FILTER_0::default(),
        ),
        context,
        callback,
    )
}

// ---- Bluetooth (BluetoothApis.dll) ----

pub type BluetoothDeviceInfo = BLUETOOTH_DEVICE_INFO;

/// `count` is in/out (capacity in, entries out); `services` holds at least `count` entries, or is None to ask for
/// the count.
pub fn bluetooth_enumerate_installed_services(
    radio: HANDLE,
    info: &BluetoothDeviceInfo,
    count: &mut u32,
    services: Option<&mut [GUID]>,
) -> u32 {
    let services = services.map(|s| {
        *count = (*count).min(s.len() as u32);
        s.as_mut_ptr()
    });
    unsafe { BluetoothEnumerateInstalledServices(Some(radio), info, count, services) }
}

pub fn bluetooth_set_service_state(radio: HANDLE, info: &BluetoothDeviceInfo, service: &GUID, flags: u32) -> u32 {
    unsafe { BluetoothSetServiceState(Some(radio), info, service, flags) }
}

/// Finds a paired device on any radio without paging; on success the caller must close the radio (`close_handle`).
pub fn try_find_paired_device(address: u64) -> Option<(HANDLE, BluetoothDeviceInfo)> {
    let parameters = BLUETOOTH_FIND_RADIO_PARAMS { dwSize: size_of::<u32>() as u32 };
    let mut radio = HANDLE::default();
    let find = unsafe { BluetoothFindFirstRadio(&parameters, &mut radio) }.ok()?;
    let found = loop {
        let mut info = new_device_info(address);
        if unsafe { BluetoothGetDeviceInfo(Some(radio), &mut info) } == ERROR_SUCCESS {
            break Some((radio, info));
        }
        close_handle(radio);
        if unsafe { BluetoothFindNextRadio(find, &mut radio) }.is_err() {
            break None;
        }
    };
    unsafe {
        let _ = BluetoothFindRadioClose(find);
    }
    found
}

/// The stereo audio (A2DP sink) service.
pub const A2DP_SINK: GUID = GUID::from_u128(0x0000110B_0000_1000_8000_00805F9B34FB);

/// Turns the pair's A2DP sink service off and on again in Windows, which sets its stereo audio up from scratch while the
/// link and the AAP session stay up (a few seconds of silence). None when the pair is not found or was just
/// reconnected, else the two results. One reconnect at a time: the mic, the lost-output heal and the stereo check
/// all call this, and a second cycle right after the first would see the first's "off" as a fault.
pub fn reconnect_a2dp(address: u64) -> Option<(u32, u32)> {
    reconnect_a2dp_if(address, || true)
}

/// Rechecks that a delayed reconnect is still needed just before changing the Windows service.
pub fn reconnect_a2dp_if(address: u64, still_needed: impl FnOnce() -> bool) -> Option<(u32, u32)> {
    use std::{collections::HashMap, sync::Mutex, time::{Duration, Instant}};
    const SETTLE: Duration = Duration::from_secs(10);
    // Pair -> its last reconnect.
    static LAST: Mutex<Option<HashMap<u64, Instant>>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let last = last.get_or_insert_with(HashMap::new);
    if last.get(&address).is_some_and(|t| t.elapsed() < SETTLE) {
        log::info("audio", "stereo audio reconnect skipped: it was just reconnected");
        return None;
    }
    let (radio, device) = try_find_paired_device(address)?;
    if !still_needed() {
        close_handle(radio);
        return None;
    }
    let off = bluetooth_set_service_state(radio, &device, &A2DP_SINK, 0);
    std::thread::sleep(Duration::from_secs(2));
    // A failed "on" would leave the pair without stereo audio until it is re-paired: retried.
    let mut on = bluetooth_set_service_state(radio, &device, &A2DP_SINK, 1);
    for _ in 0..2 {
        if on == 0 {
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
        on = bluetooth_set_service_state(radio, &device, &A2DP_SINK, 1);
    }
    close_handle(radio);
    if off != 0 || on != 0 {
        log::warn("audio", format!("stereo audio reconnect: off={off} on={on} (0 = done)"));
    }
    last.insert(address, Instant::now());
    Some((off, on))
}

/// The device name of a BLUETOOTH_DEVICE_INFO.
pub fn device_name(info: &BluetoothDeviceInfo) -> String {
    let end = info.szName.iter().position(|&c| c == 0).unwrap_or(info.szName.len());
    String::from_utf16_lossy(&info.szName[..end])
}

// ---- DPAPI ----

const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

/// DPAPI (CurrentUser) protect or unprotect; None on failure.
pub fn dpapi(data: &[u8], protect: bool) -> Option<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
    let mut output = CRYPT_INTEGER_BLOB::default();
    let ok = unsafe {
        if protect {
            CryptProtectData(&input, PCWSTR::null(), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output).is_ok()
        } else {
            CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output).is_ok()
        }
    };
    if !ok {
        return None;
    }
    unsafe {
        let bytes = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let result = bytes.to_vec();
        bytes.fill(0);
        let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
        Some(result)
    }
}

// ---- Bluetooth audio helpers ----
//
// Apartments: these never initialize COM on the caller's thread. On first use they call
// CoIncrementMTAUsage once (never released), which keeps the process MTA alive so that WinRT/COM calls work on
// threads without COM init (they run as implicit MTA). STA threads (the UI thread) stay STA; the watcher and the
// MMDevice objects are agile/both-threaded, so any thread works.

/// CoIncrementMTAUsage once per process (never released), so threads without COM init run as implicit MTA.
pub fn ensure_mta() -> windows::core::Result<()> {
    static RESULT: OnceLock<HRESULT> = OnceLock::new();
    RESULT
        .get_or_init(|| match unsafe { CoIncrementMTAUsage() } {
            Ok(_) => S_OK,
            Err(e) => e.code(),
        })
        .ok()
}

fn hresult_from_win32(error: u32) -> HRESULT {
    HRESULT::from_win32(error)
}

/// BTHENUM\DEV_<address> devnode (present only) -> container ID shared by the device's audio endpoints (A2DP and
/// Hands-Free endpoints share it). Err on a CM failure.
pub fn find_container_id(address: u64) -> windows::core::Result<Option<GUID>> {
    let prefix = format!("BTHENUM\\DEV_{address:012X}\\");
    // Present devnodes only: stale non-present ones from earlier pairings carry the same address.
    let ids = bthenum_ids(CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT).map_err(|cr| {
        windows::core::Error::from_hresult(hresult_from_win32(unsafe { CM_MapCrToWin32Err(cr, 31) }))
    })?;
    // ERROR_GEN_FAILURE = 31 above.
    let Some(id) = ids.iter().find(|id| starts_with_ignore_case(id, &prefix)) else {
        return Ok(None);
    };
    let Some(dev_inst) = locate(id, CM_LOCATE_DEVNODE_NORMAL) else {
        return Ok(None);
    };
    let mut container = GUID::zeroed();
    let mut size = size_of::<GUID>() as u32;
    let mut kind = DEVPROPTYPE::default();
    let ok = unsafe {
        CM_Get_DevNode_PropertyW(
            dev_inst,
            &DEVPKEY_DEVICE_CONTAINER_ID,
            &mut kind,
            Some((&mut container as *mut GUID).cast()),
            &mut size,
            0,
        )
    } == CR_SUCCESS
        && kind.0 == DEVPROP_TYPE_GUID;
    Ok(ok.then_some(container))
}

/// PKEY_Device_ContainerId of an endpoint; None when absent or not a GUID.
pub fn endpoint_container(endpoint: &IMMDevice) -> windows::core::Result<Option<GUID>> {
    unsafe {
        let properties = endpoint.OpenPropertyStore(STGM_READ)?;
        let mut value: PROPVARIANT = properties.GetValue(&PKEY_DEVICE_CONTAINER_ID)?;
        let inner = &value.Anonymous.Anonymous;
        let container = (inner.vt == VT_CLSID && !inner.Anonymous.puuid.is_null()).then(|| *inner.Anonymous.puuid);
        let _ = PropVariantClear(&mut value);
        Ok(container)
    }
}

pub fn create_enumerator() -> windows::core::Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

// KS filter IDs (BTHENUM = A2DP, BTHHFENUM = Hands-Free) wired to the audio endpoints of the device; only the
// Hands-Free ones when hands_free_only.
fn find_bt_audio_filters(
    enumerator: &IMMDeviceEnumerator,
    address: u64,
    hands_free_only: bool,
) -> windows::core::Result<Vec<String>> {
    let mut filters: Vec<String> = Vec::new();
    let Some(container_id) = find_container_id(address)? else {
        return Ok(filters);
    };
    let endpoints = unsafe {
        enumerator.EnumAudioEndpoints(eAll, DEVICE_STATE(DEVICE_STATE_ACTIVE.0 | DEVICE_STATE_UNPLUGGED.0))?
    };
    let count = unsafe { endpoints.GetCount()? };
    for i in 0..count {
        let Ok(endpoint) = (unsafe { endpoints.Item(i) }) else {
            continue;
        };
        if !matches!(endpoint_container(&endpoint), Ok(Some(c)) if c == container_id) {
            continue;
        }
        let filter = unsafe {
            let Ok(topology) = endpoint.Activate::<IDeviceTopology>(CLSCTX_ALL, None) else {
                continue;
            };
            let Ok(connector) = topology.GetConnector(0) else {
                continue;
            };
            let Ok(filter_id) = connector.GetDeviceIdConnectedTo() else {
                continue;
            };
            let filter = filter_id.to_string().unwrap_or_default();
            windows::Win32::System::Com::CoTaskMemFree(Some(filter_id.0 as *const c_void));
            filter
        };
        let lower = filter.to_lowercase();
        let hands_free = lower.contains(r"\\?\bthhfenum");
        let bt_filter = hands_free || (!hands_free_only && lower.contains(r"\\?\bthenum"));
        if bt_filter && !filters.contains(&filter) {
            filters.push(filter);
        }
    }
    Ok(filters)
}

/// Asks Windows to connect or drop the paired Classic BT audio device (KSPROPSETID_BtAudio one-shot on its BT audio
/// KS filters). S_OK = request issued to at least one filter (does NOT mean connected - confirm via ACL link event);
/// HRESULT_FROM_WIN32(ERROR_NOT_FOUND) = no BT audio filter for that address. Synchronous, may take up to a few
/// hundred ms; call off the UI thread.
pub fn send_oneshot(address: u64, property_id: KSPROPERTY_BTAUDIO, hands_free_only: bool) -> i32 {
    send_oneshot_to(address, property_id, hands_free_only, false)
}

/// What `send_oneshot` and `connect_stereo_audio` return when the pair has no BT audio filter to send to.
pub const NO_AUDIO_FILTER: i32 = 0x8007_0490u32 as i32; // HRESULT_FROM_WIN32(ERROR_NOT_FOUND)

/// KSPROPERTY_ONESHOT_RECONNECT on the pair's stereo (A2DP) filters only: asks Windows to open the pair's stereo audio
/// itself. Unlike `reconnect_a2dp` it leaves the device and its outputs in place. Same return semantics as
/// `send_oneshot`; the output shows as connected some time later (20 s seen), not when this returns.
pub fn connect_stereo_audio(address: u64) -> i32 {
    send_oneshot_to(address, KSPROPERTY_ONESHOT_RECONNECT, false, true)
}

fn send_oneshot_to(address: u64, property_id: KSPROPERTY_BTAUDIO, hands_free_only: bool, stereo_only: bool) -> i32 {
    let run = || -> windows::core::Result<i32> {
        ensure_mta()?;
        let enumerator = create_enumerator()?;
        let mut filters = find_bt_audio_filters(&enumerator, address, hands_free_only)?;
        if stereo_only {
            filters.retain(|filter| !filter.to_lowercase().contains(r"\\?\bthhfenum"));
        }
        if filters.is_empty() {
            return Ok(hresult_from_win32(ERROR_NOT_FOUND).0);
        }
        let mut result = S_OK;
        let mut issued = false;
        for filter in &filters {
            let filter = wide(filter);
            let hr = unsafe {
                enumerator.GetDevice(PCWSTR(filter.as_ptr())).and_then(|device| {
                    let control = device.Activate::<IKsControl>(CLSCTX_ALL, None)?;
                    let property = KSIDENTIFIER {
                        Anonymous: KSIDENTIFIER_0 {
                            Anonymous: KSIDENTIFIER_0_0 { Set: KSPROPSETID_BtAudio, Id: property_id.0 as u32, Flags: KSPROPERTY_TYPE_GET },
                        },
                    };
                    let mut returned = 0u32;
                    control.KsProperty(
                        &property,
                        size_of::<KSIDENTIFIER>() as u32,
                        std::ptr::null_mut(),
                        0,
                        &mut returned,
                    )
                })
            };
            match hr {
                Ok(()) => issued = true,
                Err(e) => result = e.code(),
            }
        }
        Ok(if issued { S_OK.0 } else { result.0 })
    };
    run().unwrap_or_else(|e| e.code().0)
}

const KSPROPERTY_TYPE_GET: u32 = 1;

/// KSPROPERTY_ONESHOT_DISCONNECT: asks Windows to drop the device's BT audio connection (Mac-like Disconnect). Same
/// return semantics as `send_oneshot`; confirm via ACL link event.
pub fn wpn_bt_disconnect_audio(bt_address: u64) -> i32 {
    send_oneshot(bt_address, KSPROPERTY_ONESHOT_DISCONNECT, false)
}

/// Same, on the Hands-Free filter(s) only: drops the Hands-Free connection (and its call audio), A2DP stays.
pub fn wpn_bt_disconnect_handsfree(bt_address: u64) -> i32 {
    send_oneshot(bt_address, KSPROPERTY_ONESHOT_DISCONNECT, true)
}

/// 1 if an app records from the paired Classic BT device's mic (an active audio session on a capture endpoint with
/// its container ID: only Hands-Free has one), 0 if not or if there is no such endpoint, negative HRESULT on error.
/// Synchronous, call off the UI thread.
pub fn wpn_bt_handsfree_mic_in_use(bt_address: u64) -> i32 {
    let run = || -> windows::core::Result<i32> {
        ensure_mta()?;
        let Some(container_id) = find_container_id(bt_address)? else {
            return Ok(0);
        };
        let enumerator = create_enumerator()?;
        let endpoints = unsafe { enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)? };
        let count = unsafe { endpoints.GetCount()? };
        for i in 0..count {
            let Ok(endpoint) = (unsafe { endpoints.Item(i) }) else {
                continue;
            };
            let Ok(container) = endpoint_container(&endpoint) else {
                continue;
            };
            if container != Some(container_id) {
                continue;
            }
            let sessions = unsafe {
                let Ok(manager) = endpoint.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                    continue;
                };
                let Ok(sessions) = manager.GetSessionEnumerator() else {
                    continue;
                };
                sessions
            };
            let Ok(session_count) = (unsafe { sessions.GetCount() }) else {
                continue;
            };
            for s in 0..session_count {
                if unsafe { sessions.GetSession(s).and_then(|session| session.GetState()) }
                    .is_ok_and(|state| state == AudioSessionStateActive)
                {
                    return Ok(1);
                }
            }
        }
        Ok(0)
    };
    run().unwrap_or_else(|e| e.code().0)
}

/// Sets flush-to-zero (0x8000) and denormals-are-zero (0x0040) in the calling thread's MXCSR, for good: only for a
/// thread of the caller's own.
#[allow(deprecated)]
pub fn wpn_fp_set_ftz_daz() {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use std::arch::x86_64::{_mm_getcsr, _mm_setcsr};
        _mm_setcsr(_mm_getcsr() | 0x8040);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_entries_are_named_by_their_uuid_in_braces() {
        assert_eq!(service_prefix(&GUID::from_u128(0x74EC2172_0BAD_4D01_8F77_997B2BE0722A)), AAP_SERVICE_PREFIX);
    }
}
