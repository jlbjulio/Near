//! Apple Continuity Proximity Pairing advert: manufacturer payload after company ID 0x004C, 27 bytes, type 0x07.
//! Layout: [1] length 0x19, [2] 0x01 = paired, [3..4] model, [5] status (bit 5 = left first), [6] pod nibbles,
//! [7] charging flags | case nibble, [8] lid (bit 3 = closed), [11..26] AES-128-ECB with the pair's ENC_KEY.
use crate::app_core::device_state::{Battery, BatteryStatus};
use std::sync::OnceLock;
use windows::Win32::Security::Cryptography::{
    BCRYPT_AES_ALGORITHM, BCRYPT_ALG_HANDLE, BCRYPT_CHAIN_MODE_ECB, BCRYPT_CHAINING_MODE, BCRYPT_FLAGS,
    BCRYPT_KEY_HANDLE, BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS, BCryptDecrypt, BCryptDestroyKey, BCryptEncrypt,
    BCryptGenerateSymmetricKey, BCryptOpenAlgorithmProvider, BCryptSetProperty,
};

/// Batteries of a nearby pair; absent = default. `headphone` is used instead of the others for single-battery models.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct PodBatteries {
    pub left: Battery,
    pub right: Battery,
    pub case: Battery,
    pub headphone: Battery,
}

const LENGTH: usize = 27;
const MAX_NIBBLE: i32 = 10;
const MAX_LEVEL: i32 = 100;
const ABSENT: u8 = 0xFF;

/// An AES-128 key for single-block ECB (System.Security.Cryptography.Aes, which uses Windows CNG).
pub struct Aes {
    key: BCRYPT_KEY_HANDLE,
}

// A CNG key handle may be used from any thread; NearbyService uses it under its lock.
unsafe impl Send for Aes {}
unsafe impl Sync for Aes {}

impl Drop for Aes {
    fn drop(&mut self) {
        if !self.key.is_invalid() {
            unsafe {
                let _ = BCryptDestroyKey(self.key);
            }
        }
    }
}

// The AES provider in ECB mode, opened once (null when CNG refused it).
fn provider() -> BCRYPT_ALG_HANDLE {
    static PROVIDER: OnceLock<usize> = OnceLock::new();
    let raw = *PROVIDER.get_or_init(|| unsafe {
        let mut handle = BCRYPT_ALG_HANDLE::default();
        if BCryptOpenAlgorithmProvider(&mut handle, BCRYPT_AES_ALGORITHM, None, BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0))
            .is_err()
        {
            return 0;
        }
        let mode = BCRYPT_CHAIN_MODE_ECB.as_wide();
        let mode = std::slice::from_raw_parts(mode.as_ptr().cast::<u8>(), (mode.len() + 1) * 2);
        if BCryptSetProperty(handle.into(), BCRYPT_CHAINING_MODE, mode, 0).is_err() {
            return 0;
        }
        handle.0 as usize
    });
    BCRYPT_ALG_HANDLE(raw as *mut _)
}

impl Aes {
    fn new(key: &[u8]) -> Self {
        let mut handle = BCRYPT_KEY_HANDLE::default();
        unsafe {
            let _ = BCryptGenerateSymmetricKey(provider(), &mut handle, None, key, 0);
        }
        Self { key: handle }
    }

    /// One 16-byte block, no padding.
    pub fn encrypt_ecb(&self, block: &[u8], output: &mut [u8]) {
        let mut written = 0u32;
        unsafe {
            let _ = BCryptEncrypt(self.key, Some(&block[..16]), None, None, Some(&mut output[..16]), &mut written, BCRYPT_FLAGS(0));
        }
    }

    /// One 16-byte block, no padding.
    pub fn decrypt_ecb(&self, block: &[u8], output: &mut [u8]) {
        let mut written = 0u32;
        unsafe {
            let _ = BCryptDecrypt(self.key, Some(&block[..16]), None, None, Some(&mut output[..16]), &mut written, BCRYPT_FLAGS(0));
        }
    }
}

/// A paired-state advert from a resolvable private (random, top bits 01) address.
pub fn is_valid(address: u64, address_type: u8, data: &[u8]) -> bool {
    address_type == 1
        && address >> 46 == 0b01
        && data.len() == LENGTH
        && data[0] == 0x07
        && data[1] as usize == LENGTH - 2
        && data[2] == 0x01
}

/// Bytes 3-4 little-endian (Apple Bluetooth product ID).
pub fn model_id(data: &[u8]) -> u16 {
    data[3] as u16 | (data[4] as u16) << 8
}

pub fn is_lid_open(data: &[u8]) -> bool {
    data[8] & 0x08 == 0
}

/// Status bit 2 (both in case), bit 4 (one in case) or bit 6 (this bud in case).
pub fn is_bud_in_case(data: &[u8]) -> bool {
    data[5] & 0x54 != 0
}

/// Status bit 2: both buds in the case.
pub fn are_both_in_case(data: &[u8]) -> bool {
    data[5] & 0x04 != 0
}

