//! Bluetooth address helpers; addresses are BLUETOOTH_ADDRESS values (48 bits in a u64).

/// 12 uppercase hex digits, e.g. 40DA5C668CB3 (settings key form).
pub fn format(address: u64) -> String {
    format!("{address:012X}")
}

/// Accepts 12 hex digits, optionally separated by ':' or '-'. Returns (parsed, address), address 0 when not parsed.
pub fn try_parse(text: &str) -> (bool, u64) {
    let mut digits = String::with_capacity(12);
    for c in text.chars() {
        if c == ':' || c == '-' {
            continue;
        }
        if digits.len() == 12 {
            return (false, 0);
        }
        digits.push(c);
    }
    match parse_hex12(digits.as_bytes()) {
        Some(address) => (true, address),
        None => (false, 0),
    }
}

/// Finds "&" + 12 hex digits + "_c" in an AAP service devnode id (...&0&40DA5C668CB3_C00000000).
pub fn try_parse_interface_path(path: &str) -> (bool, u64) {
    let path = path.as_bytes();
    let mut i = 0;
    while i + 15 <= path.len() {
        if path[i] == b'&'
            && path[i + 13] == b'_'
            && (path[i + 14] | 0x20) == b'c'
            && let Some(address) = parse_hex12(&path[i + 1..i + 13])
        {
            return (true, address);
        }
        i += 1;
    }
    (false, 0)
}

// Exactly 12 hex digits (no sign or whitespace).
fn parse_hex12(digits: &[u8]) -> Option<u64> {
    if digits.len() != 12 || !digits.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u64::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
}
