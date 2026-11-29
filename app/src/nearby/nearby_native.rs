//! The passive BLE scan for Apple Proximity Pairing adverts and the KS one-shot connect.
use crate::app_core::native;
use std::sync::{Arc, Mutex};
use windows::{
    Devices::Bluetooth::{
        Advertisement::{
            BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
            BluetoothLEAdvertisementWatcherStoppedEventArgs, BluetoothLEManufacturerData, BluetoothLEScanningMode,
        },
        BluetoothAddressType, BluetoothError,
    },
    Foundation::TypedEventHandler,
    Storage::Streams::{DataReader, DataWriter},
    Win32::{Foundation::S_FALSE, Media::KernelStreaming::KSPROPERTY_ONESHOT_RECONNECT},
    core::Ref,
};

const APPLE_COMPANY_ID: u16 = 0x004C;
const PROXIMITY_PAIRING: u8 = 0x07;

/// Called for each received BLE advertisement whose manufacturer data has company ID 0x004C (Apple) and whose payload
/// starts with type byte 0x07: (address, address type 0 public / 1 random, rssi, payload after the company ID, so
/// data[0] == 0x07). Called on a WinRT thread-pool thread, one at a time; must return quickly and must not call
/// `wpn_ble_stop`.
pub type AdvertCallback = Arc<dyn Fn(u64, u8, i16, &[u8]) + Send + Sync>;

/// Called when the watcher stopped on its own (radio off, stack reset), with its `BluetoothError`; never after
/// `wpn_ble_stop` returns. Must not call `wpn_ble_start` or `wpn_ble_stop` itself.
pub type StoppedCallback = Arc<dyn Fn(i32) + Send + Sync>;

struct Scan {
    watcher: BluetoothLEAdvertisementWatcher,
    received: i64,
    stopped: i64,
}

// Serializes wpn_ble_start / wpn_ble_stop.
static STATE: Mutex<Option<Scan>> = Mutex::new(None);
// Held while the callback runs, so stop can wait for it.
static CALLBACK: Mutex<Option<AdvertCallback>> = Mutex::new(None);
static STOPPED: Mutex<Option<StoppedCallback>> = Mutex::new(None);

fn set_callback(callback: Option<AdvertCallback>, stopped: Option<StoppedCallback>) {
    *CALLBACK.lock().unwrap_or_else(|e| e.into_inner()) = callback;
    *STOPPED.lock().unwrap_or_else(|e| e.into_inner()) = stopped;
}

fn on_received(args: &BluetoothLEAdvertisementReceivedEventArgs) -> windows::core::Result<()> {
    for manufacturer_data in args.Advertisement()?.ManufacturerData()? {
        if manufacturer_data.CompanyId()? != APPLE_COMPANY_ID {
            continue;
        }
        let buffer = manufacturer_data.Data()?;
        let length = buffer.Length()?;
        let mut data = vec![0u8; length as usize];
        if length > 0 {
            DataReader::FromBuffer(&buffer)?.ReadBytes(&mut data)?;
        }
        if length == 0 || data[0] != PROXIMITY_PAIRING {
            continue;
        }
        let address = args.BluetoothAddress()?;
        let address_type = if args.BluetoothAddressType()? == BluetoothAddressType::Random { 1 } else { 0 };
        let rssi = args.RawSignalStrengthInDBm()?;
        let callback = CALLBACK.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(callback) = callback.as_ref() {
            callback(address, address_type, rssi, &data);
        }
    }
    Ok(())
}

/// Starts a PASSIVE BLE scan (never sends scan requests). Returns an HRESULT (S_OK, or a failure e.g. no BLE radio).
/// Calling while started returns S_FALSE and keeps the first callbacks.
pub fn wpn_ble_start(callback: AdvertCallback, stopped: StoppedCallback) -> i32 {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if state.is_some() {
        return S_FALSE.0;
    }
    let start = || -> windows::core::Result<Scan> {
        native::ensure_mta()?;
        let watcher = BluetoothLEAdvertisementWatcher::new()?;
        watcher.SetScanningMode(BluetoothLEScanningMode::Passive)?;
        let prefix = DataWriter::new()?;
        prefix.WriteByte(PROXIMITY_PAIRING)?;
        let filter = BluetoothLEManufacturerData::new()?;
        filter.SetCompanyId(APPLE_COMPANY_ID)?;
        filter.SetData(&prefix.DetachBuffer()?)?;
        watcher.AdvertisementFilter()?.Advertisement()?.ManufacturerData()?.Append(&filter)?;
        set_callback(Some(callback.clone()), Some(stopped.clone()));
        let received = watcher.Received(&TypedEventHandler::new(
            |_: Ref<BluetoothLEAdvertisementWatcher>, args: Ref<BluetoothLEAdvertisementReceivedEventArgs>| match args
                .as_ref()
            {
                Some(args) => on_received(args),
                None => Ok(()),
            },
        ))?;
        let stopped = watcher.Stopped(&TypedEventHandler::new(
            |_: Ref<BluetoothLEAdvertisementWatcher>, args: Ref<BluetoothLEAdvertisementWatcherStoppedEventArgs>| {
                let error = args.as_ref().map_or(Ok(BluetoothError::OtherError), |a| a.Error())?;
                let stopped = STOPPED.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(stopped) = stopped.as_ref() {
                    stopped(error.0);
                }
                Ok(())
            },
        ))?;
        watcher.Start()?;
        Ok(Scan { watcher, received, stopped })
    };
    match start() {
        Ok(scan) => {
            *state = Some(scan);
            0
        }
        Err(e) => {
            set_callback(None, None);
            e.code().0
        }
    }
}

/// Stops the scan; after return no further callbacks run. Safe to call when not started.
pub fn wpn_ble_stop() {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(scan) = state.take() {
        // Stop on an aborted watcher (radio off) may fail; the callback is cleared below regardless.
        let _ = scan.watcher.RemoveReceived(scan.received);
        let _ = scan.watcher.RemoveStopped(scan.stopped);
        let _ = scan.watcher.Stop();
        // Waits for an in-flight callback; any later event sees no callback.
        set_callback(None, None);
    }
}

/// Asks Windows to connect the paired Classic BT audio device with this address, like the Settings "Connect" button
/// (KSPROPSETID_BtAudio / KSPROPERTY_ONESHOT_RECONNECT on its BT audio KS filter(s)). S_OK = request issued to at
/// least one filter (does NOT mean connected - confirm via ACL link event); HRESULT_FROM_WIN32(ERROR_NOT_FOUND) = no
/// BT audio filter for that address. Synchronous, may take up to a few hundred ms; call off the UI thread.
pub fn wpn_bt_connect_audio(bt_address: u64) -> i32 {
    native::send_oneshot(bt_address, KSPROPERTY_ONESHOT_RECONNECT, false)
}
