//! Mac-like nearby popup logic. Always scans passively; an advert counts only when its address resolves with the IRK
//! of a paired AirPods that has proximity keys and whose link to Windows is down. An offer appears when that pair's
//! lid opens (first advert with the lid open after closed or unseen) with at least one bud in the case; closing the
//! lid removes it unless it is connecting. `dismiss` removes it, and only the next opening shows it again.
//! Single-battery models (AirPods Max) have no lid or case signal: their offer appears when the pair starts
//! advertising after being gone, and a dismissal lasts until it is gone again. 45 s without adverts = gone (offer
//! removed, lid state forgotten). The offers-changed event fires on worker threads (BLE, CM notification, timer or
//! connect), only on a real change; handlers must not block and should read `offers`.
use crate::app_core::{
    aap::ProximityKeys,
    aap_session::AapSession,
    connection_manager::{ConnectionManager, Event, Signal, SignalError, ThreadTimer},
    log, mac,
    models::{self, AirPodsModel},
    native,
};
use crate::nearby::{
    nearby_native,
    proximity::{self, Aes, PodBatteries},
};
use std::{
    collections::HashMap,
    ffi::c_void,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, Weak,
        atomic::{AtomicIsize, AtomicPtr, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use windows::Win32::Devices::DeviceAndDriverInstallation::{CM_NOTIFY_ACTION, CM_NOTIFY_EVENT_DATA, HCMNOTIFICATION};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum OfferState {
    Offer,
    Connecting,
    Connected,
    /// Windows rejected the connect request, no link within 10 s, or attaching failed; Retry = connect again.
    Failed,
}

/// One nearby pair offered for connecting.
#[derive(Clone, PartialEq, Debug)]
pub struct NearbyOffer {
    pub address: u64,
    pub name: String,
    pub model: &'static AirPodsModel,
    pub batteries: PodBatteries,
    pub state: OfferState,
}

const GONE_MS: u64 = 45_000;
const LOST_RSSI: i16 = -127;
const MISS_LOG_INTERVAL_MS: u64 = 10_000;
const MAX_RESOLVED_ADDRESSES: usize = 256;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SCAN_RETRY_FIRST: Duration = Duration::from_secs(2);
const SCAN_RETRY_MAX: Duration = Duration::from_secs(120);
// A pair missing from the service's device list is kept this long: the list empties briefly during re-plugs.
const REMOVE_DELAY: Duration = Duration::from_secs(5);

fn tick_count_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

// All members are used under the service's lock.
struct Pair {
    address: u64,
    keys: Option<Arc<ProximityKeys>>,
    irk_cipher: Option<Aes>,
    enc_cipher: Option<Aes>,
    name: String,
    model_number: Option<String>,
    link_up: bool,
    present: bool,
    lid_open: bool,
    /// Last advert's bud-in-case flag; only used to log changes.
    bud_in_case: bool,
    /// Last advert: lid closed with both buds in the case (the case sends a short burst, then goes silent).
    in_closed_case: bool,
    last_seen: u64,
    generation: i32,
    /// When the pair left the service's device list, while it is kept for REMOVE_DELAY.
    missing_since: Option<Instant>,
    offer: Option<NearbyOffer>,
    /// Set when the link comes up during a connect; cancelled to abandon the connect.
    link: Option<Signal>,
}

impl Pair {
    fn new(address: u64) -> Self {
        Self {
            address,
            keys: None,
            irk_cipher: None,
            enc_cipher: None,
            name: String::new(),
            model_number: None,
            link_up: false,
            present: false,
            lid_open: false,
            bud_in_case: false,
            in_closed_case: false,
            last_seen: 0,
            generation: 0,
            missing_since: None,
            offer: None,
            link: None,
        }
    }

    fn nearby(&self) -> bool {
        self.present && !self.link_up && !self.in_closed_case
    }

    /// False when `keys` is the instance already in use (the settings store replaces it on change).
    fn set_keys(&mut self, keys: Arc<ProximityKeys>) -> bool {
        if self.keys.as_ref().is_some_and(|k| Arc::ptr_eq(k, &keys)) {
            return false;
        }
        self.dispose();
        self.irk_cipher = Some(proximity::create_irk_cipher(&keys.irk));
        self.enc_cipher = Some(proximity::create_cipher(&keys.enc_key));
        self.keys = Some(keys);
        true
    }

    fn cancel_connect(&mut self) {
        if let Some(link) = self.link.take() {
            link.try_set_canceled();
        }
    }

    fn dispose(&mut self) {
        self.irk_cipher = None;
        self.enc_cipher = None;
    }
}

#[derive(Default)]
struct Inner {
    // In insertion order.
    pairs: Vec<Pair>,
    // Advertising address -> pair address, None = not ours. RPAs rotate about every 15 min, so hits stay cached.
    resolved: HashMap<u64, Option<u64>>,
    expiry_armed: bool,
    generation: i32,
    // Valid proximity adverts that resolve to no paired AirPods, logged as one count per 10 s.
    misses: i32,
    miss_window_start: u64,
    // Adverts of a paired AirPods dropped because the encrypted block does not confirm them, same logging.
    drops: i32,
    drop_window_start: u64,
}

impl Inner {
    fn pair(&mut self, address: u64) -> Option<&mut Pair> {
        self.pairs.iter_mut().find(|p| p.address == address)
    }
}

pub struct NearbyService {
    me: Weak<NearbyService>,
    connections: Arc<ConnectionManager>,
    // The scan lock is never taken while holding `lock`: wpn_ble_stop waits for running callbacks, which take `lock`.
    lock: Mutex<Inner>,
    // Guards `disposed`.
    scan_lock: Mutex<bool>,
    refresh_lock: Mutex<()>,
    expiry: ThreadTimer,
    // Restarts of a watcher that stopped on its own since the last advert.
    scan_retries: AtomicU32,
    radio_notify: AtomicIsize,
    // The Arc given to the CM callback as context; released by dispose.
    context: AtomicPtr<NearbyService>,
    subscriptions: Mutex<Option<(usize, usize)>>,
    offers: Mutex<Arc<Vec<NearbyOffer>>>,
    offers_changed: Event<dyn Fn() + Send + Sync>,
    nearby_changed: Event<dyn Fn() + Send + Sync>,
    case_opened: Event<dyn Fn(u64) + Send + Sync>,
}

impl NearbyService {
    pub fn new(connections: &Arc<ConnectionManager>) -> Arc<Self> {
        Arc::new_cyclic(|me: &Weak<NearbyService>| {
            let timer_owner = me.clone();
            Self {
                me: me.clone(),
                connections: connections.clone(),
                lock: Mutex::new(Inner::default()),
                scan_lock: Mutex::new(false),
                refresh_lock: Mutex::new(()),
                expiry: ThreadTimer::new(move || {
                    if let Some(service) = timer_owner.upgrade() {
                        service.on_expiry();
                    }
                }),
                scan_retries: AtomicU32::new(0),
                radio_notify: AtomicIsize::new(0),
                context: AtomicPtr::new(std::ptr::null_mut()),
                subscriptions: Mutex::new(None),
                offers: Mutex::new(Arc::new(Vec::new())),
                offers_changed: Event::default(),
                nearby_changed: Event::default(),
                case_opened: Event::default(),
            }
        })
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Current offers (immutable snapshot).
    pub fn offers(&self) -> Arc<Vec<NearbyOffer>> {
        self.offers.lock().unwrap().clone()
    }

    pub fn add_offers_changed(&self, handler: impl Fn() + Send + Sync + 'static) -> usize {
        self.offers_changed.add(Arc::new(handler))
    }

    /// `is_nearby` changed for some pair. Same threading as offers-changed; handlers must not block and should call
    /// `is_nearby`.
    pub fn add_nearby_changed(&self, handler: impl Fn() + Send + Sync + 'static) -> usize {
        self.nearby_changed.add(Arc::new(handler))
    }

    /// A paired AirPods' case lid opened, or a bud left the case (proximity adverts), whatever the link state. Raised
    /// on the BLE thread on the edge only; handlers must not block. Not raised for single-battery models (no case
    /// signal).
    pub fn add_case_opened(&self, handler: impl Fn(u64) + Send + Sync + 'static) -> usize {
        self.case_opened.add(Arc::new(handler))
    }

    /// "Connected to another device": the pair's proximity adverts are seen (resolved with its keys, last one less
    /// than 45 s ago) while its link to Windows is down, unless the last one said both buds are in the closed case.
    pub fn is_nearby(&self, address: u64) -> bool {
        self.inner().pairs.iter().any(|p| p.address == address && p.nearby())
    }

    pub fn start(&self) {
        log::info("nearby", "start");
        let context = Arc::into_raw(self.me.upgrade().expect("NearbyService started after drop")) as *mut NearbyService;
        self.context.store(context, Ordering::SeqCst);
        let me = self.me.clone();
        let link = self.connections.add_link_changed(move |address, up| {
            if let Some(me) = me.upgrade() {
                me.on_link_changed(address, up);
            }
        });
        let me = self.me.clone();
        let devices = self.connections.add_devices_changed(move || {
            if let Some(me) = me.upgrade() {
                me.refresh();
            }
        });
        *self.subscriptions.lock().unwrap() = Some((link, devices));
        // Starts the scan once a pair with keys is listed.
        self.refresh();
        // A radio that is switched back on (or plugged in) re-arrives as an interface; the watcher has stopped by then.
        self.radio_notify.store(
            native::register_interface_notification(&native::RADIO_INTERFACE, context as *const c_void, on_radio_notify),
            Ordering::SeqCst,
        );
    }

    /// User clicked Connect (or Retry): asks Windows to connect audio, waits up to 10 s for the link, then switches
    /// the session to this pair. The only place that pages the AirPods. Blocking.
    pub fn connect_async(&self, address: u64) {
        let link = Signal::new();
        {
            let mut inner = self.inner();
            let pair = inner.pair(address);
            let state = pair.as_ref().and_then(|p| p.offer.as_ref()).map(|o| o.state);
            let Some(pair) = pair.filter(|_| matches!(state, Some(OfferState::Offer | OfferState::Failed))) else {
                log::info(
                    "nearby",
                    format!(
                        "connect {}: ignored, offer state={}",
                        mac::format(address),
                        state.map_or("none".to_string(), |s| format!("{s:?}"))
                    ),
                );
                return;
            };
            pair.link = Some(link.clone());
            // set_link_up completes the wait only when the link comes up; a Retry after a failed attach finds it up
            // already.
            if pair.link_up {
                link.try_set_result();
            }
            let offer = pair.offer.as_mut().unwrap();
            let previous = offer.state;
            offer.state = OfferState::Connecting;
            log::info(
                "nearby",
                format!(
                    "connect {}: offer {previous:?} -> Connecting, linkUp={}",
                    mac::format(address),
                    csharp_bool(pair.link_up)
                ),
            );
            self.publish(&inner);
        }
        self.raise_offers_changed();
        let mut result = OfferState::Failed;
        // One 10 s budget for link up and attach. A refused request (hr < 0) still waits: Windows or the AirPods may
        // connect anyway, and only "no link" or "no attach" within the budget is a failure.
        let deadline = tick_count_ms() + CONNECT_TIMEOUT.as_millis() as u64;
        let hr = nearby_native::wpn_bt_connect_audio(address);
        log::info("nearby", format!("connect {}: connect audio hr=0x{hr:08X}", mac::format(address)));
        match link.wait(Some(remaining(deadline))) {
            Ok(()) => {
                log::info("nearby", format!("connect {}: link up, attaching", mac::format(address)));
                let attached =
                    self.connections.connect_async(address) || self.wait_for_attach(address, deadline);
                log::info("nearby", format!("connect {}: attached={}", mac::format(address), csharp_bool(attached)));
                if attached {
                    result = OfferState::Connected;
                }
            }
            // No link within 10 s.
            Err(SignalError::Timeout) => {
                log::info("nearby", format!("connect {}: no link within 10 s", mac::format(address)));
            }
            // Cancelled or dismissed; the offer was already updated.
            Err(SignalError::Cancelled) => {
                log::info("nearby", format!("connect {}: link wait cancelled", mac::format(address)));
            }
        }
        let changed;
        {
            let mut inner = self.inner();
            let pair = inner.pair(address);
            changed = pair
                .as_ref()
                .is_some_and(|p| p.link.as_ref().is_some_and(|l| l.ptr_eq(&link)) && p.offer.is_some());
            if changed {
                let pair = pair.unwrap();
                pair.link = None;
                pair.offer.as_mut().unwrap().state = result;
            }
            if changed {
                self.publish(&inner);
            }
            log::info(
                "nearby",
                format!(
                    "connect {}: result {result:?}{}",
                    mac::format(address),
                    if changed { "" } else { " (offer already changed, not applied)" }
                ),
            );
        }
        if changed {
            self.raise_offers_changed();
        }
    }

    // connect_async failed but its retry series (or the link-up attach) may still attach the pair within the budget.
    fn wait_for_attach(&self, address: u64, deadline: u64) -> bool {
        let attached = Signal::new();
        let signal = attached.clone();
        let id = self.connections.add_attached(move |session: &Arc<AapSession>| {
            if session.address() == address {
                signal.try_set_result();
            }
        });
        let result = if self.connections.session().is_some_and(|s| s.address() == address) {
            true
        } else {
            attached.wait(Some(remaining(deadline))).is_ok()
        };
        self.connections.remove_attached(id);
        result
    }

    /// Stops waiting for every connect in progress; those offers go back to `OfferState::Offer`.
    pub fn cancel_connect(&self) {
        let mut changed = false;
        {
            let mut inner = self.inner();
            for pair in inner.pairs.iter_mut() {
                if pair.link.is_some()
                    && let Some(previous) = pair.offer.as_ref().map(|o| o.state)
                {
                    pair.cancel_connect();
                    pair.offer.as_mut().unwrap().state = OfferState::Offer;
                    changed = true;
                    log::info(
                        "nearby",
                        format!("connect {} cancelled: offer {previous:?} -> Offer", mac::format(pair.address)),
                    );
                }
            }
            if changed {
                self.publish(&inner);
            }
        }
        if changed {
            self.raise_offers_changed();
        }
    }

    /// "Not now" (or the UI closing a Connected offer): hides the offer until the lid closes and opens again.
    pub fn dismiss(&self, address: u64) {
        let changed;
        {
            let mut inner = self.inner();
            let pair = inner.pair(address).filter(|p| p.offer.is_some());
            changed = pair.is_some();
            if let Some(pair) = pair {
                log::info(
                    "nearby",
                    format!("offer {} dismissed (was {:?})", mac::format(address), pair.offer.as_ref().unwrap().state),
                );
                pair.cancel_connect();
                pair.offer = None;
                self.publish(&inner);
            }
        }
        if changed {
            self.raise_offers_changed();
        }
    }

    pub fn dispose(&self) {
        log::info("nearby", "dispose");
        if let Some((link, devices)) = self.subscriptions.lock().unwrap().take() {
            self.connections.remove_link_changed(link);
            self.connections.remove_devices_changed(devices);
        }
        let notify = self.radio_notify.swap(0, Ordering::SeqCst);
        if notify != 0 {
            native::cm_unregister_notification(notify);
        }
        {
            let mut disposed = self.scan_lock.lock().unwrap();
            *disposed = true;
            nearby_native::wpn_ble_stop();
        }
        {
            let mut inner = self.inner();
            self.expiry.dispose();
            for pair in inner.pairs.iter_mut() {
                pair.cancel_connect();
                pair.dispose();
            }
            inner.pairs.clear();
            inner.resolved.clear();
        }
        let context = self.context.swap(std::ptr::null_mut(), Ordering::SeqCst);
        if !context.is_null() {
            drop(unsafe { Arc::from_raw(context as *const NearbyService) });
        }
    }

    // Stop + start revives a watcher that aborted (e.g. radio off). A failed start (no radio) is retried on the next
    // radio arrival or link-up, a watcher that stops on its own with backoff. Only pairs with keys use the scan, so
    // without any the watcher stays off.
    fn restart_scan(&self) {
        let disposed = self.scan_lock.lock().unwrap();
        if *disposed {
            return;
        }
        nearby_native::wpn_ble_stop();
        if self.inner().pairs.is_empty() {
            log::info("nearby", "BLE watcher off (no AirPods with proximity keys)");
            return;
        }
        let me = self.me.clone();
        let advert: nearby_native::AdvertCallback = Arc::new(move |address, address_type, rssi, data: &[u8]| {
            // Windows reports a device it stopped hearing (~60 s after its last advert) with RSSI -127 and that
            // advert's old payload: not an advert.
            if rssi == LOST_RSSI {
                return;
            }
            let Some(service) = me.upgrade() else {
                return;
            };
            let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                service.handle_advert(address, address_type, data)
            }));
            if handled.is_err() {
                // A panic escaping the WinRT callback ends the process unlogged.
                log::error("nearby", "advert handler failed", None);
            }
        });
        let me = self.me.clone();
        let stopped: nearby_native::StoppedCallback = Arc::new(move |error| {
            if let Some(service) = me.upgrade() {
                service.on_scan_stopped(error);
            }
        });
        let hr = nearby_native::wpn_ble_start(advert, stopped);
        log::info("nearby", format!("BLE watcher restarted, hr=0x{hr:08X}"));
    }

    // BLE thread: the watcher stopped on its own. Restarted after a delay that doubles while it keeps stopping
    // without delivering an advert.
    fn on_scan_stopped(&self, error: i32) {
        let attempt = self.scan_retries.fetch_add(1, Ordering::SeqCst);
        let delay = scan_retry_delay(attempt);
        log::warn("nearby", format!("BLE watcher stopped (error {error}), restart in {} s", delay.as_secs()));
        let me = self.me.clone();
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            if let Some(me) = me.upgrade() {
                me.restart_scan();
            }
        });
    }

    fn handle_advert(&self, address: u64, address_type: u8, data: &[u8]) {
        if !proximity::is_valid(address, address_type, data) {
            return;
        }
        self.scan_retries.store(0, Ordering::Relaxed);
        let changed;
        let nearby_changed;
        let mut case_opened = 0;
        {
            let mut guard = self.inner();
            let inner = &mut *guard;
            let pair_address = match inner.resolved.get(&address) {
                Some(&hit) => hit,
                None => {
                    let hit = resolve(&inner.pairs, address);
                    if inner.resolved.len() >= MAX_RESOLVED_ADDRESSES {
                        inner.resolved.clear();
                    }
                    inner.resolved.insert(address, hit);
                    hit
                }
            };
            let Some(pair_index) = pair_address.and_then(|a| inner.pairs.iter().position(|p| p.address == a)) else {
                count_and_log(&mut inner.misses, &mut inner.miss_window_start, "matched no paired AirPods");
                return;
            };
            let pair = &mut inner.pairs[pair_index];
            // The resolved address never expires and bytes 5-8 are clear: an advert counts only when its encrypted
            // levels confirm the clear ones, so a captured advert with flipped bits does nothing.
            let model: &'static AirPodsModel = pair
                .offer
                .as_ref()
                .map(|o| o.model)
                .or_else(|| models::from_proximity_id(proximity::model_id(data)))
                .or_else(|| models::from_model_number(pair.model_number.as_deref()))
                .unwrap_or(&models::UNKNOWN);
            let previous = pair.offer.as_ref().map(|o| o.batteries).unwrap_or_default();
            let batteries = pair
                .enc_cipher
                .as_ref()
                .and_then(|cipher| proximity::read_batteries(data, cipher, model.single_battery, &previous));
            let Some(batteries) = batteries else {
                count_and_log(
                    &mut inner.drops,
                    &mut inner.drop_window_start,
                    "dropped (encrypted levels do not confirm the clear ones)",
                );
                return;
            };
            let was_nearby = pair.nearby();
            let was_open = pair.lid_open;
            let was_bud_in_case = pair.bud_in_case;
            changed = update(pair, data, model, batteries, &mut inner.expiry_armed, &self.expiry);
            nearby_changed = pair.nearby() != was_nearby;
            if ((!was_open && pair.lid_open) || (was_bud_in_case && !pair.bud_in_case))
                && !model.single_battery
            {
                case_opened = pair.address;
            }
            if changed {
                self.publish(inner);
            }
        }
        self.raise(changed, nearby_changed);
        if case_opened != 0 {
            for handler in self.case_opened.handlers() {
                handler(case_opened);
            }
        }
    }

    fn on_expiry(&self) {
        let mut changed = false;
        let mut nearby_changed = false;
        {
            let mut inner = self.inner();
            let now = tick_count_ms();
            let mut next = u64::MAX;
            for pair in inner.pairs.iter_mut() {
                if !pair.present {
                    continue;
                }
                let due = pair.last_seen + GONE_MS;
                if due > now {
                    next = next.min(due);
                    continue;
                }
                nearby_changed |= pair.nearby();
                pair.present = false;
                pair.lid_open = false;
                log::info(
                    "nearby",
                    format!(
                        "{} gone (no adverts for 45 s), offer={}",
                        mac::format(pair.address),
                        pair.offer.as_ref().map_or("none".to_string(), |o| format!("{:?}", o.state))
                    ),
                );
                if pair.offer.as_ref().is_some_and(|o| matches!(o.state, OfferState::Offer | OfferState::Failed)) {
                    pair.offer = None;
                    changed = true;
                }
            }
            inner.expiry_armed = next != u64::MAX;
            if inner.expiry_armed {
                self.expiry.change(Some(Duration::from_millis(next - now)));
            }
            if changed {
                self.publish(&inner);
            }
        }
        self.raise(changed, nearby_changed);
    }

    // CM notification thread.
    fn on_link_changed(&self, address: u64, up: bool) {
        let mut changed = false;
        let mut nearby_changed = false;
        {
            let mut inner = self.inner();
            if let Some(pair) = inner.pair(address) {
                let was_nearby = pair.nearby();
                changed = set_link_up(pair, up);
                nearby_changed = pair.nearby() != was_nearby;
            }
            if changed {
                self.publish(&inner);
            }
        }
        self.raise(changed, nearby_changed);
        // No radio-state event exists in app_core; a link coming up also means the radio is on.
        if up {
            let me = self.me.clone();
            std::thread::spawn(move || {
                if let Some(me) = me.upgrade() {
                    me.restart_scan();
                }
            });
        }
    }

    // Pairs = paired AirPods with proximity keys. Serialized so an older device list never overwrites a newer one.
    fn refresh(&self) {
        let mut changed = false;
        let mut nearby_changed = false;
        let mut recheck = false;
        let scan_changed;
        {
            let _refresh = self.refresh_lock.lock().unwrap();
            let devices = self.connections.get_devices();
            let mut inner = self.inner();
            let had_pairs = !inner.pairs.is_empty();
            inner.generation += 1;
            let generation = inner.generation;
            let mut keys_changed = false;
            for device in &devices {
                let Some(keys) = self.connections.settings().get_keys(device.address) else {
                    continue;
                };
                if inner.pair(device.address).is_none() {
                    log::info(
                        "nearby",
                        format!(
                            "pair {} added (has keys), linkUp={}",
                            mac::format(device.address),
                            csharp_bool(device.link_up)
                        ),
                    );
                    inner.pairs.push(Pair::new(device.address));
                }
                let pair = inner.pair(device.address).unwrap();
                if pair.set_keys(keys) {
                    keys_changed = true;
                }
                pair.generation = generation;
                pair.model_number = device.model_number.clone();
                if pair.name != device.name {
                    pair.name = device.name.clone();
                    if let Some(offer) = pair.offer.as_mut() {
                        offer.name = device.name.clone();
                        changed = true;
                    }
                }
                let was_nearby = pair.nearby();
                changed |= set_link_up(pair, device.link_up);
                nearby_changed |= pair.nearby() != was_nearby;
            }
            let now = Instant::now();
            let mut index = 0;
            while index < inner.pairs.len() {
                let pair = &mut inner.pairs[index];
                if pair.generation == generation {
                    pair.missing_since = None;
                    index += 1;
                    continue;
                }
                // Still keyed: the list emptied for a re-plug, so the lid state and offer survive a short gap.
                let missing_since = *pair.missing_since.get_or_insert(now);
                if now < missing_since + REMOVE_DELAY && self.connections.settings().has_keys(pair.address) {
                    recheck = true;
                    index += 1;
                    continue;
                }
                let mut pair = inner.pairs.remove(index);
                log::info("nearby", format!("pair {} removed (unpaired or keys gone)", mac::format(pair.address)));
                pair.cancel_connect();
                pair.dispose();
                changed |= pair.offer.is_some();
                nearby_changed |= pair.nearby();
                keys_changed = true;
            }
            if keys_changed {
                inner.resolved.clear();
            }
            if changed {
                self.publish(&inner);
            }
            scan_changed = had_pairs == inner.pairs.is_empty();
        }
        self.raise(changed, nearby_changed);
        // The scan runs only while a pair has keys.
        if scan_changed {
            let me = self.me.clone();
            std::thread::spawn(move || {
                if let Some(me) = me.upgrade() {
                    me.restart_scan();
                }
            });
        }
        if recheck {
            let me = self.me.clone();
            std::thread::spawn(move || {
                std::thread::sleep(REMOVE_DELAY);
                if let Some(me) = me.upgrade()
                    && !*me.scan_lock.lock().unwrap()
                {
                    me.refresh();
                }
            });
        }
    }

    fn raise_offers_changed(&self) {
        for handler in self.offers_changed.handlers() {
            handler();
        }
    }

    // Outside the lock.
    fn raise(&self, offers_changed: bool, nearby_changed: bool) {
        if offers_changed {
            self.raise_offers_changed();
        }
        if nearby_changed {
            for handler in self.nearby_changed.handlers() {
                handler();
            }
        }
    }

    // Under the lock.
    fn publish(&self, inner: &Inner) {
        let offers: Vec<NearbyOffer> = inner.pairs.iter().filter_map(|p| p.offer.clone()).collect();
        *self.offers.lock().unwrap() = Arc::new(offers);
    }
}

