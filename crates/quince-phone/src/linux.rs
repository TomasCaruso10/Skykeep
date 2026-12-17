//! The iPhone's notifications on Linux, through BlueZ: pairing, keeping the link, and moving
//! ANCS's bytes between the iPhone and [`Session`]. Every choice here was proven on a real iPhone
//! (iOS 27.3, an iPhone 13) and BlueZ 5.88 on an Intel AX211, 16 Dec 2026, or taken from what
//! took Tether months to learn (docs/research/2026-12-16/continuity-notifications-teardown.md):
//!
//! - **Pairing is connect-first.** This computer finds the iPhone (discoverable while its
//!   Settings › Bluetooth is open) and makes a plain connection; the iPhone then asks to pair as
//!   the side that starts it, which is what gives the bond the LE half ANCS rides on. A pairing
//!   this computer starts comes out Classic-only, and notifications can never flow over it.
//! - **The iPhone comes back by itself** when it sees this computer ask for its notifications
//!   (the ANCS solicitation advertisement): about 30 s after, on the night it was proven. The
//!   advertisement is put up fresh every few minutes while the iPhone is away, and taken down
//!   while notifications flow.
//! - **An LE scan runs while it is away**, so BlueZ can tell the iPhone's changing private
//!   address is the bonded one; then one LE connection is opened to it, once per outage.
//! - **bluetoothd can wedge** with a connection it thinks is still being made ("In Progress"
//!   for every connect, for good): with the iPhone in sight and no link for minutes, the adapter
//!   is turned off and on again, at most once an hour.
//! - Sharing has to be allowed on the iPhone: until it is, the status says so.

use crate::ancs;
pub use crate::link::{Command, Event, Status};
use crate::session::{Session, Update, WriteError};
use bluer::adv::{Advertisement, AdvertisementHandle, Type};
use bluer::agent::{Agent, AgentHandle, ReqError, RequestConfirmation};
use dbus::arg::{prop_cast, PropMap, RefArg, Variant};
use dbus::message::MatchRule;
use dbus::nonblock::{MsgMatch, Proxy, SyncConnection};
use dbus::{Message, Path};
use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const BLUEZ: &str = "org.bluez";
const ADAPTER: &str = "org.bluez.Adapter1";
const DEVICE: &str = "org.bluez.Device1";
const LE: &str = "org.bluez.Bearer.LE1";
const GATT_SERVICE: &str = "org.bluez.GattService1";
const CHARACTERISTIC: &str = "org.bluez.GattCharacteristic1";
const BATTERY: &str = "org.bluez.Battery1";
const CALL_TIMEOUT: Duration = Duration::from_secs(25);
/// The advertisement's interval: often enough that an iPhone in reach sees it within a second.
const ADVERT_INTERVAL: Duration = Duration::from_millis(152);
/// How long one advertisement stays up before it is put up again, while the iPhone is away.
const ADVERT_FRESH: Duration = Duration::from_secs(170);
/// How often the bonded iPhone is looked for (an RSSI on its own object), while away.
const SIGHTING_EVERY: Duration = Duration::from_secs(5);
/// In sight, and still no link this long after the one connection was asked for: wedged.
const WEDGED_AFTER: Duration = Duration::from_secs(180);
/// The adapter is turned off and on again at most this often.
const RECOVER_EVERY: Duration = Duration::from_secs(3600);

type Objects = HashMap<Path<'static>, HashMap<String, PropMap>>;
type Pending<T> = Option<Pin<Box<dyn Future<Output = T> + Send>>>;

/// Runs until [`Command::Stop`] or the command channel closes. Never fails: a missing adapter, a
/// stopped bluetoothd or no iPhone are statuses, and it waits for them to change.
pub async fn run(
    mut commands: mpsc::UnboundedReceiver<Command>,
    events: mpsc::UnboundedSender<Event>,
) {
    loop {
        match Supervisor::start(events.clone()).await {
            Ok((mut s, signals)) => {
                if s.run(&mut commands, signals).await {
                    return;
                }
            }
            Err(_) => {
                let _ = events.send(Event::Status(Status::NoBluetooth));
            }
        }
        // bluetoothd went away or was never there: look again in a while, or stop when asked.
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(10)) => {}
            c = commands.recv() => if matches!(c, None | Some(Command::Stop)) { return },
        }
    }
}

