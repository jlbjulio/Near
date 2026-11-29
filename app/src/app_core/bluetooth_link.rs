//! Paired AirPods (devices with a present AAP service devnode) and their ACL link state, driven by HCI events, radio
//! arrival/removal and devnode notifications without polling. Events fire on CM notification or worker threads.
use crate::app_core::{log, mac, native};
use std::{
    collections::{HashMap, HashSet},
    ffi::c_void,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicIsize, AtomicPtr, Ordering},
    },
};
use windows::{
    Win32::Devices::DeviceAndDriverInstallation::{CM_NOTIFY_ACTION, CM_NOTIFY_EVENT_DATA, HCMNOTIFICATION},
    core::GUID,
};

/// A paired AirPods device; product_id comes from its Device ID record (0 when absent), known before connecting.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct LinkDevice {
    pub address: u64,
    pub name: String,
    pub up: bool,
    pub product_id: u16,
}

type LinkChangedHandler = Arc<dyn Fn(u64, bool) + Send + Sync>;
type DevicesChangedHandler = Arc<dyn Fn() + Send + Sync>;

struct Entry {
    // Present AAP service devnodes of the device (one per radio it is paired on), uppercase (ignore-case set).
    instance_ids: HashSet<String>,
    name: String,
    product_id: u16,
    up: bool,
}

impl Entry {
    fn new(instance_id: &str, name: String) -> Self {
        Self {
            instance_ids: HashSet::from([instance_id.to_uppercase()]),
            name,
            product_id: apple_product_id(instance_id),
            up: false,
        }
    }
}

#[derive(Default)]
struct State {
    devices: HashMap<u64, Entry>,
    // Uppercase path (ignore case) -> notification.
    radio_by_path: HashMap<String, isize>,
    radio_by_notify: HashMap<isize, String>,
    disposed: bool,
}

pub struct BluetoothLink {
    state: Mutex<State>,
    // The Arc given to the CM callbacks as context; released by dispose.
    context: AtomicPtr<BluetoothLink>,
    radio_class_notify: AtomicIsize,
    device_instance_notify: AtomicIsize,
    link_changed: Mutex<Option<LinkChangedHandler>>,
    devices_changed: Mutex<Option<DevicesChangedHandler>>,
}