fn scan_retry_delay(attempt: u32) -> Duration {
    SCAN_RETRY_FIRST.saturating_mul(1 << attempt.min(16)).min(SCAN_RETRY_MAX)
}

fn remaining(deadline: u64) -> Duration {
    Duration::from_millis(deadline.saturating_sub(tick_count_ms()))
}

fn csharp_bool(value: bool) -> &'static str {
    if value { "True" } else { "False" }
}

// Under the lock.
fn count_and_log(count: &mut i32, window_start: &mut u64, what: &str) {
    if let Some(told) = tally(count, window_start, tick_count_ms()) {
        log::info("nearby", format!("{told} proximity adverts {what} within {MISS_LOG_INTERVAL_MS} ms"));
    }
}

// Counts one; returns the finished window's count when this one arrives after it, so a window never stretches over a
// quiet gap.
fn tally(count: &mut i32, window_start: &mut u64, now: u64) -> Option<i32> {
    let mut told = None;
    if *count > 0 && now - *window_start >= MISS_LOG_INTERVAL_MS {
        told = Some(*count);
        *count = 0;
    }
    if *count == 0 {
        *window_start = now;
    }
    *count += 1;
    told
}

fn resolve(pairs: &[Pair], address: u64) -> Option<u64> {
    pairs
        .iter()
        .find(|p| p.irk_cipher.as_ref().is_some_and(|irk| proximity::resolves(irk, address)))
        .map(|p| p.address)
}

