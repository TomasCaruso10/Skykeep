//! The iPhone's notifications on Windows, through WinRT. Windows cannot send ANCS's solicitation
//! the way an accessory does (the advertisement publisher reserves that type), so this takes the
//! route the Windows projects that work all take (docs/research/2026-12-16/
//! continuity-notifications-teardown.md): the iPhone is paired once in Settings › Bluetooth &
//! devices, then this computer finds it, keeps a GATT session that maintains its connection —
//! Windows itself then brings the link back whenever the iPhone is in reach — and subscribes.
//!
//! Every GATT lookup is uncached: Windows keeps a device's service list, and one cached before
//! the bond was complete hides ANCS until the iPhone is forgotten and paired again.
//!
//! WinRT's futures are not `Send`: this runs on a thread of its own with a current-thread runtime
//! (the app starts it so), and nothing in it is spawned.

use crate::ancs;
use crate::link::{Command, Event, Status};
use crate::session::{Session, Update, WriteError};
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use windows::core::{Ref, GUID, HSTRING};
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue,
    GattCommunicationStatus, GattDeviceService, GattSession, GattValueChangedEventArgs,
    GattWriteOption,
};
use windows::Devices::Bluetooth::{
    BluetoothCacheMode, BluetoothConnectionStatus, BluetoothLEDevice,
};
use windows::Devices::Enumeration::DeviceInformation;
use windows::Foundation::{TypedEventHandler, Uri};
use windows::Storage::Streams::{DataReader, DataWriter, IBuffer};

type Pending<T> = Option<Pin<Box<dyn Future<Output = T>>>>;

/// How long opening the notification session may take before it is tried again.
const SETUP_WAIT: Duration = Duration::from_secs(60);
/// After a failed setup, how long until the next try (the iPhone's services can still be arriving).
const SETUP_RETRY: Duration = Duration::from_secs(15);
/// How often paired devices are looked through for the iPhone: often while the person is pairing
/// it in Settings, rarely otherwise.
const FIND_WHILE_PAIRING: Duration = Duration::from_secs(3);
const FIND_EVERY: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Notification,
    Data,
    /// Apple Media Service: what the player shows, and the commands it takes now.
    MediaEntity,
    MediaRemote,
}

enum Signal {
    Value(Source, Vec<u8>),
    Connected(bool),
}

struct Gatt {
    ns: GattCharacteristic,
    cp: GattCharacteristic,
    ds: GattCharacteristic,
    /// Apple Media Service's Remote Command, when the iPhone offers it (play, pause, next…).
    rc: Option<GattCharacteristic>,
    tokens: Vec<(GattCharacteristic, i64)>,
}

impl Gatt {
    fn release(&self) {
        for (c, token) in &self.tokens {
            let _ = c.RemoveValueChanged(*token);
        }
    }
}

struct Supervisor {
    events: mpsc::UnboundedSender<Event>,
    signals: mpsc::UnboundedSender<Signal>,
    status: Option<Status>,
    device: Option<BluetoothLEDevice>,
    connection_token: Option<i64>,
    gatt_session: Option<GattSession>,
    gatt: Option<Gatt>,
    connected: bool,
    session: Session,
    /// What the iPhone is playing (Apple Media Service).
    media: crate::ams::NowPlaying,
    pairing: bool,
    find_at: Instant,
    setup_at: Instant,
}