enum Signal {
    Changed {
        path: String,
        iface: String,
        props: PropMap,
    },
    /// An object appeared or went (a device paired or forgotten, the iPhone's services read).
    Objects,
    Owner(bool),
}

struct Gatt {
    ns: String,
    cp: String,
    ds: String,
    /// Apple Media Service's Entity Update and Remote Command, when the iPhone offers it.
    eu: Option<String>,
    rc: Option<String>,
}

struct Supervisor {
    events: mpsc::UnboundedSender<Event>,
    conn: Arc<SyncConnection>,
    _matches: Vec<MsgMatch>,
    session_bt: bluer::Session,
    adapter: bluer::Adapter,
    /// The paired iPhone's object path.
    target: Option<String>,
    status: Option<Status>,
    linked: bool,
    gatt: Option<Gatt>,
    session: Session,
    /// What the iPhone is playing (Apple Media Service).
    media: crate::ams::NowPlaying,
    advert: Option<AdvertisementHandle>,
    advert_at: Option<Instant>,
    scan: Option<tokio::task::JoinHandle<()>>,
    dialled_at: Option<Instant>,
    seen_at: Option<Instant>,
    sighting_checked_at: Option<Instant>,
    recovered_at: Option<Instant>,
    pairing: Option<(AgentHandle, tokio::task::JoinHandle<()>)>,
    /// This computer's Message Notification Server, offered while running (linux_map.rs): what
    /// lets the iPhone offer its messages here.
    notifications_served: Option<tokio::task::JoinHandle<()>>,
}

/// The iPhone being paired: its code is confirmed here on its own (the person compares it with
/// the iPhone's and taps Pair there). Any other device that asks is refused.
static PAIRING_WITH: Mutex<Option<bluer::Address>> = Mutex::new(None);