// Under the lock. model and batteries come from handle_advert's check of the advert.
fn update(
    pair: &mut Pair,
    data: &[u8],
    model: &'static AirPodsModel,
    batteries: PodBatteries,
    expiry_armed: &mut bool,
    expiry: &ThreadTimer,
) -> bool {
    pair.last_seen = tick_count_ms();
    let arrived = !pair.present;
    if arrived {
        log::info(
            "nearby",
            format!("{} arrived (adverts seen), linkUp={}", mac::format(pair.address), csharp_bool(pair.link_up)),
        );
        pair.present = true;
        // Every other present pair expires earlier, so an armed timer is already due first.
        if !*expiry_armed {
            *expiry_armed = true;
            expiry.change(Some(Duration::from_millis(GONE_MS)));
        }
    }
    let was_open = pair.lid_open;
    pair.lid_open = proximity::is_lid_open(data);
    let bud_in_case = proximity::is_bud_in_case(data);
    if arrived || was_open != pair.lid_open || bud_in_case != pair.bud_in_case {
        log::info(
            "nearby",
            format!(
                "{} lid {}, bud in case={}, linkUp={}",
                mac::format(pair.address),
                if pair.lid_open { "open" } else { "closed" },
                csharp_bool(bud_in_case),
                csharp_bool(pair.link_up)
            ),
        );
    }
    pair.bud_in_case = bud_in_case;
    pair.in_closed_case = !pair.lid_open && proximity::are_both_in_case(data);
    if let Some(offer) = pair.offer.as_mut() {
        if !offer.model.single_battery && !pair.lid_open && offer.state != OfferState::Connecting {
            log::info(
                "nearby",
                format!("offer {} removed: lid closed (was {:?})", mac::format(pair.address), offer.state),
            );
            pair.offer = None;
            return true;
        }
        if pair.link_up || batteries == offer.batteries {
            return false;
        }
        offer.batteries = batteries;
        return true;
    }
    if pair.link_up {
        return false;
    }
    // AirPods Max have no lid or case signal: offered on arrival (after 45 s unseen). Others: lid opening with a bud
    // in the case.
    if if model.single_battery { !arrived } else { !pair.lid_open || was_open || !bud_in_case } {
        return false;
    }
    pair.offer = Some(NearbyOffer {
        address: pair.address,
        name: pair.name.clone(),
        model,
        batteries,
        state: OfferState::Offer,
    });
    log::info("nearby", format!("offer {} created ({})", mac::format(pair.address), model.name));
    true
}