impl BluetoothLink {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()),
            context: AtomicPtr::new(std::ptr::null_mut()),
            radio_class_notify: AtomicIsize::new(0),
            device_instance_notify: AtomicIsize::new(0),
            link_changed: Mutex::new(None),
            devices_changed: Mutex::new(None),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// ACL link of a known device went up (true) or down (false). Single subscriber (ConnectionManager).
    pub fn set_link_changed(&self, handler: impl Fn(u64, bool) + Send + Sync + 'static) {
        *self.link_changed.lock().unwrap() = Some(Arc::new(handler));
    }

    /// A device was paired/unpaired (its first AAP service devnode appeared or its last one was removed). Single
    /// subscriber (ConnectionManager).
    pub fn set_devices_changed(&self, handler: impl Fn() + Send + Sync + 'static) {
        *self.devices_changed.lock().unwrap() = Some(Arc::new(handler));
    }

    fn raise_link_changed(&self, address: u64, up: bool) {
        let handler = self.link_changed.lock().unwrap().clone();
        if let Some(handler) = handler {
            handler(address, up);
        }
    }

    fn raise_devices_changed(&self) {
        let handler = self.devices_changed.lock().unwrap().clone();
        if let Some(handler) = handler {
            handler();
        }
    }

    /// Registers notifications first, then reads the initial state (no events for it).
    pub fn start(self: &Arc<Self>) {
        let context = Arc::into_raw(self.clone()) as *mut BluetoothLink;
        self.context.store(context, Ordering::SeqCst);
        let context = context as *const c_void;
        self.radio_class_notify.store(
            native::register_interface_notification(&native::RADIO_INTERFACE, context, on_notify),
            Ordering::SeqCst,
        );
        self.device_instance_notify
            .store(native::register_device_instance_notification(context, on_notify), Ordering::SeqCst);
        for path in native::get_interfaces(&native::RADIO_INTERFACE) {
            self.add_radio(&path);
        }
        for instance_id in native::get_present_device_ids(native::AAP_SERVICE_PREFIX) {
            self.add_device(&instance_id, false);
        }
        log::info(
            "link",
            format!(
                "start: radio notify={}, AAP service device notify={}",
                self.radio_class_notify.load(Ordering::SeqCst) != 0,
                self.device_instance_notify.load(Ordering::SeqCst) != 0
            ),
        );
    }

    pub fn is_up(&self, address: u64) -> bool {
        self.lock().devices.get(&address).is_some_and(|e| e.up)
    }

    /// The device has a present AAP service devnode.
    pub fn is_listed(&self, address: u64) -> bool {
        self.lock().devices.contains_key(&address)
    }

    /// Any device whose link is up (startup choice when the last-used one is not up); 0 = none.
    pub fn first_up(&self) -> u64 {
        self.lock().devices.iter().find(|(_, e)| e.up).map_or(0, |(&address, _)| address)
    }

    /// Re-reads the connected flag, e.g. after AAP open fails with 1167 (an HCI disconnect can be lost over sleep).
    pub fn recheck(&self, address: u64) {
        let up;
        {
            let mut state = self.lock();
            let Some(entry) = state.devices.get_mut(&address) else {
                return;
            };
            up = query(address).0;
            if entry.up == up {
                return;
            }
            entry.up = up;
        }
        log::info("link", format!("recheck {}: link actually {}", mac::format(address), if up { "up" } else { "down" }));
        self.raise_link_changed(address, up);
    }

    /// The device's `LinkDevice::product_id`; 0 when not listed or absent.
    pub fn product_id(&self, address: u64) -> u16 {
        self.lock().devices.get(&address).map_or(0, |e| e.product_id)
    }

    pub fn snapshot(&self) -> Vec<LinkDevice> {
        self.lock()
            .devices
            .iter()
            .map(|(&address, e)| LinkDevice { address, name: e.name.clone(), up: e.up, product_id: e.product_id })
            .collect()
    }

    pub fn dispose(&self) {
        let radios: Vec<isize> = {
            let mut state = self.lock();
            if state.disposed {
                return;
            }
            state.disposed = true;
            state.radio_by_notify.keys().copied().collect()
        };
        // Unregistering waits for running callbacks; never called from a callback.
        unregister(self.radio_class_notify.load(Ordering::SeqCst));
        unregister(self.device_instance_notify.load(Ordering::SeqCst));
        for notify in radios {
            unregister(notify);
        }
        let context = self.context.swap(std::ptr::null_mut(), Ordering::SeqCst);
        if !context.is_null() {
            drop(unsafe { Arc::from_raw(context as *const BluetoothLink) });
        }
    }

    fn on_acl(&self, address: u64, connected: bool) {
        {
            let mut state = self.lock();
            match state.devices.get_mut(&address) {
                Some(entry) if entry.up != connected => entry.up = connected,
                entry => {
                    log::info(
                        "link",
                        format!(
                            "HCI ACL {} {} ({})",
                            mac::format(address),
                            if connected { "up" } else { "down" },
                            if entry.is_none() { "not an AAP service device" } else { "no change" }
                        ),
                    );
                    return;
                }
            }
        }
        log::info("link", format!("HCI ACL {} {}", mac::format(address), if connected { "up" } else { "down" }));
        self.raise_link_changed(address, connected);
    }

    // Links that came up before the radio's HCI registration raised no event, so they are re-checked here.
    fn add_radio(&self, path: &str) {
        let mut up = Vec::new();
        {
            let mut state = self.lock();
            let key = path.to_uppercase();
            if state.disposed || state.radio_by_path.contains_key(&key) {
                return;
            }
            let notify =
                native::register_handle_notification(path, self.context.load(Ordering::SeqCst) as *const c_void, on_notify);
            if notify != 0 {
                state.radio_by_path.insert(key, notify);
                state.radio_by_notify.insert(notify, path.to_string());
            }
            for (&address, entry) in state.devices.iter_mut() {
                if !entry.up && query(address).0 {
                    entry.up = true;
                    up.push(address);
                }
            }
            log::info(
                "link",
                format!("radio added {path}, HCI notify registered={}, links found up: {}", notify != 0, up.len()),
            );
        }
        for address in up {
            self.raise_link_changed(address, true);
        }
    }

    fn remove_radio(&self, notify: isize) {
        let mut down = Vec::new();
        {
            let mut state = self.lock();
            if state.disposed {
                return;
            }
            let Some(path) = state.radio_by_notify.remove(&notify) else {
                return;
            };
            state.radio_by_path.remove(&path.to_uppercase());
            for (&address, entry) in state.devices.iter_mut() {
                if entry.up && !query(address).0 {
                    entry.up = false;
                    down.push(address);
                }
            }
            log::info("link", format!("radio removed {path}, links now down: {}", down.len()));
        }
        unregister(notify);
        for address in down {
            self.raise_link_changed(address, false);
        }
    }

    fn add_device(&self, instance_id: &str, raise_events: bool) {
        let (ok, address) = mac::try_parse_interface_path(instance_id);
        if !ok {
            log::warn("link", format!("AAP service device without an address: {instance_id}"));
            return;
        }
        let up;
        // Queried under the lock: an HCI event racing with startup waits and is applied after the insert.
        {
            let mut state = self.lock();
            if state.disposed {
                return;
            }
            if let Some(known) = state.devices.get_mut(&address) {
                // Another radio's devnode of a listed device, or the start after the enumeration: nothing changes.
                known.instance_ids.insert(instance_id.to_uppercase());
                return;
            }
            let (link_up, name) = query(address);
            up = link_up;
            log::info(
                "link",
                format!(
                    "AAP service device {} {} \"{name}\", link {}",
                    if raise_events { "added" } else { "present" },
                    mac::format(address),
                    if up { "up" } else { "down" }
                ),
            );
            let mut entry = Entry::new(instance_id, name);
            entry.up = up;
            state.devices.insert(address, entry);
        }
        if raise_events {
            self.raise_devices_changed();
            if up {
                self.raise_link_changed(address, true);
            }
        }
    }

    // The device is dropped only when its last devnode (one per radio) is gone.
    fn remove_device(&self, instance_id: &str) {
        let (ok, address) = mac::try_parse_interface_path(instance_id);
        if !ok {
            return;
        }
        let was_up;
        {
            let mut state = self.lock();
            let Some(entry) = state.devices.get_mut(&address) else {
                return;
            };
            if !entry.instance_ids.remove(&instance_id.to_uppercase()) || !entry.instance_ids.is_empty() {
                return;
            }
            was_up = entry.up;
            state.devices.remove(&address);
        }
        log::info(
            "link",
            format!("AAP service device removed {}, link was {}", mac::format(address), if was_up { "up" } else { "down" }),
        );
        self.raise_devices_changed();
        if was_up {
            self.raise_link_changed(address, false);
        }
    }
}