/// Runs until [`Command::Stop`] or the command channel closes. Never fails: no adapter, no
/// paired iPhone or a refusal are statuses, and it waits for them to change.
pub async fn run(
    mut commands: mpsc::UnboundedReceiver<Command>,
    events: mpsc::UnboundedSender<Event>,
) {
    let (tx, mut signals) = mpsc::unbounded_channel();
    let now = Instant::now();
    let mut s = Supervisor {
        events,
        signals: tx,
        status: None,
        device: None,
        connection_token: None,
        gatt_session: None,
        gatt: None,
        connected: false,
        session: Session::new(),
        media: crate::ams::NowPlaying::default(),
        pairing: false,
        find_at: now,
        setup_at: now,
    };
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut write: Pending<Result<(), WriteError>> = None;
    // Play, pause, next… for the iPhone's player, one at a time, in the order pressed.
    let mut remotes: std::collections::VecDeque<crate::ams::Remote> = Default::default();
    let mut remote: Pending<Result<(), WriteError>> = None;
    let mut setup: Pending<Result<(Gatt, Option<GattCharacteristic>), String>> = None;
    loop {
        if write.is_none() {
            if let (Some(cp), Some(bytes)) = (
                s.gatt.as_ref().map(|g| g.cp.clone()),
                s.session.next_write(Instant::now()),
            ) {
                write = Some(Box::pin(write_value(cp, bytes)));
            }
        }
        if remote.is_none() {
            if let Some(rc) = s.gatt.as_ref().and_then(|g| g.rc.clone()) {
                if let Some(r) = remotes.pop_front() {
                    remote = Some(Box::pin(write_value(rc, vec![r.byte()])));
                }
            } else {
                remotes.clear();
            }
        }
        if setup.is_none() && s.connected && s.gatt.is_none() && Instant::now() >= s.setup_at {
            if let Some(device) = s.device.clone() {
                s.set_status(Status::Connecting);
                let opening = open_ancs(device, s.signals.clone());
                setup = Some(Box::pin(async move {
                    tokio::time::timeout(SETUP_WAIT, opening)
                        .await
                        .unwrap_or_else(|_| Err("no answer".into()))
                }));
            }
        }
        tokio::select! {
            c = commands.recv() => match c {
                None | Some(Command::Stop) => {
                    s.detach();
                    return;
                }
                Some(Command::Act { key, action }) => {
                    if !s.session.act(key, action) {
                        eprintln!("iPhone: {action:?} for a notification it no longer has");
                    }
                }
                Some(Command::Pair) => s.pair(),
                Some(Command::Media(r)) => remotes.push_back(r),
                Some(Command::CancelPair) => {
                    s.pairing = false;
                    if s.device.is_none() {
                        s.set_status(Status::NotPaired);
                    }
                }
            },
            Some(signal) = signals.recv() => s.signal(signal),
            result = run_pending(&mut write) => {
                write = None;
                s.session.write_done(result, Instant::now());
                s.publish();
            }
            _ = run_pending(&mut remote) => remote = None,
            result = run_pending(&mut setup) => {
                setup = None;
                match result {
                    Ok((gatt, battery)) => {
                        s.gatt = Some(gatt);
                        s.session.start(Instant::now());
                        s.set_status(Status::NeedsSharing);
                        if let Some(level) = match battery {
                            Some(c) => read_u8(&c).await,
                            None => None,
                        } {
                            s.send(Event::Battery(level));
                        }
                    }
                    Err(_) => {
                        s.setup_at = Instant::now() + SETUP_RETRY;
                        s.set_status(Status::NeedsSharing);
                    }
                }
            }
            _ = tick.tick() => s.tick().await,
        }
    }
}

impl Supervisor {
    fn send(&self, e: Event) {
        let _ = self.events.send(e);
    }

    fn set_status(&mut self, status: Status) {
        if self.status.as_ref() != Some(&status) {
            self.status = Some(status.clone());
            self.send(Event::Status(status));
        }
    }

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

    /// Pairing happens in Windows' own Settings, where Windows asks for the code: opened there,
    /// and looked for often until the iPhone appears among the paired devices.
    fn pair(&mut self) {
        self.pairing = true;
        self.find_at = Instant::now();
        self.set_status(Status::Pairing);
        if let Ok(uri) = Uri::CreateUri(&HSTRING::from("ms-settings:bluetooth")) {
            let _ = windows::System::Launcher::LaunchUriAsync(&uri);
        }
    }

    async fn tick(&mut self) {
        let now = Instant::now();
        self.session.tick(now);
        self.publish();
        if self.device.is_some() || now < self.find_at {
            return;
        }
        self.find_at = now
            + if self.pairing {
                FIND_WHILE_PAIRING
            } else {
                FIND_EVERY
            };
        match paired_iphone().await {
            Some(device) => {
                self.pairing = false;
                self.attach(device).await;
            }
            None if self.pairing => self.set_status(Status::Pairing),
            None => self.set_status(Status::NotPaired),
        }
    }

