//! Battery of connected headphones that are not AirPods: Galaxy Buds through their RFCOMM status channel, any other
//! headphones through the standard GATT Battery Service of Windows' LE record for the same address.
use crate::app_core::{log, native};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant},
};
use windows::{
    Devices::{
        Bluetooth::{
            BluetoothCacheMode, BluetoothDevice, BluetoothLEDevice, GenericAttributeProfile::GattCommunicationStatus,
            Rfcomm::RfcommDeviceService,
        },
        Enumeration::{DeviceInformation, DeviceInformationUpdate, DeviceWatcher},
    },
    Foundation::TypedEventHandler,
    Networking::Sockets::{SocketProtectionLevel, StreamSocket},
    Storage::Streams::{DataReader, InputStreamOptions},
    Win32::{
        Devices::Bluetooth::{
            BLUETOOTH_DEVICE_INFO, BLUETOOTH_DEVICE_SEARCH_PARAMS, BluetoothFindDeviceClose, BluetoothFindFirstDevice,
            BluetoothFindNextDevice,
        },
        Foundation::{ERROR_HANDLE_EOF, ERROR_NO_MORE_ITEMS, ERROR_TIMEOUT},
    },
    core::{Error, GUID, HRESULT, HSTRING, Ref, Result},
};

// Without the connection watcher the device list is polled; with it, only re-read on a change or this rarely.
const POLL: Duration = Duration::from_secs(10);
const WATCHED_POLL: Duration = Duration::from_secs(300);
// Connection events come in bursts (one per profile): one re-read after them.
const CHANGE_DELAY: Duration = Duration::from_secs(1);
// Each uncached battery read can make dual-mode headphones open an LE connection; readings expire after EXPIRY.
const STANDARD_INTERVAL: Duration = Duration::from_secs(300);
const EXPIRY: Duration = Duration::from_secs(600);
const GALAXY_FIRST_DELAY: Duration = Duration::from_secs(30);
const GALAXY_MAX_DELAY: Duration = Duration::from_secs(600);
// How often a pending WinRT wait looks at the stop flag.
const STOP_CHECK: Duration = Duration::from_millis(100);
const BATTERY_SERVICE: GUID = GUID::from_u128(0x0000180f_0000_1000_8000_00805f9b34fb);
const BATTERY_LEVEL: GUID = GUID::from_u128(0x00002a19_0000_1000_8000_00805f9b34fb);
// Samsung's own status services, in order of preference; only the last one speaks the legacy framing.
const GALAXY_SERVICES: [GUID; 2] =
    [GUID::from_u128(0x2e73a4ad_332d_41fc_90e2_16bef06523f2), GUID::from_u128(0x00001102_0000_1000_8000_00805f9b34fd)];
// Bluetooth SIG company IDs.
const SAMSUNG: u16 = 0x0075;
const APPLE: u16 = 0x004C;
const NAME_HINTS: [&str; 8] = ["airpods", "beats", "buds", "headphone", "headset", "wh-", "wf-", "auricular"];

#[derive(Clone, PartialEq, Debug)]
pub struct OtherBattery {
    pub address: u64,
    pub name: String,
    /// Left, right, case for earbuds; [level, None, None] for single-battery headphones.
    pub levels: [Option<u8>; 3],
    pub charging: [Option<bool>; 3],
    /// Left, right in the ear; only Galaxy Buds report it.
    pub worn: [Option<bool>; 2],
    /// true when only one level applies (generic headphones).
    pub single: bool,
}

// Waits for a WinRT async operation for at most `$seconds`, cancelling it on timeout or once disposed.
macro_rules! wait {
    ($stop:expr, $operation:expr, $seconds:expr) => {{
        let operation = $operation;
        let (sender, receiver) = mpsc::sync_channel(1);
        operation.when(move |result| {
            let _ = sender.send(result);
        })?;
        let deadline = Instant::now() + Duration::from_secs($seconds);
        loop {
            match receiver.recv_timeout(STOP_CHECK) {
                Ok(result) => break result,
                Err(RecvTimeoutError::Timeout) if !$stop.load(Ordering::Acquire) && Instant::now() < deadline => {}
                Err(_) => {
                    let _ = operation.Cancel();
                    break Err(Error::from_hresult(HRESULT::from_win32(ERROR_TIMEOUT.0)));
                }
            }
        }
    }};
}

type Handler = Arc<dyn Fn() + Send + Sync>;
type IsAirPods = Arc<dyn Fn(u64) -> bool + Send + Sync>;

enum Message {
    Stop,
    Loaded(u64, Result<u32>),
    // A Bluetooth device connected or disconnected.
    Changed,
}