/// Cipher for `resolves`. AAP delivers the IRK least-significant byte first; AES takes it reversed.
pub fn create_irk_cipher(irk: &[u8]) -> Aes {
    let mut key = [0u8; 16];
    key[..irk.len().min(16)].copy_from_slice(&irk[..irk.len().min(16)]);
    key.reverse();
    create_cipher(&key)
}

/// Cipher for the encrypted payload: ENC_KEY exactly as received.
pub fn create_cipher(key: &[u8]) -> Aes {
    Aes::new(key)
}

/// Bluetooth Core Vol 3 Part H 2.2.2: the low 24 bits (hash) equal ah(IRK, prand = the next 24 bits).
pub fn resolves(irk: &Aes, address: u64) -> bool {
    let mut block = [0u8; 16];
    let mut output = [0u8; 16];
    block[13] = (address >> 40) as u8;
    block[14] = (address >> 32) as u8;
    block[15] = (address >> 24) as u8;
    irk.encrypt_ecb(&block, &mut output);
    ((output[13] as u64) << 16 | (output[14] as u64) << 8 | output[15] as u64) == address & 0xFFFFFF
}

/// Exact levels from the encrypted payload when they confirm the clear nibbles (x10, within 10 %): no level
/// disagrees and at least one agrees. Else None (tampered or not from this pair). A decrypted level that is neither
/// valid nor 0xFF (absent) keeps the matching value of `previous`.
pub fn read_batteries(data: &[u8], enc_key: &Aes, single: bool, previous: &PodBatteries) -> Option<PodBatteries> {
    let left_first = data[5] & 0x20 != 0;
    let low = (data[6] & 0x0F) as i32;
    let high = (data[6] >> 4) as i32;
    let flags = (data[7] >> 4) as i32;
    let mut plain = [0u8; 16];
    enc_key.decrypt_ecb(&data[11..], &mut plain);

    if single {
        let clear_headphone = from_nibble(low, flags & 1 != 0);
        let mut headphone = previous.headphone;
        for &value in &plain[1..=3] {
            if (value & 0x7F) as i32 <= MAX_LEVEL {
                headphone = from_level(value, previous.headphone);
                break;
            }
        }
        return (agree(clear_headphone, headphone) == Some(true))
            .then_some(PodBatteries { headphone, ..Default::default() });
    }

    let clear_left = from_nibble(if left_first { low } else { high }, flags & (if left_first { 1 } else { 2 }) != 0);
    let clear_right = from_nibble(if left_first { high } else { low }, flags & (if left_first { 2 } else { 1 }) != 0);
    let clear_case = from_nibble((data[7] & 0x0F) as i32, flags & 4 != 0);
    let left = from_level(plain[if left_first { 1 } else { 2 }], previous.left);
    let right = from_level(plain[if left_first { 2 } else { 1 }], previous.right);
    let case = from_level(plain[3], previous.case);
    let l = agree(clear_left, left);
    let r = agree(clear_right, right);
    let c = agree(clear_case, case);
    let decrypted = l != Some(false)
        && r != Some(false)
        && c != Some(false)
        && (l == Some(true) || r == Some(true) || c == Some(true));
    decrypted.then_some(PodBatteries { left, right, case, headphone: Battery::default() })
}

fn from_nibble(nibble: i32, charging: bool) -> Battery {
    if nibble <= MAX_NIBBLE {
        Battery {
            percent: Some((nibble * 10) as u8),
            status: if charging { BatteryStatus::Charging } else { BatteryStatus::Discharging },
        }
    } else {
        Battery::default()
    }
}

// Bit 7 = charging, bits 0-6 = level.
fn from_level(value: u8, previous: Battery) -> Battery {
    if value == ABSENT {
        return Battery::default();
    }
    let level = (value & 0x7F) as i32;
    if level <= MAX_LEVEL {
        Battery {
            percent: Some(level as u8),
            status: if value >= 0x80 { BatteryStatus::Charging } else { BatteryStatus::Discharging },
        }
    } else {
        previous
    }
}

// None = nothing to compare (either side absent).
fn agree(clear: Battery, decrypted: Battery) -> Option<bool> {
    match (clear.percent, decrypted.percent) {
        (Some(nibble), Some(level)) => Some((level as i32 - nibble as i32).abs() <= 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // FIPS-197 C.1 AES-128 vector: the CNG ECB block matches.
    #[test]
    fn aes_ecb_matches_fips_197() {
        let key: Vec<u8> = (0u8..16).collect();
        let plain: Vec<u8> = (0u8..16).map(|i| i * 0x11).collect();
        let aes = create_cipher(&key);
        let mut out = [0u8; 16];
        aes.encrypt_ecb(&plain, &mut out);
        assert_eq!(
            out,
            [0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4, 0xc5, 0x5a]
        );
        let mut back = [0u8; 16];
        aes.decrypt_ecb(&out, &mut back);
        assert_eq!(back.to_vec(), plain);
    }
}