    /// The paired iPhone watched: its link coming and going heard, and a GATT session that
    /// keeps the connection, so Windows brings it back whenever the iPhone is in reach.
    async fn attach(&mut self, device: BluetoothLEDevice) {
        if let Ok(name) = device.Name() {
            self.send(Event::Named(name.to_string()));
        }
        let tx = self.signals.clone();
        let handler = TypedEventHandler::new(
            move |d: Ref<BluetoothLEDevice>, _: Ref<windows::core::IInspectable>| {
                let up = d.ok()?.ConnectionStatus()? == BluetoothConnectionStatus::Connected;
                let _ = tx.send(Signal::Connected(up));
                Ok(())
            },
        );
        self.connection_token = device.ConnectionStatusChanged(&handler).ok();
        if let Ok(id) = device.BluetoothDeviceId() {
            if let Ok(op) = GattSession::FromDeviceIdAsync(&id) {
                if let Ok(session) = op.await {
                    let _ = session.SetMaintainConnection(true);
                    self.gatt_session = Some(session);
                }
            }
        }
        self.connected =
            device.ConnectionStatus().ok() == Some(BluetoothConnectionStatus::Connected);
        self.device = Some(device);
        self.set_status(if self.connected {
            Status::Connecting
        } else {
            Status::Away
        });
    }

    fn detach(&mut self) {
        if let Some(g) = self.gatt.take() {
            g.release();
        }
        if let Some(s) = self.gatt_session.take() {
            let _ = s.SetMaintainConnection(false);
            let _ = s.Close();
        }
        if let (Some(d), Some(t)) = (self.device.take(), self.connection_token.take()) {
            let _ = d.RemoveConnectionStatusChanged(t);
        }
        self.session.end();
        self.media_gone();
    }

    /// Nothing is known to be playing once the link is gone.
    fn media_gone(&mut self) {
        if self.media != crate::ams::NowPlaying::default() {
            self.media = crate::ams::NowPlaying::default();
            self.send(Event::Media(self.media.clone()));
        }
    }

    fn signal(&mut self, signal: Signal) {
        match signal {
            Signal::Value(source, bytes) => {
                let now = Instant::now();
                match source {
                    Source::Notification => self.session.on_event(&bytes, now),
                    Source::Data => self.session.on_data(&bytes, now),
                    Source::MediaEntity => {
                        if self.media.update(&bytes, now).0 {
                            self.send(Event::Media(self.media.clone()));
                        }
                    }
                    Source::MediaRemote => {
                        if self.media.commands(&bytes) {
                            self.send(Event::Media(self.media.clone()));
                        }
                    }
                }
                self.publish();
            }
            Signal::Connected(true) => {
                self.connected = true;
                self.setup_at = Instant::now();
                self.set_status(Status::Connecting);
            }
            Signal::Connected(false) => {
                self.connected = false;
                if let Some(g) = self.gatt.take() {
                    g.release();
                }
                self.session.end();
                self.media_gone();
                self.set_status(Status::Away);
            }
        }
    }
}

/// The paired iPhone with an LE side: Windows lists an LE pairing apart from a Classic one, and
/// ANCS needs the LE side. The one offering ANCS (asked uncached), or named iPhone.
async fn paired_iphone() -> Option<BluetoothLEDevice> {
    let selector = BluetoothLEDevice::GetDeviceSelectorFromPairingState(true).ok()?;
    let infos = DeviceInformation::FindAllAsyncAqsFilter(&selector)
        .ok()?
        .await
        .ok()?;
    let mut named = None;
    for info in infos {
        let Ok(id) = info.Id() else { continue };
        let Ok(op) = BluetoothLEDevice::FromIdAsync(&id) else {
            continue;
        };
        let Ok(device) = op.await else { continue };
        let offers_ancs = match device.GetGattServicesForUuidWithCacheModeAsync(
            GUID::from_u128(ancs::SERVICE),
            BluetoothCacheMode::Cached,
        ) {
            Ok(op) => op
                .await
                .ok()
                .and_then(|r| r.Services().ok())
                .is_some_and(|s| s.Size().unwrap_or(0) > 0),
            Err(_) => false,
        };
        if offers_ancs {
            return Some(device);
        }
        let is_iphone = info
            .Name()
            .map(|n| n.to_string().to_lowercase().contains("iphone"))
            .unwrap_or(false);
        if is_iphone && named.is_none() {
            named = Some(device);
        }
    }
    named
}