// An unwinding panic must not cross the extern "system" boundary.
fn queue_work(work: impl FnOnce() + Send + 'static) {
    std::thread::spawn(move || {
        if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
            log::error("link", "device notification work failed", Some(&panic_text(&e)));
        }
    });
}

fn panic_text(e: &Box<dyn std::any::Any + Send>) -> String {
    e.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| e.downcast_ref::<String>().cloned()).unwrap_or_default()
}

unsafe extern "system" fn on_notify(
    notify: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    data: *const CM_NOTIFY_EVENT_DATA,
    _size: u32,
) -> u32 {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        handle_notify(notify.0 as isize, context, action.0, data as *const u8)
    }));
    if let Err(e) = result {
        // A panic escaping an extern callback ends the process unlogged.
        log::error("link", "device notification failed", Some(&panic_text(&e)));
    }
    0
}

unsafe fn handle_notify(notify: isize, context: *const c_void, action: i32, data: *const u8) {
    // The context Arc lives until dispose, which unregisters (waiting for running callbacks) before releasing it.
    let link = unsafe { &*(context as *const BluetoothLink) };
    let owned = || unsafe {
        Arc::increment_strong_count(context as *const BluetoothLink);
        Arc::from_raw(context as *const BluetoothLink)
    };
    let guid_at = |offset: usize| unsafe { (data.add(offset) as *const GUID).read_unaligned() };
    match action {
        native::CM_NOTIFY_ACTION_DEVICE_CUSTOM_EVENT => {
            if guid_at(native::EVENT_GUID_OFFSET) == native::HCI_EVENT
                && unsafe { (data.add(native::EVENT_DATA_SIZE_OFFSET) as *const u32).read_unaligned() } >= 10
            {
                // BTH_HCI_EVENT_INFO: address u64 @0, connectionType @8 (1 = ACL), connected @9.
                let hci = unsafe { data.add(native::EVENT_DATA_OFFSET) };
                if unsafe { *hci.add(8) } == 1 {
                    link.on_acl(unsafe { (hci as *const u64).read_unaligned() }, unsafe { *hci.add(9) } != 0);
                }
            }
        }
        native::CM_NOTIFY_ACTION_INTERFACE_ARRIVAL if guid_at(native::EVENT_GUID_OFFSET) == native::RADIO_INTERFACE => {
            let path = unsafe { native::read_wide(data.add(native::SYMBOLIC_LINK_OFFSET) as *const u16) };
            // Device queries and registrations are blocking: keep them off the notification thread.
            let link = owned();
            queue_work(move || link.add_radio(&path));
        }
        native::CM_NOTIFY_ACTION_DEVICE_INSTANCE_ENUMERATED
        | native::CM_NOTIFY_ACTION_DEVICE_INSTANCE_STARTED
        | native::CM_NOTIFY_ACTION_DEVICE_INSTANCE_REMOVED => {
            // Raised for every device in the system: only AAP service devnodes are of interest.
            let id = unsafe { native::read_wide(data.add(native::INSTANCE_ID_OFFSET) as *const u16) };
            let prefix = native::AAP_SERVICE_PREFIX;
            if id.len() < prefix.len() || !id.is_char_boundary(prefix.len()) || !id[..prefix.len()].eq_ignore_ascii_case(prefix)
            {
                return;
            }
            let link = owned();
            if action == native::CM_NOTIFY_ACTION_DEVICE_INSTANCE_REMOVED {
                queue_work(move || link.remove_device(&id));
            } else {
                queue_work(move || link.add_device(&id, true));
            }
        }
        native::CM_NOTIFY_ACTION_DEVICE_REMOVE_COMPLETE => {
            let link = owned();
            queue_work(move || link.remove_radio(notify));
        }
        _ => {}
    }
}

fn query(address: u64) -> (bool, String) {
    let Some((radio, info)) = native::try_find_paired_device(address) else {
        return (false, String::new());
    };
    native::close_handle(radio);
    (info.fConnected.as_bool(), native::device_name(&info))
}

fn unregister(notify: isize) {
    if notify != 0 {
        native::cm_unregister_notification(notify);
    }
}

// Windows names the service devnode after the Device ID record: "...}_VID&0001004c_PID&2024\..." (VID source 0001 =
// Bluetooth SIG assigned, 004C = Apple). 0 for another vendor or no record ("_LOCALMFG&...").
fn apple_product_id(instance_id: &str) -> u16 {
    const MARKER: &str = "_VID&0001004C_PID&";
    let upper = instance_id.to_uppercase();
    let Some(at) = upper.find(MARKER) else {
        return 0;
    };
    let digits = &upper[at + MARKER.len()..];
    let digits = &digits[..digits.len().min(4)];
    // ushort.TryParse with HexNumber: hex digits only, surrounding white space allowed.
    let digits = digits.trim();
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_hexdigit()) {
        return 0;
    }
    u16::from_str_radix(digits, 16).unwrap_or(0)
}