// Under the lock. A link that comes up ends a connect wait; an idle or failed offer disappears (connected to Windows).
fn set_link_up(pair: &mut Pair, up: bool) -> bool {
    if pair.link_up != up {
        log::info(
            "nearby",
            format!(
                "{} link {}, connect waiting={}, offer={}",
                mac::format(pair.address),
                if up { "up" } else { "down" },
                csharp_bool(pair.link.is_some()),
                pair.offer.as_ref().map_or("none".to_string(), |o| format!("{:?}", o.state))
            ),
        );
    }
    pair.link_up = up;
    if !up {
        return false;
    }
    if let Some(link) = &pair.link {
        link.try_set_result();
    }
    if let Some(offer) = pair.offer.as_ref().filter(|o| matches!(o.state, OfferState::Offer | OfferState::Failed)) {
        log::info("nearby", format!("offer {} removed: link up (was {:?})", mac::format(pair.address), offer.state));
        pair.offer = None;
        return true;
    }
    false
}

unsafe extern "system" fn on_radio_notify(
    _notify: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    _data: *const CM_NOTIFY_EVENT_DATA,
    _size: u32,
) -> u32 {
    if action.0 == native::CM_NOTIFY_ACTION_INTERFACE_ARRIVAL {
        // The context Arc lives until dispose, which unregisters (waiting for running callbacks) before releasing it.
        let service = unsafe {
            Arc::increment_strong_count(context as *const NearbyService);
            Arc::from_raw(context as *const NearbyService)
        };
        std::thread::spawn(move || service.restart_scan());
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stopped_watcher_is_restarted_with_a_doubling_capped_delay() {
        let delays: Vec<u64> = (0..8).map(|n| scan_retry_delay(n).as_secs()).collect();
        assert_eq!(delays, [2, 4, 8, 16, 32, 64, 120, 120]);
        assert_eq!(scan_retry_delay(u32::MAX), SCAN_RETRY_MAX);
    }

    #[test]
    fn proximity_log_windows_never_span_a_quiet_gap() {
        let (mut count, mut start) = (0, 0);
        assert_eq!(tally(&mut count, &mut start, 1_000), None);
        assert_eq!(tally(&mut count, &mut start, 5_000), None);
        // Two hours later: the two of the old window are told, and the new window starts now.
        assert_eq!(tally(&mut count, &mut start, 7_201_000), Some(2));
        assert_eq!((count, start), (1, 7_201_000));
        assert_eq!(tally(&mut count, &mut start, 7_201_000 + MISS_LOG_INTERVAL_MS - 1), None);
        assert_eq!(tally(&mut count, &mut start, 7_201_000 + MISS_LOG_INTERVAL_MS), Some(2));
    }
}