/// Subscribed to the iPhone's notifications: Data Source first, so no answer is missed, then
/// Notification Source. Answers the battery's characteristic too, when the iPhone offers it.
async fn open_ancs(
    device: BluetoothLEDevice,
    tx: mpsc::UnboundedSender<Signal>,
) -> Result<(Gatt, Option<GattCharacteristic>), String> {
    let result = device
        .GetGattServicesForUuidWithCacheModeAsync(
            GUID::from_u128(ancs::SERVICE),
            BluetoothCacheMode::Uncached,
        )
        .map_err(|e| e.message())?
        .await
        .map_err(|e| e.message())?;
    if result.Status().map_err(|e| e.message())? != GattCommunicationStatus::Success {
        return Err("the iPhone didn't answer".into());
    }
    let service = result
        .Services()
        .map_err(|e| e.message())?
        .into_iter()
        .next()
        .ok_or("the iPhone offers no notifications to this computer")?;
    let ns = characteristic(&service, ancs::NOTIFICATION_SOURCE).await?;
    let cp = characteristic(&service, ancs::CONTROL_POINT).await?;
    let ds = characteristic(&service, ancs::DATA_SOURCE).await?;
    let mut tokens = Vec::new();
    for (c, source) in [(&ds, Source::Data), (&ns, Source::Notification)] {
        let tx = tx.clone();
        let handler = TypedEventHandler::new(
            move |_: Ref<GattCharacteristic>, args: Ref<GattValueChangedEventArgs>| {
                let value = bytes(&args.ok()?.CharacteristicValue()?)?;
                let _ = tx.send(Signal::Value(source, value));
                Ok(())
            },
        );
        let token = c.ValueChanged(&handler).map_err(|e| e.message())?;
        tokens.push((c.clone(), token));
    }
    let mut gatt = Gatt {
        ns,
        cp,
        ds,
        rc: None,
        tokens,
    };
    for c in [&gatt.ds, &gatt.ns] {
        let written = match c.WriteClientCharacteristicConfigurationDescriptorWithResultAsync(
            GattClientCharacteristicConfigurationDescriptorValue::Notify,
        ) {
            Ok(op) => op.await.ok().and_then(|r| r.Status().ok()),
            Err(_) => None,
        };
        if written != Some(GattCommunicationStatus::Success) {
            gatt.release();
            return Err("the iPhone refused the subscription".into());
        }
    }
    // What is playing, from the same link: notifications work without it, so a refusal here
    // leaves it out.
    if let Some((eu, rc)) = media_service(&device).await {
        let mut subscribed = true;
        for (c, source) in [(&eu, Source::MediaEntity), (&rc, Source::MediaRemote)] {
            let tx = tx.clone();
            let handler = TypedEventHandler::new(
                move |_: Ref<GattCharacteristic>, args: Ref<GattValueChangedEventArgs>| {
                    let value = bytes(&args.ok()?.CharacteristicValue()?)?;
                    let _ = tx.send(Signal::Value(source, value));
                    Ok(())
                },
            );
            match c.ValueChanged(&handler) {
                Ok(token) => gatt.tokens.push((c.clone(), token)),
                Err(_) => subscribed = false,
            }
            let written = match c.WriteClientCharacteristicConfigurationDescriptorWithResultAsync(
                GattClientCharacteristicConfigurationDescriptorValue::Notify,
            ) {
                Ok(op) => op.await.ok().and_then(|r| r.Status().ok()),
                Err(_) => None,
            };
            subscribed &= written == Some(GattCommunicationStatus::Success);
        }
        if subscribed {
            // Everything the player shows, asked for: the answers arrive as Entity Update
            // notifications, now and at every change.
            for ask in crate::ams::subscriptions() {
                let _ = write_value(eu.clone(), ask).await;
            }
            gatt.rc = Some(rc);
        }
    }
    let battery = match device.GetGattServicesForUuidWithCacheModeAsync(
        GUID::from_u128(ancs::BATTERY_SERVICE),
        BluetoothCacheMode::Uncached,
    ) {
        Ok(op) => match op
            .await
            .ok()
            .and_then(|r| r.Services().ok())
            .and_then(|s| s.into_iter().next())
        {
            Some(service) => characteristic(&service, ancs::BATTERY_LEVEL).await.ok(),
            None => None,
        },
        Err(_) => None,
    };
    Ok((gatt, battery))
}