#[derive(Default)]
struct State {
    reading: Option<(OtherBattery, Instant)>,
    // The open status socket, so dispose can close it and end a pending read.
    socket: Option<StreamSocket>,
    sender: Option<Sender<Message>>,
    started: bool,
}

struct Shared {
    stop: AtomicBool,
    state: Mutex<State>,
    handlers: Mutex<Vec<Handler>>,
}

impl Shared {
    // Stores the reading and raises changed when what `current()` returns differs.
    fn publish(&self, battery: Option<OtherBattery>) {
        let now = Instant::now();
        let changed = {
            let mut state = lock(&self.state);
            let changed = fresh(&state.reading, now) != battery.as_ref();
            state.reading = battery.map(|b| (b, now));
            changed
        };
        if changed {
            self.notify();
        }
    }

    fn expire(&self) {
        let expired = {
            let mut state = lock(&self.state);
            let stale = state.reading.as_ref().is_some_and(|(_, at)| !is_fresh(*at, Instant::now()));
            if stale {
                state.reading = None;
            }
            stale
        };
        if expired {
            self.notify();
        }
    }

    fn notify(&self) {
        if self.stopped() {
            return;
        }
        // Cloned so a handler may add handlers or dispose without deadlocking.
        let handlers = lock(&self.handlers).clone();
        for handler in handlers {
            handler();
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

pub struct OtherHeadphones {
    shared: Arc<Shared>,
    is_airpods: IsAirPods,
}

impl OtherHeadphones {
    /// `is_airpods(address)` tells devices the AirPods side already handles; they are skipped.
    pub fn new(is_airpods: impl Fn(u64) -> bool + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            shared: Arc::new(Shared {
                stop: AtomicBool::new(false),
                state: Mutex::default(),
                handlers: Mutex::default(),
            }),
            is_airpods: Arc::new(is_airpods),
        })
    }

    /// Raised on a worker thread when `current()` changes; must not block.
    pub fn add_changed(&self, handler: impl Fn() + Send + Sync + 'static) {
        lock(&self.shared.handlers).push(Arc::new(handler));
    }

    /// Starts one background worker (re-reads the device list when a Bluetooth device connects or disconnects).
    pub fn start(self: &Arc<Self>) {
        let (sender, receiver) = mpsc::channel();
        {
            let mut state = lock(&self.shared.state);
            if state.started || self.shared.stopped() {
                return;
            }
            state.started = true;
            state.sender = Some(sender.clone());
        }
        let now = Instant::now();
        let worker = Worker {
            shared: self.shared.clone(),
            is_airpods: self.is_airpods.clone(),
            sender,
            devices: Vec::new(),
            vendors: HashMap::new(),
            chosen: None,
            samsung: false,
            galaxy: None,
            generation: 0,
            next_galaxy: now,
            galaxy_delay: GALAXY_FIRST_DELAY,
            next_standard: now,
            standard_failed: false,
        };
        if let Err(e) = std::thread::Builder::new().name("Near headphones".into()).spawn(move || worker.run(receiver)) {
            log::warn("headphones", format!("worker not started: {e}"));
        }
    }

    /// The connected non-AirPods headphones with a known battery, if any (readings older than 10 minutes expire).
    pub fn current(&self) -> Option<OtherBattery> {
        fresh(&lock(&self.shared.state).reading, Instant::now()).cloned()
    }

    /// Stops the worker and closes any socket; safe to call twice.
    pub fn dispose(&self) {
        self.shared.stop.store(true, Ordering::Release);
        let (socket, sender) = {
            let mut state = lock(&self.shared.state);
            (state.socket.take(), state.sender.take())
        };
        // Closing the socket completes a pending read at once.
        if let Some(socket) = socket {
            let _ = socket.Close();
        }
        if let Some(sender) = sender {
            let _ = sender.send(Message::Stop);
        }
        lock(&self.shared.handlers).clear();
    }
}

impl Drop for OtherHeadphones {
    fn drop(&mut self) {
        self.dispose();
    }
}

#[derive(Clone, PartialEq, Debug)]
struct Headphones {
    address: u64,
    name: String,
    connected: bool,
}

struct Galaxy {
    address: u64,
    name: String,
    generation: u64,
    legacy: bool,
    device: BluetoothDevice,
    service: RfcommDeviceService,
    socket: StreamSocket,
    reader: DataReader,
    buffer: Vec<u8>,
}

impl Galaxy {
    fn close(self, shared: &Shared) {
        lock(&shared.state).socket = None;
        let _ = self.socket.Close();
        let _ = self.reader.Close();
        let _ = self.service.Close();
        let _ = self.device.Close();
    }
}

struct Worker {
    shared: Arc<Shared>,
    is_airpods: IsAirPods,
    sender: Sender<Message>,
    // The last list Windows returned.
    devices: Vec<Headphones>,
    // Bluetooth SIG company ID per address, read once.
    vendors: HashMap<u64, Option<u16>>,
    chosen: Option<Headphones>,
    // `chosen` are Galaxy Buds.
    samsung: bool,
    galaxy: Option<Galaxy>,
    generation: u64,
    next_galaxy: Instant,
    galaxy_delay: Duration,
    next_standard: Instant,
    standard_failed: bool,
}

impl Worker {
    fn run(mut self, receiver: Receiver<Message>) {
        if let Err(e) = native::ensure_mta() {
            log::warn("headphones", format!("COM not available: {e}"));
            return;
        }
        let watcher = match watch_connections(self.sender.clone()) {
            Ok(watcher) => Some(watcher),
            Err(e) => {
                log::warn("headphones", format!("connection changes not watched, polling: {e}"));
                None
            }
        };
        let every = if watcher.is_some() { WATCHED_POLL } else { POLL };
        let mut next_poll = Instant::now();
        while !self.shared.stopped() {
            let now = Instant::now();
            if now >= next_poll {
                self.poll(true);
                next_poll = Instant::now() + every;
                continue;
            }
            if now >= self.next_read() {
                self.poll(false);
                continue;
            }
            match receiver.recv_timeout(next_poll.min(self.next_read()).saturating_duration_since(now)) {
                Ok(Message::Loaded(generation, result)) => self.loaded(generation, result),
                Ok(Message::Changed) => next_poll = next_poll.min(Instant::now() + CHANGE_DELAY),
                Ok(Message::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        if let Some(watcher) = watcher {
            let _ = watcher.Stop();
        }
        if let Some(galaxy) = self.galaxy.take() {
            galaxy.close(&self.shared);
        }
        lock(&self.shared.state).reading = None;
    }

    // When the chosen headphones are next due for a battery read or a status channel attempt.
    fn next_read(&self) -> Instant {
        let far = Instant::now() + WATCHED_POLL;
        if self.chosen.is_none() || self.galaxy.is_some() {
            return far;
        }
        let galaxy = if self.samsung { self.next_galaxy } else { far };
        galaxy.min(self.next_standard)
    }

    // `list`: read Windows' device list again (a connection changed, or the slow safety poll).
    fn poll(&mut self, list: bool) {
        // A failed read is not a disconnection: keep the last list until a read succeeds.
        if list && let Some(devices) = catalog() {
            self.devices = devices;
        }
        let previous = self.chosen.as_ref().map(|d| d.address);
        for d in &self.devices {
            self.vendors.entry(d.address).or_insert_with(|| native::bluetooth_vendor_id(d.address));
        }
        let vendor = |address: u64| self.vendors.get(&address).copied().flatten();
        // Apple's (AirPods the service does not list right now, e.g. during a re-plug) are never generic headphones.
        let chosen = choose(&self.devices, previous, &|a| (self.is_airpods)(a) || vendor(a) == Some(APPLE)).cloned();
        if chosen.as_ref().map(|d| d.address) != previous {
            if let Some(d) = &self.chosen {
                log::info("headphones", format!("{} disconnected", d.name));
            }
            self.samsung =
                chosen.as_ref().is_some_and(|d| is_galaxy(vendor(d.address), |s| native::has_service_entry(d.address, s)));
            if let Some(d) = &chosen {
                log::info("headphones", format!("{} connected{}", d.name, if self.samsung { " (Galaxy Buds)" } else { "" }));
            }
            self.shared.publish(None);
            self.next_standard = Instant::now();
            self.standard_failed = false;
        }
        self.chosen = chosen;
        self.shared.expire();

        let buds = self.chosen.clone().filter(|_| self.samsung);
        if self.galaxy.as_ref().is_some_and(|g| buds.as_ref().is_none_or(|b| b.address != g.address)) {
            self.end_galaxy();
        }
        if buds.is_none() {
            self.galaxy_delay = GALAXY_FIRST_DELAY;
            self.next_galaxy = self.next_galaxy.min(Instant::now() + GALAXY_FIRST_DELAY);
        }
        if let Some(buds) = buds.filter(|_| self.galaxy.is_none() && Instant::now() >= self.next_galaxy) {
            self.open_galaxy(buds);
        }

        // Everything else, and Galaxy Buds while their status channel is closed, through the GATT Battery Service.
        if let Some(d) = self.chosen.clone().filter(|_| self.galaxy.is_none() && Instant::now() >= self.next_standard) {
            self.next_standard = Instant::now() + STANDARD_INTERVAL;
            self.read_standard(&d);
        }
    }

    fn read_standard(&mut self, d: &Headphones) {
        match read_standard(&self.shared.stop, d.address) {
            Ok(Some(level)) => {
                self.standard_failed = false;
                self.shared.publish(Some(OtherBattery {
                    address: d.address,
                    name: d.name.clone(),
                    levels: [Some(level), None, None],
                    charging: [None; 3],
                    worn: [None; 2],
                    single: true,
                }));
            }
            Ok(None) => {}
            Err(e) => {
                if !self.standard_failed && !self.shared.stopped() {
                    log::warn("headphones", format!("{} battery not read: {e}", d.name));
                }
                self.standard_failed = true;
            }
        }
    }

    fn open_galaxy(&mut self, buds: Headphones) {
        self.generation += 1;
        let opened = connect_galaxy(&self.shared, &buds, self.generation).and_then(|galaxy| match galaxy {
            Some(g) => match request(&self.sender, &g) {
                Ok(()) => Ok(Some(g)),
                Err(e) => {
                    g.close(&self.shared);
                    Err(e)
                }
            },
            None => Ok(None),
        });
        match opened {
            Ok(Some(galaxy)) => {
                log::info(
                    "headphones",
                    format!("{} status channel open{}", buds.name, if galaxy.legacy { " (legacy)" } else { "" }),
                );
                self.galaxy = Some(galaxy);
            }
            Ok(None) => {
                log::info("headphones", format!("{} has no status channel", buds.name));
                self.back_off();
            }
            Err(e) => {
                if !self.shared.stopped() {
                    log::warn("headphones", format!("{} status channel not opened: {e}", buds.name));
                }
                self.back_off();
            }
        }
    }

    // Buds without the service would otherwise be queried over the air every 30 s.
    fn back_off(&mut self) {
        self.next_galaxy = Instant::now() + self.galaxy_delay;
        self.galaxy_delay = next_delay(self.galaxy_delay);
    }

    fn end_galaxy(&mut self) {
        if let Some(galaxy) = self.galaxy.take() {
            galaxy.close(&self.shared);
            self.back_off();
        }
    }

    fn loaded(&mut self, generation: u64, result: Result<u32>) {
        let Some(galaxy) = self.galaxy.as_mut().filter(|g| g.generation == generation) else {
            return;
        };
        let received = receive(galaxy, result).and_then(|status| request(&self.sender, galaxy).map(|()| status));
        match received {
            Ok(Some(status)) => {
                let battery = OtherBattery {
                    address: galaxy.address,
                    name: galaxy.name.clone(),
                    levels: status.levels,
                    charging: status.charging,
                    worn: status.worn,
                    single: false,
                };
                self.shared.publish(Some(battery));
            }
            Ok(None) => {}
            Err(e) => {
                if !self.shared.stopped() {
                    log::info("headphones", format!("{} status channel closed: {e}", galaxy.name));
                }
                self.end_galaxy();
            }
        }
    }
}

// Asks for the next chunk of the status channel; the worker gets it as `Message::Loaded`.
fn request(sender: &Sender<Message>, galaxy: &Galaxy) -> Result<()> {
    let sender = sender.clone();
    let generation = galaxy.generation;
    galaxy.reader.LoadAsync(256)?.when(move |result| {
        let _ = sender.send(Message::Loaded(generation, result));
    })
}

// Reads a completed chunk; the newest battery status it completes, if any.
fn receive(galaxy: &mut Galaxy, result: Result<u32>) -> Result<Option<BudsStatus>> {
    let n = result?;
    if n == 0 {
        return Err(Error::from_hresult(HRESULT::from_win32(ERROR_HANDLE_EOF.0)));
    }
    let mut chunk = vec![0u8; n as usize];
    galaxy.reader.ReadBytes(&mut chunk)?;
    galaxy.buffer.extend_from_slice(&chunk);
    Ok(split_frames(&mut galaxy.buffer, galaxy.legacy)
        .iter()
        .rev()
        .filter_map(|f| parse_buds(f, galaxy.legacy))
        .find(|s| s.levels.iter().any(Option::is_some)))
}

fn connect_galaxy(shared: &Shared, buds: &Headphones, generation: u64) -> Result<Option<Galaxy>> {
    let stop = &shared.stop;
    let device = wait!(stop, BluetoothDevice::FromBluetoothAddressAsync(buds.address)?, 5)?;
    // Windows read the service records at pairing: no query over the air.
    let services = wait!(stop, device.GetRfcommServicesWithCacheModeAsync(BluetoothCacheMode::Cached)?, 5)?;
    let services: Vec<RfcommDeviceService> = services.Services()?.into_iter().collect();
    let id = |s: &RfcommDeviceService| s.ServiceId().and_then(|i| i.Uuid()).ok();
    let service = GALAXY_SERVICES.iter().find_map(|g| services.iter().find(|s| id(s) == Some(*g)));
    let Some(service) = service.cloned() else {
        let _ = device.Close();
        return Ok(None);
    };
    let legacy = id(&service) == Some(GALAXY_SERVICES[1]);
    let socket = StreamSocket::new()?;
    {
        let mut state = lock(&shared.state);
        if shared.stopped() {
            return Err(Error::from_hresult(HRESULT::from_win32(ERROR_TIMEOUT.0)));
        }
        state.socket = Some(socket.clone());
    }
    let opened = (|| -> Result<DataReader> {
        wait!(
            stop,
            socket.ConnectWithProtectionLevelAsync(
                &service.ConnectionHostName()?,
                &service.ConnectionServiceName()?,
                SocketProtectionLevel::BluetoothEncryptionAllowNullAuthentication,
            )?,
            8
        )?;
        let reader = DataReader::CreateDataReader(&socket.InputStream()?)?;
        reader.SetInputStreamOptions(InputStreamOptions::Partial)?;
        Ok(reader)
    })();
    match opened {
        Ok(reader) => Ok(Some(Galaxy {
            address: buds.address,
            name: buds.name.clone(),
            generation,
            legacy,
            device,
            service,
            socket,
            reader,
            buffer: Vec::with_capacity(1024),
        })),
        Err(e) => {
            lock(&shared.state).socket = None;
            let _ = socket.Close();
            Err(e)
        }
    }
}

// Only Windows' existing LE record for this address is opened: headphones not known as an LE device are left alone,
// and no other device (a mouse, a keyboard) is ever touched.
fn read_standard(stop: &AtomicBool, address: u64) -> Result<Option<u8>> {
    let selector = BluetoothLEDevice::GetDeviceSelectorFromBluetoothAddress(address)?;
    let known = wait!(stop, DeviceInformation::FindAllAsyncAqsFilter(&selector)?, 4)?;
    let Some(info) = known.into_iter().next() else {
        return Ok(None);
    };
    let device = wait!(stop, BluetoothLEDevice::FromIdAsync(&info.Id()?)?, 4)?;
    let level = read_level(stop, &device);
    let _ = device.Close();
    level
}

fn read_level(stop: &AtomicBool, device: &BluetoothLEDevice) -> Result<Option<u8>> {
    let services =
        wait!(stop, device.GetGattServicesForUuidWithCacheModeAsync(BATTERY_SERVICE, BluetoothCacheMode::Cached)?, 3)?;
    if services.Status()? != GattCommunicationStatus::Success {
        return Ok(None);
    }
    let Some(service) = services.Services()?.into_iter().next() else {
        return Ok(None);
    };
    let level = (|| -> Result<Option<u8>> {
        let characteristics = wait!(
            stop,
            service.GetCharacteristicsForUuidWithCacheModeAsync(BATTERY_LEVEL, BluetoothCacheMode::Cached)?,
            3
        )?;
        if characteristics.Status()? != GattCommunicationStatus::Success {
            return Ok(None);
        }
        let Some(characteristic) = characteristics.Characteristics()?.into_iter().next() else {
            return Ok(None);
        };
        let value = wait!(stop, characteristic.ReadValueWithCacheModeAsync(BluetoothCacheMode::Uncached)?, 3)?;
        if value.Status()? != GattCommunicationStatus::Success {
            return Ok(None);
        }
        let buffer = value.Value()?;
        if buffer.Length()? != 1 {
            return Ok(None);
        }
        let level = DataReader::FromBuffer(&buffer)?.ReadByte()?;
        Ok((level <= 100).then_some(level))
    })();
    let _ = service.Close();
    level
}

// Remembered, authenticated and connected devices as Windows already knows them: no inquiry, so no radio scan.
// None when Windows could not be read, as opposed to nothing being paired.
fn catalog() -> Option<Vec<Headphones>> {
    let search = BLUETOOTH_DEVICE_SEARCH_PARAMS {
        dwSize: size_of::<BLUETOOTH_DEVICE_SEARCH_PARAMS>() as u32,
        fReturnAuthenticated: true.into(),
        fReturnRemembered: true.into(),
        fReturnConnected: true.into(),
        ..Default::default()
    };
    let mut info = BLUETOOTH_DEVICE_INFO { dwSize: size_of::<BLUETOOTH_DEVICE_INFO>() as u32, ..Default::default() };
    let find = match unsafe { BluetoothFindFirstDevice(&search, &mut info) } {
        Ok(find) => find,
        Err(e) if e.code() == ERROR_NO_MORE_ITEMS.to_hresult() => return Some(Vec::new()),
        Err(_) => return None,
    };
    let mut result = Vec::new();
    for _ in 0..128 {
        let name = native::device_name(&info);
        if (info.fRemembered.as_bool() || info.fAuthenticated.as_bool()) && is_headphones(info.ulClassofDevice, &name) {
            result.push(Headphones {
                address: unsafe { info.Address.Anonymous.ullLong },
                name,
                connected: info.fConnected.as_bool(),
            });
        }
        if result.len() >= 32 || unsafe { BluetoothFindNextDevice(find, &mut info) }.is_err() {
            break;
        }
    }
    unsafe {
        let _ = BluetoothFindDeviceClose(find);
    }
    Some(result)
}

// Audio major class of device, or a headphone-like name for devices that report another class.
fn is_headphones(class_of_device: u32, name: &str) -> bool {
    let lower = name.to_lowercase();
    class_of_device & 0x1f00 == 0x400 || NAME_HINTS.iter().any(|hint| lower.contains(hint))
}

// Samsung's company ID, or one of Samsung's own status services: never the name, which other brands share.
fn is_galaxy(vendor: Option<u16>, has_service: impl Fn(&GUID) -> bool) -> bool {
    vendor == Some(SAMSUNG) || GALAXY_SERVICES.iter().any(has_service)
}

// Raises `Message::Changed` whenever a Bluetooth Classic device connects (enters the watcher's set) or disconnects
// (leaves it).
fn watch_connections(sender: Sender<Message>) -> Result<DeviceWatcher> {
    // A Bluetooth Classic association endpoint that is connected.
    const CONNECTED: &str = r#"System.Devices.DevObjectType:=5 AND System.Devices.Aep.ProtocolId:="{E0CBF06C-CD8B-4647-BB8A-263B43F0F974}" AND System.Devices.Aep.IsConnected:=System.StructuredQueryType.Boolean#True"#;
    let watcher = DeviceInformation::CreateWatcherAqsFilter(&HSTRING::from(CONNECTED))?;
    let changed = move |sender: &Sender<Message>| {
        let _ = sender.send(Message::Changed);
    };
    let added = sender.clone();
    watcher.Added(&TypedEventHandler::new(move |_: Ref<DeviceWatcher>, _: Ref<DeviceInformation>| {
        changed(&added);
        Ok(())
    }))?;
    watcher.Removed(&TypedEventHandler::new(move |_: Ref<DeviceWatcher>, _: Ref<DeviceInformationUpdate>| {
        changed(&sender);
        Ok(())
    }))?;
    // Windows raises later additions and removals only to a watcher that also handles updates.
    watcher.Updated(&TypedEventHandler::new(|_: Ref<DeviceWatcher>, _: Ref<DeviceInformationUpdate>| Ok(())))?;
    watcher.Start()?;
    Ok(watcher)
}

// The connected headphones the AirPods side does not handle, staying on the previous choice while it is connected.
fn choose<'a>(
    devices: &'a [Headphones],
    previous: Option<u64>,
    is_airpods: &dyn Fn(u64) -> bool,
) -> Option<&'a Headphones> {
    let candidates: Vec<&Headphones> = devices.iter().filter(|d| d.connected && !is_airpods(d.address)).collect();
    candidates.iter().find(|d| Some(d.address) == previous).or_else(|| candidates.first()).copied()
}

fn is_fresh(at: Instant, now: Instant) -> bool {
    now.saturating_duration_since(at) < EXPIRY
}

fn fresh(reading: &Option<(OtherBattery, Instant)>, now: Instant) -> Option<&OtherBattery> {
    reading.as_ref().filter(|(_, at)| is_fresh(*at, now)).map(|(battery, _)| battery)
}

fn next_delay(delay: Duration) -> Duration {
    (delay * 2).min(GALAXY_MAX_DELAY)
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct BudsStatus {
    levels: [Option<u8>; 3],
    charging: [Option<bool>; 3],
    worn: [Option<bool>; 2],
}

// CRC-16/XMODEM (CCITT polynomial, initial value 0).
fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for value in data {
        crc ^= (*value as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
        }
    }
    crc
}

// The length field of a frame starting at `head` (at least 3 bytes).
fn frame_length(head: &[u8], legacy: bool) -> usize {
    if legacy { head[2] as usize } else { u16::from_le_bytes([head[1], head[2]]) as usize & 0x3ff }
}

// Takes the complete frames off the front of `buffer`, skipping bytes that cannot start one.
fn split_frames(buffer: &mut Vec<u8>, legacy: bool) -> Vec<Vec<u8>> {
    let start = if legacy { 0xfe } else { 0xfd };
    let mut frames = Vec::new();
    while buffer.len() >= 4 {
        if buffer[0] != start {
            buffer.remove(0);
            continue;
        }
        let n = frame_length(buffer, legacy);
        if !(3..=512).contains(&n) {
            buffer.remove(0);
            continue;
        }
        if buffer.len() < n + 4 {
            break;
        }
        frames.push(buffer.drain(..n + 4).collect());
    }
    frames
}

// Frame: start, length (2), message id, payload, CRC of id and payload (LE), end.
fn parse_buds(frame: &[u8], legacy: bool) -> Option<BudsStatus> {
    if frame.len() < 7 {
        return None;
    }
    let n = frame_length(frame, legacy);
    if n < 3
        || n + 4 != frame.len()
        || frame[frame.len() - 1] != if legacy { 0xee } else { 0xdd }
        || !legacy && frame[2] & 0x20 != 0
    {
        return None;
    }
    // 0x60: status update, 0x61: extended status update.
    if crc16(&frame[3..n + 1]) != u16::from_le_bytes([frame[n + 1], frame[n + 2]]) || !matches!(frame[3], 0x60 | 0x61) {
        return None;
    }
    let d = &frame[4..n + 1];
    let extended = frame[3] == 0x61;
    let b = if extended { 2 } else { 1 };
    let p = if extended { 6 } else { 5 };
    if d.len() <= p + usize::from(!legacy) {
        return None;
    }
    let level = |n: u8| (n <= 100).then_some(n);
    let worn = |n: u8| match n {
        1 => Some(true),
        2..=4 => Some(false),
        _ => None,
    };
    let worn = if legacy {
        [Some(matches!(d[p], 1 | 17)), Some(matches!(d[p], 16 | 17))]
    } else {
        [worn(d[p] >> 4), worn(d[p] & 15)]
    };
    let charging = if !legacy && !extended && d.len() >= 8 {
        [Some(d[7] & 16 != 0), Some(d[7] & 4 != 0), Some(d[7] & 1 != 0)]
    } else {
        [None; 3]
    };
    Some(BudsStatus {
        levels: [level(d[b]), level(d[b + 1]), if legacy { None } else { level(d[p + 1]) }],
        charging,
        worn,
    })
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(legacy: bool, id: u8, payload: &[u8]) -> Vec<u8> {
        let n = payload.len() + 3;
        let mut body = vec![id];
        body.extend_from_slice(payload);
        let mut crc = 0u16;
        for value in &body {
            crc ^= (*value as u16) << 8;
            for _ in 0..8 {
                crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
            }
        }
        let mut frame = if legacy {
            vec![0xfe, 0x00, n as u8]
        } else {
            let length = (n as u16).to_le_bytes();
            vec![0xfd, length[0], length[1]]
        };
        frame.extend_from_slice(&body);
        frame.extend_from_slice(&crc.to_le_bytes());
        frame.push(if legacy { 0xee } else { 0xdd });
        frame
    }

    #[test]
    fn crc_matches_xmodem_check_value() {
        assert_eq!(crc16(b"123456789"), 0x31c3);
    }

    #[test]
    fn parses_new_status_frame() {
        // Left in ear, right out; left and case charging.
        let f = frame(false, 0x60, &[0, 80, 70, 0, 0, 0x12, 55, 0x10 | 0x01]);
        assert_eq!(
            parse_buds(&f, false),
            Some(BudsStatus {
                levels: [Some(80), Some(70), Some(55)],
                charging: [Some(true), Some(false), Some(true)],
                worn: [Some(true), Some(false)],
            })
        );
    }

    #[test]
    fn parses_new_extended_status_frame() {
        let f = frame(false, 0x61, &[1, 0, 64, 101, 0, 0, 0x21, 30]);
        assert_eq!(
            parse_buds(&f, false),
            Some(BudsStatus {
                levels: [Some(64), None, Some(30)],
                charging: [None; 3],
                worn: [Some(false), Some(true)],
            })
        );
    }

    #[test]
    fn parses_legacy_status_frame() {
        let f = frame(true, 0x60, &[0, 90, 85, 0, 0, 17]);
        assert_eq!(
            parse_buds(&f, true),
            Some(BudsStatus {
                levels: [Some(90), Some(85), None],
                charging: [None; 3],
                worn: [Some(true), Some(true)],
            })
        );
    }

    #[test]
    fn rejects_bad_crc() {
        let mut f = frame(false, 0x60, &[0, 80, 70, 0, 0, 0x12, 55, 0x11]);
        let at = f.len() - 3;
        f[at] ^= 0xff;
        assert_eq!(parse_buds(&f, false), None);
    }

    #[test]
    fn rejects_wrong_terminator() {
        let mut f = frame(false, 0x60, &[0, 80, 70, 0, 0, 0x12, 55, 0x11]);
        *f.last_mut().unwrap() = 0xee;
        assert_eq!(parse_buds(&f, false), None);
        let mut f = frame(true, 0x60, &[0, 90, 85, 0, 0, 17]);
        *f.last_mut().unwrap() = 0xdd;
        assert_eq!(parse_buds(&f, true), None);
    }

    #[test]
    fn rejects_other_messages_and_short_payloads() {
        assert_eq!(parse_buds(&frame(false, 0x62, &[0, 80, 70, 0, 0, 0x12, 55, 0x11]), false), None);
        assert_eq!(parse_buds(&frame(false, 0x60, &[0, 80, 70, 0, 0, 0x12]), false), None);
    }

    #[test]
    fn splits_frames_out_of_a_stream() {
        let first = frame(false, 0x60, &[0, 80, 70, 0, 0, 0x12, 55, 0x11]);
        let second = frame(false, 0x61, &[1, 0, 64, 60, 0, 0, 0x21, 30]);
        let mut buffer = vec![0x00, 0x42];
        buffer.extend_from_slice(&first);
        buffer.extend_from_slice(&second[..5]);
        assert_eq!(split_frames(&mut buffer, false), vec![first]);
        assert_eq!(buffer, second[..5]);
        buffer.extend_from_slice(&second[5..]);
        assert_eq!(split_frames(&mut buffer, false), vec![second]);
        assert!(buffer.is_empty());
    }

    #[test]
    fn filters_headphones_by_class_or_name() {
        assert!(is_headphones(0x240404, "Anything"));
        assert!(is_headphones(0x0, "WH-1000XM5"));
        assert!(is_headphones(0x0, "Galaxy Buds2 Pro"));
        assert!(is_headphones(0x0, "Mis Auriculares"));
        assert!(!is_headphones(0x002540, "MX Keys"));
        assert!(!is_headphones(0x5a020c, "Pixel 8"));
    }

    #[test]
    fn galaxy_buds_are_told_by_samsungs_id_or_service_never_by_name() {
        let none = |_: &GUID| false;
        assert!(is_galaxy(Some(SAMSUNG), none));
        assert!(is_galaxy(None, |s: &GUID| *s == GALAXY_SERVICES[1]));
        // Pixel Buds and the like: another company, only the generic serial port service.
        assert!(!is_galaxy(Some(0x00E0), |s: &GUID| *s == GUID::from_u128(0x00001101_0000_1000_8000_00805f9b34fb)));
        assert!(!is_galaxy(Some(APPLE), none));
    }

    #[test]
    fn chooses_connected_headphones_that_are_not_airpods() {
        let device = |address, connected| Headphones { address, name: format!("{address}"), connected };
        let devices = [device(1, true), device(2, false), device(3, true), device(4, true)];
        let is_airpods = |a: u64| a == 1;
        assert_eq!(choose(&devices, None, &is_airpods).map(|d| d.address), Some(3));
        assert_eq!(choose(&devices, Some(4), &is_airpods).map(|d| d.address), Some(4));
        assert_eq!(choose(&devices, Some(2), &is_airpods).map(|d| d.address), Some(3));
        assert_eq!(choose(&devices[..2], None, &is_airpods), None);
    }

    #[test]
    fn readings_expire_after_ten_minutes() {
        let at = Instant::now();
        let battery = OtherBattery {
            address: 1,
            name: "Headphones".into(),
            levels: [Some(50), None, None],
            charging: [None; 3],
            worn: [None; 2],
            single: true,
        };
        let reading = Some((battery.clone(), at));
        assert!(is_fresh(at, at + Duration::from_secs(599)));
        assert!(!is_fresh(at, at + EXPIRY));
        assert_eq!(fresh(&reading, at + Duration::from_secs(60)), Some(&battery));
        assert_eq!(fresh(&reading, at + Duration::from_secs(601)), None);
    }

    #[test]
    fn retry_delay_doubles_up_to_ten_minutes() {
        let mut delay = GALAXY_FIRST_DELAY;
        let mut seen = Vec::new();
        for _ in 0..6 {
            delay = next_delay(delay);
            seen.push(delay.as_secs());
        }
        assert_eq!(seen, [60, 120, 240, 480, 600, 600]);
    }
}