impl Supervisor {
    async fn start(
        events: mpsc::UnboundedSender<Event>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Signal>), Box<dyn std::error::Error + Send + Sync>>
    {
        let session_bt = bluer::Session::new().await?;
        let adapter = session_bt.default_adapter().await?;
        let (resource, conn) = dbus_tokio::connection::new_system_sync()?;
        tokio::spawn(async move {
            let _ = resource.await;
        });
        let (tx, rx) = mpsc::unbounded_channel();
        let mut matches = Vec::new();
        let t = tx.clone();
        let rule = MatchRule::new_signal("org.freedesktop.DBus.Properties", "PropertiesChanged")
            .with_sender(BLUEZ)
            .with_namespaced_path("/org/bluez");
        matches.push(conn.add_match(rule).await?.cb(
            move |msg, (iface, props, _): (String, PropMap, Vec<String>)| {
                t.send(Signal::Changed {
                    path: path_of(&msg),
                    iface,
                    props,
                })
                .is_ok()
            },
        ));
        let t = tx.clone();
        let rule = MatchRule::new_signal("org.freedesktop.DBus.ObjectManager", "InterfacesAdded")
            .with_sender(BLUEZ);
        matches.push(conn.add_match(rule).await?.cb(
            move |_, (_, _): (Path<'static>, HashMap<String, PropMap>)| {
                t.send(Signal::Objects).is_ok()
            },
        ));
        let t = tx.clone();
        let rule = MatchRule::new_signal("org.freedesktop.DBus.ObjectManager", "InterfacesRemoved")
            .with_sender(BLUEZ);
        matches.push(
            conn.add_match(rule)
                .await?
                .cb(move |_, (_, _): (Path<'static>, Vec<String>)| t.send(Signal::Objects).is_ok()),
        );
        let t = tx;
        let rule = MatchRule::new_signal("org.freedesktop.DBus", "NameOwnerChanged")
            .with_sender("org.freedesktop.DBus");
        matches.push(conn.add_match(rule).await?.cb(
            move |_, (name, _, new): (String, String, String)| {
                name != BLUEZ || t.send(Signal::Owner(!new.is_empty())).is_ok()
            },
        ));
        let s = Self {
            events,
            conn,
            _matches: matches,
            session_bt,
            adapter,
            target: None,
            status: None,
            linked: false,
            gatt: None,
            session: Session::new(),
            media: crate::ams::NowPlaying::default(),
            advert: None,
            advert_at: None,
            scan: None,
            dialled_at: None,
            seen_at: None,
            sighting_checked_at: None,
            recovered_at: None,
            pairing: None,
            notifications_served: None,
        };
        Ok((s, rx))
    }

    /// True when asked to stop; false when bluetoothd went away and it should start over.
    async fn run(
        &mut self,
        commands: &mut mpsc::UnboundedReceiver<Command>,
        mut signals: mpsc::UnboundedReceiver<Signal>,
    ) -> bool {
        self.find_target().await;
        self.refresh().await;
        // Offered again if it ended (bluetoothd let it go).
        if self
            .notifications_served
            .as_ref()
            .is_none_or(|t| t.is_finished())
        {
            if let Some(mut offered) = crate::linux_map::offer_notifications(&self.session_bt).await
            {
                self.notifications_served = Some(tokio::spawn(async move {
                    while let Some(request) = futures_util::StreamExt::next(&mut offered).await {
                        if let Ok(stream) = request.accept() {
                            tokio::spawn(crate::linux_map::serve_notifications(stream, |_| {}));
                        }
                    }
                }));
            }
        }
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        let mut write: Pending<Result<(), WriteError>> = None;
        let mut setup: Pending<Result<Gatt, String>> = None;
        loop {
            if write.is_none() {
                if let (Some(cp), Some(bytes)) = (
                    self.gatt.as_ref().map(|g| g.cp.clone()),
                    self.session.next_write(Instant::now()),
                ) {
                    write = Some(Box::pin(write_value(self.conn.clone(), cp, bytes)));
                }
            }
            if setup.is_none() && self.linked && self.gatt.is_none() && !self.session.live() {
                if let Some(path) = self.ready_for_setup().await {
                    self.set_status(Status::Connecting);
                    setup = Some(Box::pin(open_ancs(self.conn.clone(), path)));
                }
            }
            tokio::select! {
                c = commands.recv() => match c {
                    None | Some(Command::Stop) => {
                        self.stop();
                        return true;
                    }
                    Some(Command::Act { key, action }) => {
                        if !self.session.act(key, action) {
                            eprintln!("iPhone: {action:?} for a notification it no longer has");
                        }
                    }
                    Some(Command::Pair) => self.pair().await,
                    Some(Command::CancelPair) => self.end_pairing(),
                    Some(Command::Forget) => self.forget().await,
                    Some(Command::PowerOn) => self.power_on().await,
                    Some(Command::Reply { from, said, text, done }) => {
                        let address = self.target.as_deref().and_then(address_of);
                        let (session, adapter) = (self.session_bt.clone(), self.adapter.clone());
                        tokio::spawn(async move {
                            let sent = match address {
                                Some(a) => {
                                    crate::linux_map::reply(&session, &adapter, a, &from, &said, &text).await
                                }
                                None => Err("notPaired".into()),
                            };
                            let _ = done.send(sent);
                        });
                    }
                    Some(Command::Media(remote)) => {
                        if let Some(rc) = self.gatt.as_ref().and_then(|g| g.rc.clone()) {
                            let conn = self.conn.clone();
                            tokio::spawn(async move {
                                let _ = write_value(conn, rc, vec![remote.byte()]).await;
                            });
                        }
                    }
                },
                Some(signal) = signals.recv() => {
                    if let Signal::Owner(false) = signal {
                        self.stop();
                        return false;
                    }
                    self.signal(signal).await;
                }
                result = run_pending(&mut write) => {
                    write = None;
                    self.session.write_done(result, Instant::now());
                    self.publish();
                }
                result = run_pending(&mut setup) => {
                    setup = None;
                    match result {
                        Ok(gatt) => {
                            // The iPhone answers a subscription at once with what it plays now:
                            // asked only once the link is known here, or that answer is dropped
                            // and the track stays unknown until the next one starts.
                            if let Some(eu) = gatt.eu.clone() {
                                tokio::spawn(ask_media(self.conn.clone(), eu));
                            }
                            self.gatt = Some(gatt);
                            self.session.start(Instant::now());
                            self.set_status(Status::NeedsSharing);
                        }
                        // The services aren't there yet (or ANCS is off on the iPhone): asked
                        // again on the next change to the device.
                        Err(_) => self.set_status(Status::NeedsSharing),
                    }
                }
                _ = tick.tick() => self.tick().await,
            }
        }
    }

    fn stop(&mut self) {
        if let Some(served) = self.notifications_served.take() {
            served.abort();
        }
        self.end_pairing();
        self.stop_scan();
        self.advert = None;
        self.session.end();
    }

    fn send(&self, e: Event) {
        let _ = self.events.send(e);
    }

    fn set_status(&mut self, s: Status) {
        if self.status.as_ref() != Some(&s) {
            self.status = Some(s.clone());
            self.send(Event::Status(s));
        }
    }

    /// The session's updates, passed on; the status follows whether it shares.
    fn publish(&mut self) {
        for u in self.session.drain() {
            if let Update::Sharing(on) = u {
                self.set_status(if on {
                    Status::Live
                } else {
                    Status::NeedsSharing
                });
            }
            self.send(Event::Update(u));
        }
    }

    /// The paired iPhone: a bonded phone from Apple, or one offering ANCS.
    async fn find_target(&mut self) {
        let Ok(objects) = objects(&self.conn).await else {
            return;
        };
        let adapter = format!("/org/bluez/{}/", self.adapter.name());
        let mut found = None;
        for (path, ifaces) in &objects {
            let Some(d) = ifaces.get(DEVICE) else {
                continue;
            };
            if !path.starts_with(&adapter) || !get::<bool>(d, "Paired").unwrap_or(false) {
                continue;
            }
            let apple =
                get::<String>(d, "Modalias").is_some_and(|m| m.starts_with("bluetooth:v004C"));
            let phone = get::<String>(d, "Icon").as_deref() == Some("phone");
            let ancs = get::<Vec<String>>(d, "UUIDs").is_some_and(|u| {
                u.iter()
                    .any(|x| x.eq_ignore_ascii_case("7905f431-b5ce-4e99-a40f-4b1e122d00d0"))
            });
            if (apple && phone) || ancs {
                if let Some(name) = get::<String>(d, "Alias") {
                    self.send(Event::Named(name));
                }
                found = Some(path.to_string());
                break;
            }
        }
        self.target = found;
    }

    /// The link as BlueZ has it now, and the status and the work it calls for.
    async fn refresh(&mut self) {
        let powered = get::<bool>(
            &props(&self.conn, &adapter_path(&self.adapter), ADAPTER)
                .await
                .unwrap_or_default(),
            "Powered",
        )
        .unwrap_or(false);
        if !powered {
            self.link_down();
            self.set_status(Status::NoBluetooth);
            return;
        }
        let Some(path) = self.target.clone() else {
            self.link_down();
            if self.pairing.is_none() {
                self.set_status(Status::NotPaired);
            }
            return;
        };
        let le = props(&self.conn, &path, LE).await.unwrap_or_default();
        let device = props(&self.conn, &path, DEVICE).await.unwrap_or_default();
        // The LE bearer is what ANCS rides on; without bluetoothd's bearer API, the device's own
        // Connected stands in (older BlueZ).
        let up = get::<bool>(&le, "Connected")
            .or_else(|| get::<bool>(&device, "Connected"))
            .unwrap_or(false);
        if up && !self.linked {
            self.linked = true;
            self.dialled_at = None;
            self.stop_scan();
            self.set_status(Status::Connecting);
        } else if !up && self.linked {
            self.link_down();
        }
        if !self.linked {
            self.set_status(Status::Away);
        }
    }

    fn link_down(&mut self) {
        self.linked = false;
        self.gatt = None;
        if self.media != crate::ams::NowPlaying::default() {
            self.media = crate::ams::NowPlaying::default();
            self.send(Event::Media(self.media.clone()));
        }
        if self.session.live() {
            self.session.end();
        }
    }

    /// Linked with its services read: the iPhone's path, to subscribe.
    async fn ready_for_setup(&self) -> Option<String> {
        let path = self.target.clone()?;
        let device = props(&self.conn, &path, DEVICE).await.ok()?;
        get::<bool>(&device, "ServicesResolved")
            .unwrap_or(false)
            .then_some(path)
    }

    async fn signal(&mut self, signal: Signal) {
        match signal {
            Signal::Changed { path, iface, props } => {
                if iface == CHARACTERISTIC {
                    if let (Some(g), Some(value)) =
                        (self.gatt.as_ref(), get::<Vec<u8>>(&props, "Value"))
                    {
                        let now = Instant::now();
                        if path == g.ns {
                            self.session.on_event(&value, now);
                        } else if path == g.ds {
                            self.session.on_data(&value, now);
                        } else if Some(&path) == g.eu.as_ref() {
                            if self.media.update(&value, now).0 {
                                self.send(Event::Media(self.media.clone()));
                            }
                        } else if Some(&path) == g.rc.as_ref() && self.media.commands(&value) {
                            self.send(Event::Media(self.media.clone()));
                        }
                        self.publish();
                    }
                    return;
                }
                if iface == BATTERY && Some(&path) == self.target.as_ref() {
                    if let Some(level) = get::<u8>(&props, "Percentage") {
                        self.send(Event::Battery(level));
                    }
                }
                if iface == DEVICE
                    && get::<bool>(&props, "Paired") == Some(true)
                    && self.pairing.is_some()
                {
                    self.paired(&path).await;
                }
                if matches!(iface.as_str(), DEVICE | LE | ADAPTER) {
                    self.refresh().await;
                }
            }
            Signal::Objects => {
                let had = self.target.clone();
                self.find_target().await;
                if had != self.target {
                    self.link_down();
                }
                self.refresh().await;
            }
            Signal::Owner(_) => {}
        }
    }

    async fn tick(&mut self) {
        let now = Instant::now();
        self.session.tick(now);
        self.publish();
        let away = self.target.is_some() && !self.linked;
        // The advertisement: up while notifications don't flow, fresh every few minutes while
        // the iPhone is away; down while they flow.
        let wanted = self.pairing.is_some() || (self.target.is_some() && !self.session.sharing());
        if !wanted {
            self.advert = None;
        } else if self.advert.is_none()
            || (away && self.advert_at.is_some_and(|at| now - at > ADVERT_FRESH))
        {
            self.advert = None;
            let discoverable = self.pairing.is_some();
            if let Ok(handle) = self
                .adapter
                .advertise(advertisement(self.adapter.name(), discoverable))
                .await
            {
                self.advert = Some(handle);
                self.advert_at = Some(now);
            }
        }
        if !away {
            return;
        }
        if self.scan.is_none() {
            self.scan = Some(keep_scanning(self.adapter.clone()));
        }
        // Seen under its own address: one LE connection to it per outage. Wedged (in sight, no
        // link, minutes on): the adapter turned off and on again.
        if self
            .sighting_checked_at
            .is_some_and(|at| now - at < SIGHTING_EVERY)
        {
            return;
        }
        self.sighting_checked_at = Some(now);
        let Some(path) = self.target.clone() else {
            return;
        };
        let seen = props(&self.conn, &path, DEVICE)
            .await
            .ok()
            .and_then(|p| get::<i16>(&p, "RSSI"))
            .is_some();
        if !seen {
            self.seen_at = None;
            return;
        }
        self.seen_at.get_or_insert(now);
        match self.dialled_at {
            None => {
                self.dialled_at = Some(now);
                let conn = self.conn.clone();
                tokio::spawn(async move {
                    if let Ok(p) = proxy(&conn, &path) {
                        let _: Result<(), _> = p.method_call(LE, "Connect", ()).await;
                    }
                });
            }
            Some(at)
                if now - at > WEDGED_AFTER
                    && self.recovered_at.is_none_or(|r| now - r > RECOVER_EVERY) =>
            {
                self.recovered_at = Some(now);
                self.dialled_at = None;
                self.set_status(Status::Recovering);
                self.advert = None;
                self.stop_scan();
                let _ = self.adapter.set_powered(false).await;
                tokio::time::sleep(Duration::from_secs(2)).await;
                let _ = self.adapter.set_powered(true).await;
            }
            Some(_) => {}
        }
    }

    fn stop_scan(&mut self) {
        if let Some(scan) = self.scan.take() {
            scan.abort();
        }
    }

    /// Find an iPhone with its Settings › Bluetooth open, and connect to it: it then asks to pair.
    async fn pair(&mut self) {
        if self.pairing.is_some() {
            return;
        }
        let events = self.events.clone();
        let agent = Agent {
            request_default: true,
            request_confirmation: Some(Box::new(move |req: RequestConfirmation| {
                let events = events.clone();
                Box::pin(async move {
                    let ours = PAIRING_WITH.lock().ok().and_then(|w| *w) == Some(req.device);
                    if !ours {
                        return Err(ReqError::Rejected);
                    }
                    let _ = events.send(Event::PairingCode(format!("{:06}", req.passkey)));
                    Ok(())
                })
            })),
            ..Default::default()
        };
        let Ok(handle) = self.session_bt.register_agent(agent).await else {
            return;
        };
        let finder = tokio::spawn(connect_first(self.adapter.clone()));
        self.pairing = Some((handle, finder));
        self.set_status(Status::Pairing);
    }

    fn end_pairing(&mut self) {
        if let Some((_, finder)) = self.pairing.take() {
            finder.abort();
        }
        if let Ok(mut w) = PAIRING_WITH.lock() {
            *w = None;
        }
    }

    /// The adapter powered, as the desktop's Bluetooth switch does; a soft block (the desktop's
    /// own off switch, or airplane mode) lifted first, as that switch lifts it. A hardware switch
    /// can't be, and stays off.
    async fn power_on(&mut self) {
        if self.adapter.set_powered(true).await.is_err() {
            unblock_bluetooth();
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = self.adapter.set_powered(true).await;
        }
        self.refresh().await;
    }

    /// The iPhone's pairing removed from this computer: its link closed, and BlueZ told to
    /// forget it (keys and all), so pairing again starts afresh.
    async fn forget(&mut self) {
        self.end_pairing();
        self.link_down();
        if let Some(path) = self.target.take() {
            if let (Ok(adapter), Ok(device)) = (
                proxy(&self.conn, &adapter_path(&self.adapter)),
                Path::new(path),
            ) {
                let _: Result<(), _> = adapter
                    .method_call(ADAPTER, "RemoveDevice", (device,))
                    .await;
            }
        }
        self.set_status(Status::NotPaired);
    }

    /// Paired: trusted, LE preferred (as Tether learnt), and watched from now on.
    async fn paired(&mut self, path: &str) {
        self.end_pairing();
        if let Ok(p) = proxy(&self.conn, path) {
            let _: Result<(), _> = p
                .method_call(
                    "org.freedesktop.DBus.Properties",
                    "Set",
                    (DEVICE, "Trusted", Variant(true)),
                )
                .await;
            let _: Result<(), _> = p
                .method_call(
                    "org.freedesktop.DBus.Properties",
                    "Set",
                    (DEVICE, "PreferredBearer", Variant("le".to_string())),
                )
                .await;
        }
        self.find_target().await;
    }
}

/// The advertisement an accessory sends to ask an iPhone for its notifications: the ANCS
/// solicitation (with the inert ids ancs4linux, BlueFerry and Tether all carry, 31 bytes so any
/// iPhone hears it), connectable, the name in the scan response.
fn advertisement(name: &str, discoverable: bool) -> Advertisement {
    let mut a = Advertisement {
        advertisement_type: Type::Peripheral,
        solicit_uuids: BTreeSet::from([uuid::Uuid::from_u128(ancs::SERVICE)]),
        local_name: Some(name.to_string()),
        discoverable: Some(discoverable),
        min_interval: Some(ADVERT_INTERVAL),
        max_interval: Some(ADVERT_INTERVAL),
        ..Default::default()
    };
    a.manufacturer_data.insert(0xffff, vec![0]);
    a.service_data
        .insert(uuid::Uuid::from_u128(ancs::sig(0x9999)), vec![0]);
    a
}

/// An LE scan while the iPhone is away, so BlueZ matches its private address to the bond.
fn keep_scanning(adapter: bluer::Adapter) -> tokio::task::JoinHandle<()> {
    use futures_util::StreamExt;
    tokio::spawn(async move {
        let filter = bluer::DiscoveryFilter {
            transport: bluer::DiscoveryTransport::Le,
            duplicate_data: false,
            ..Default::default()
        };
        let _ = adapter.set_discovery_filter(filter).await;
        if let Ok(events) = adapter.discover_devices().await {
            tokio::pin!(events);
            while events.next().await.is_some() {}
        }
    })
}

/// Connect-first: the first unpaired iPhone found is connected to, twice at most (its first
/// refusal is sometimes passing), and it then asks to pair.
async fn connect_first(adapter: bluer::Adapter) {
    use futures_util::StreamExt;
    let Ok(events) = adapter.discover_devices().await else {
        return;
    };
    tokio::pin!(events);
    let mut tried = std::collections::HashSet::new();
    while let Some(event) = events.next().await {
        let bluer::AdapterEvent::DeviceAdded(address) = event else {
            continue;
        };
        let Ok(device) = adapter.device(address) else {
            continue;
        };
        let name = device.name().await.ok().flatten().unwrap_or_default();
        let apple_phone = device.icon().await.ok().flatten().as_deref() == Some("phone")
            || name.to_lowercase().contains("iphone");
        if !apple_phone || device.is_paired().await.unwrap_or(false) || !tried.insert(address) {
            continue;
        }
        if let Ok(mut w) = PAIRING_WITH.lock() {
            *w = Some(address);
        }
        for _ in 0..2 {
            if device.connect().await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }
}

/// Subscribed to the iPhone's notifications: Data Source first, so no answer is missed, then
/// Notification Source. Its services can still be arriving: tried three times.
async fn open_ancs(conn: Arc<SyncConnection>, device: String) -> Result<Gatt, String> {
    let objects = objects(&conn).await.map_err(|e| e.to_string())?;
    let prefix = format!("{device}/");
    let mut ancs_service = None;
    let mut ams_service: Option<String> = None;
    let mut ams_chars: HashMap<u128, String> = HashMap::new();
    let mut chars: HashMap<u128, String> = HashMap::new();
    let mut paths: Vec<_> = objects
        .iter()
        .filter(|(p, _)| p.starts_with(&prefix))
        .collect();
    paths.sort_by(|a, b| a.0.cmp(b.0));
    for (path, ifaces) in &paths {
        let uuid = |iface: &str| {
            ifaces
                .get(iface)
                .and_then(|p| get::<String>(p, "UUID"))
                .and_then(|u| uuid::Uuid::parse_str(&u).ok())
                .map(|u| u.as_u128())
        };
        match uuid(GATT_SERVICE) {
            Some(u) if u == ancs::SERVICE => ancs_service = Some(path.to_string()),
            Some(u) if u == crate::ams::SERVICE => ams_service = Some(path.to_string()),
            _ => {}
        }
        if let Some(u) = uuid(CHARACTERISTIC) {
            let within = |s: &Option<String>| {
                s.as_ref()
                    .is_some_and(|s| path.starts_with(&format!("{s}/")))
            };
            if within(&ancs_service) {
                chars.entry(u).or_insert_with(|| path.to_string());
            } else if within(&ams_service) {
                ams_chars.entry(u).or_insert_with(|| path.to_string());
            }
        }
    }
    let (Some(ns), Some(cp), Some(ds)) = (
        chars.get(&ancs::NOTIFICATION_SOURCE).cloned(),
        chars.get(&ancs::CONTROL_POINT).cloned(),
        chars.get(&ancs::DATA_SOURCE).cloned(),
    ) else {
        return Err("the iPhone offers no notifications to this computer".into());
    };
    for path in [&ds, &ns] {
        let mut tries = 0;
        loop {
            tries += 1;
            let done: Result<(), dbus::Error> = match proxy(&conn, path) {
                Ok(p) => p.method_call(CHARACTERISTIC, "StartNotify", ()).await,
                Err(e) => Err(e),
            };
            match done {
                Ok(()) => break,
                Err(_) if tries < 3 => tokio::time::sleep(Duration::from_secs(2)).await,
                Err(e) => return Err(e.to_string()),
            }
        }
    }
    // What is playing, from the same link: its two characteristics subscribed here; what is
    // shown is asked for once this link is the supervisor's (`ask_media`). Notifications work
    // without it, so a refusal here leaves it out.
    let eu = ams_chars.get(&crate::ams::ENTITY_UPDATE).cloned();
    let rc = ams_chars.get(&crate::ams::REMOTE_COMMAND).cloned();
    let (mut eu_ok, mut rc_ok) = (None, None);
    if let (Some(eu), Some(rc)) = (eu, rc) {
        let mut subscribed = true;
        for path in [&eu, &rc] {
            let done: Result<(), dbus::Error> = match proxy(&conn, path) {
                Ok(p) => p.method_call(CHARACTERISTIC, "StartNotify", ()).await,
                Err(e) => Err(e),
            };
            subscribed &= done.is_ok();
        }
        if subscribed {
            (eu_ok, rc_ok) = (Some(eu), Some(rc));
        }
    }
    Ok(Gatt {
        ns,
        cp,
        ds,
        eu: eu_ok,
        rc: rc_ok,
    })
}

/// Everything the iPhone's player shows, asked for: its answers arrive as Entity Update
/// notifications, now and at every change.
async fn ask_media(conn: Arc<SyncConnection>, eu: String) {
    for ask in crate::ams::subscriptions() {
        let _ = write_value(conn.clone(), eu.clone(), ask).await;
    }
}

/// A Control Point write, with response, as ANCS requires.
async fn write_value(
    conn: Arc<SyncConnection>,
    path: String,
    value: Vec<u8>,
) -> Result<(), WriteError> {
    let mut options = PropMap::new();
    options.insert(
        "type".into(),
        Variant(Box::new("request".to_string()) as Box<dyn RefArg>),
    );
    let done: Result<(), dbus::Error> = match proxy(&conn, &path) {
        Ok(p) => {
            p.method_call(CHARACTERISTIC, "WriteValue", (value, options))
                .await
        }
        Err(e) => Err(e),
    };
    done.map_err(|e| {
        let text = format!(
            "{}: {}",
            e.name()
                .unwrap_or("error")
                .trim_start_matches("org.bluez.Error."),
            e.message().unwrap_or_default()
        );
        // BlueZ words an ATT error from the iPhone as "Operation failed with ATT error: 0xa2".
        let att = text
            .split_once("ATT error: 0x")
            .and_then(|(_, hex)| u8::from_str_radix(hex.get(..2)?, 16).ok());
        WriteError { att, text }
    })
}

async fn run_pending<T>(slot: &mut Pending<T>) -> T {
    match slot {
        Some(f) => f.as_mut().await,
        None => std::future::pending().await,
    }
}

/// Bluetooth's soft block lifted for every adapter (`rfkill unblock bluetooth`): one event
/// written to /dev/rfkill, which the session's user may write (logind grants it).
fn unblock_bluetooth() {
    use std::io::Write as _;
    // struct rfkill_event: idx (u32), type (2 = Bluetooth), op (3 = change all), soft, hard.
    let event = [0u8, 0, 0, 0, 2, 3, 0, 0];
    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open("/dev/rfkill") {
        let _ = f.write_all(&event);
    }
}

/// A device's address, from its object path (`…/dev_84_B1_E4_54_72_0E`).
fn address_of(path: &str) -> Option<bluer::Address> {
    path.rsplit('/')
        .next()?
        .strip_prefix("dev_")?
        .replace('_', ":")
        .parse()
        .ok()
}

fn adapter_path(adapter: &bluer::Adapter) -> String {
    format!("/org/bluez/{}", adapter.name())
}

fn path_of(msg: &Message) -> String {
    msg.path().map(|p| p.to_string()).unwrap_or_default()
}

fn proxy(
    conn: &Arc<SyncConnection>,
    path: &str,
) -> Result<Proxy<'static, Arc<SyncConnection>>, dbus::Error> {
    let path = Path::new(path.to_string()).map_err(|e| dbus::Error::new_failed(&e))?;
    Ok(Proxy::new(BLUEZ, path, CALL_TIMEOUT, conn.clone()))
}

async fn objects(conn: &Arc<SyncConnection>) -> Result<Objects, dbus::Error> {
    let (objects,): (Objects,) = proxy(conn, "/")?
        .method_call(
            "org.freedesktop.DBus.ObjectManager",
            "GetManagedObjects",
            (),
        )
        .await?;
    Ok(objects)
}

async fn props(
    conn: &Arc<SyncConnection>,
    path: &str,
    iface: &str,
) -> Result<PropMap, dbus::Error> {
    let (props,): (PropMap,) = proxy(conn, path)?
        .method_call("org.freedesktop.DBus.Properties", "GetAll", (iface,))
        .await?;
    Ok(props)
}

fn get<T: Clone + 'static>(props: &PropMap, key: &str) -> Option<T> {
    prop_cast::<T>(props, key).cloned()
}