/// Apple Media Service's Entity Update and Remote Command, when the iPhone offers them.
async fn media_service(
    device: &BluetoothLEDevice,
) -> Option<(GattCharacteristic, GattCharacteristic)> {
    let service = device
        .GetGattServicesForUuidWithCacheModeAsync(
            GUID::from_u128(crate::ams::SERVICE),
            BluetoothCacheMode::Uncached,
        )
        .ok()?
        .await
        .ok()?
        .Services()
        .ok()?
        .into_iter()
        .next()?;
    let eu = characteristic(&service, crate::ams::ENTITY_UPDATE)
        .await
        .ok()?;
    let rc = characteristic(&service, crate::ams::REMOTE_COMMAND)
        .await
        .ok()?;
    Some((eu, rc))
}

async fn characteristic(
    service: &GattDeviceService,
    uuid: u128,
) -> Result<GattCharacteristic, String> {
    let result = service
        .GetCharacteristicsForUuidWithCacheModeAsync(
            GUID::from_u128(uuid),
            BluetoothCacheMode::Uncached,
        )
        .map_err(|e| e.message())?
        .await
        .map_err(|e| e.message())?;
    if result.Status().map_err(|e| e.message())? != GattCommunicationStatus::Success {
        return Err("the iPhone didn't answer".into());
    }
    result
        .Characteristics()
        .map_err(|e| e.message())?
        .into_iter()
        .next()
        .ok_or_else(|| "missing".into())
}

async fn read_u8(c: &GattCharacteristic) -> Option<u8> {
    let result = c
        .ReadValueWithCacheModeAsync(BluetoothCacheMode::Uncached)
        .ok()?
        .await
        .ok()?;
    bytes(&result.Value().ok()?).ok()?.first().copied()
}

/// A write with response, as ANCS's Control Point and AMS's characteristics require.
async fn write_value(cp: GattCharacteristic, value: Vec<u8>) -> Result<(), WriteError> {
    let fail = |e: windows::core::Error| WriteError {
        att: None,
        text: e.message(),
    };
    let data = buffer(&value).map_err(fail)?;
    let result = cp
        .WriteValueWithResultAndOptionAsync(&data, GattWriteOption::WriteWithResponse)
        .map_err(fail)?
        .await
        .map_err(fail)?;
    match result.Status().map_err(fail)? {
        GattCommunicationStatus::Success => Ok(()),
        _ => Err(WriteError {
            att: result.ProtocolError().ok().and_then(|p| p.Value().ok()),
            text: "the iPhone refused it".into(),
        }),
    }
}

fn bytes(buffer: &IBuffer) -> windows::core::Result<Vec<u8>> {
    let reader = DataReader::FromBuffer(buffer)?;
    let mut out = vec![0u8; reader.UnconsumedBufferLength()? as usize];
    reader.ReadBytes(&mut out)?;
    Ok(out)
}

fn buffer(data: &[u8]) -> windows::core::Result<IBuffer> {
    let writer = DataWriter::new()?;
    writer.WriteBytes(data)?;
    writer.DetachBuffer()
}

async fn run_pending<T>(slot: &mut Pending<T>) -> T {
    match slot.as_mut() {
        Some(f) => f.as_mut().await,
        None => std::future::pending().await,
    }
}
