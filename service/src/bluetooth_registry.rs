//! What Windows keeps in the registry for a paired device: its cached SDP records and per-radio service state.
use crate::{
    log,
    radio_driver::{RegKey, RegValue},
    win_usb::win32_message,
};

const DEVICES: &str = r"SYSTEM\CurrentControlSet\Services\BTHPORT\Parameters\Devices";
const HANDS_FREE_SERVICE: &str = "{0000111e-0000-1000-8000-00805f9b34fb}";
const HANDS_FREE_UUID: u16 = 0x111E;
const L2CAP_UUID: u16 = 0x0100;
const RFCOMM_UUID: u16 = 0x0003;
const AAP_PSM: u16 = 0x1001;

/// Whether Windows has the device paired (classic Bluetooth, on any radio).
pub fn is_paired(device: u64) -> bool {
    matches!(RegKey::open(&format!(r"{DEVICES}\{device:012x}")), Ok(Some(_)))
}

/// Whether Windows has the device's Hands-Free service enabled on `radio`, however it was set (Near or Windows' own
/// settings); None when unknown.
pub fn hands_free_enabled(radio: u64, device: u64) -> Option<bool> {
    let read = || -> Result<Option<bool>, u32> {
        let Some(service) = RegKey::open(&format!(r"{DEVICES}\{device:012x}\ServicesFor{radio:012x}\{HANDS_FREE_SERVICE}"))?
        else {
            return Ok(None);
        };
        let mut enabled = None;
        for name in service.subkey_names()? {
            let Some(instance) = service.open_subkey(&name, false)? else { continue };
            if let Some(value) = instance.value("Enabled")?.as_ref().and_then(RegValue::as_dword) {
                if value != 0 {
                    return Ok(Some(true));
                }
                enabled = Some(false);
            }
        }
        Ok(enabled)
    };
    match read() {
        Ok(enabled) => enabled,
        Err(e) => {
            log::warn("hfp", format!("{device:012X}: Hands-Free state not readable: {}", win32_message(e)));
            None
        }
    }
}

/// From Windows' cached SDP records of the device: whether it offers AAP (L2CAP PSM 0x1001) and the RFCOMM channel of
/// its Hands-Free service (0 = none).
pub fn read_services(device: u64) -> (bool, u8) {
    let mut aap = false;
    let mut channel = 0u8;
    let mut read = || -> Result<(), u32> {
        let Some(cached) = RegKey::open(&format!(r"{DEVICES}\{device:012x}\CachedServices"))? else { return Ok(()) };
        for name in cached.value_names()? {
            if let Some(record) = cached.value(&name)?.as_ref().and_then(RegValue::as_binary) {
                read_record(record, &mut aap, &mut channel);
            }
        }
        Ok(())
    };
    if let Err(e) = read() {
        log::warn("hfp", format!("{device:012X}: cached services not readable: {}", win32_message(e)));
    }
    (aap, channel)
}

// One SDP record: a sequence of attribute id (uint16) and value pairs. 0x0001 = service class ids, 0x0004 = protocol
// descriptors (sequences of a protocol UUID and its parameter: L2CAP PSM, RFCOMM channel).
fn read_record(mut record: &[u8], aap: &mut bool, channel: &mut u8) {
    let Some((6, mut attributes)) = try_element(&mut record) else { return };
    let mut hands_free = false;
    let mut rfcomm = 0i32;
    while !attributes.is_empty() {
        let Some((id_type, id)) = try_element(&mut attributes) else { return };
        let Some((value_type, mut value)) = try_element(&mut attributes) else { return };
        if id_type != 1 || id.len() != 2 || value_type != 6 {
            continue;
        }
        let attribute = u16::from_be_bytes([id[0], id[1]]);
        if attribute == 0x0001 {
            while let Some((uuid_type, uuid)) = try_element(&mut value) {
                hands_free |= uuid_type == 3 && uuid.len() == 2 && u16::from_be_bytes([uuid[0], uuid[1]]) == HANDS_FREE_UUID;
            }
        } else if attribute == 0x0004 {
            while let Some((layer_type, mut layer)) = try_element(&mut value) {
                if layer_type != 6 {
                    continue;
                }
                let Some((3, uuid)) = try_element(&mut layer) else { continue };
                if uuid.len() != 2 {
                    continue;
                }
                let protocol = u16::from_be_bytes([uuid[0], uuid[1]]);
                let parameter: i32 = match try_element(&mut layer) {
                    Some((1, p)) => match p.len() {
                        1 => p[0] as i32,
                        2 => u16::from_be_bytes([p[0], p[1]]) as i32,
                        _ => -1,
                    },
                    _ => -1,
                };
                *aap |= protocol == L2CAP_UUID && parameter == AAP_PSM as i32;
                if protocol == RFCOMM_UUID && parameter > 0 && parameter <= 30 {
                    rfcomm = parameter;
                }
            }
        }
    }
    if hands_free && rfcomm != 0 {
        *channel = rfcomm as u8;
    }
}

// One SDP data element: header byte (type << 3 | size index), then the size (index 5..7: 1, 2 or 4 bytes, big-endian)
// and the content. Returns (type, content) and moves `data` past it.
fn try_element<'a>(data: &mut &'a [u8]) -> Option<(u8, &'a [u8])> {
    let d = *data;
    if d.is_empty() {
        return None;
    }
    let kind = d[0] >> 3;
    let index = d[0] & 7;
    let mut at = 1usize;
    let size: u64 = if index < 5 {
        if kind == 0 { 0 } else { 1 << index }
    } else {
        let width = 1usize << (index - 5);
        if d.len() < 1 + width {
            return None;
        }
        at += width;
        match width {
            1 => d[1] as u64,
            2 => u16::from_be_bytes([d[1], d[2]]) as u64,
            _ => u32::from_be_bytes([d[1], d[2], d[3], d[4]]) as u64,
        }
    };
    if size > (d.len() - at) as u64 {
        return None;
    }
    let size = size as usize;
    *data = &d[at + size..];
    Some((kind, &d[at..at + size]))
}
