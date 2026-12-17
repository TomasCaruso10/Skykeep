//! Messages on Windows: the iPhone's Message Access Server reached over WinRT's RFCOMM (the
//! classic side of the iPhone paired in Settings › Bluetooth), and this computer's own Message
//! Notification Server advertised, which is what makes an iPhone offer its messages to a
//! computer. OBEX and MAP above them are [`crate::map`]'s, the same as on Linux, where the whole
//! exchange is proven on a real iPhone (17 Dec 2026).
//!
//! WinRT's futures are not `Send`: everything here runs on the iPhone's own thread
//! (windows.rs), except the server's connections, each served on a thread of its own.

use crate::map::{Client, Link, MAS};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::core::GUID;
use windows::Devices::Bluetooth::Rfcomm::{RfcommServiceId, RfcommServiceProvider};
use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothDevice};
use windows::Devices::Enumeration::DeviceInformation;
use windows::Foundation::TypedEventHandler;
use windows::Networking::Sockets::{
    SocketProtectionLevel, StreamSocket, StreamSocketListener,
    StreamSocketListenerConnectionReceivedEventArgs,
};
use windows::Storage::Streams::{DataReader, DataWriter};

/// This computer's Message Notification Server.
const MNS: u128 = 0x00001133_0000_1000_8000_00805f9b34fb;
/// How long the iPhone may take to answer.
const WAIT: Duration = Duration::from_secs(15);
/// How long the iPhone may take to answer a message pushed to it: it answers once sent.
const SENDING: Duration = Duration::from_secs(60);

fn io(e: windows::core::Error) -> std::io::Error {
    std::io::Error::other(e.message())
}

/// OBEX packets over a WinRT stream socket: each one's length is in its first three bytes.
pub struct Rfcomm {
    wait: Duration,
    _socket: StreamSocket,
    reader: DataReader,
    writer: DataWriter,
}

impl Rfcomm {
    async fn read(&self, n: usize) -> std::io::Result<Vec<u8>> {
        let mut have = self.reader.UnconsumedBufferLength().map_err(io)? as usize;
        while have < n {
            let loaded = self.reader.LoadAsync((n - have) as u32).map_err(io)?;
            if loaded.await.map_err(io)? == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            have = self.reader.UnconsumedBufferLength().map_err(io)? as usize;
        }
        let mut out = vec![0u8; n];
        self.reader.ReadBytes(&mut out).map_err(io)?;
        Ok(out)
    }
}

impl Link for Rfcomm {
    async fn exchange(&mut self, packet: Vec<u8>) -> std::io::Result<Vec<u8>> {
        let io_ = async {
            self.writer.WriteBytes(&packet).map_err(io)?;
            self.writer.StoreAsync().map_err(io)?.await.map_err(io)?;
            let mut out = self.read(3).await?;
            let len = usize::from(u16::from_be_bytes([out[1], out[2]])).max(3);
            out.extend(self.read(len - 3).await?);
            Ok(out)
        };
        tokio::time::timeout(self.wait, io_)
            .await
            .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
    }

    fn patient(&mut self, long: bool) {
        self.wait = if long { SENDING } else { WAIT };
    }
}

/// The paired iPhone's classic side, by the name its LE side has (Windows lists the two apart):
/// looked for by name only, so no absent device is paged.
async fn classic(name: &str) -> Option<BluetoothDevice> {
    let selector = BluetoothDevice::GetDeviceSelectorFromPairingState(true).ok()?;
    let infos = DeviceInformation::FindAllAsyncAqsFilter(&selector)
        .ok()?
        .await
        .ok()?;
    for info in infos {
        if info.Name().map_or(true, |n| n != name) {
            continue;
        }
        if let Ok(op) = BluetoothDevice::FromIdAsync(&info.Id().ok()?) {
            if let Ok(device) = op.await {
                return Some(device);
            }
        }
    }
    None
}

/// A session with the iPhone named `name`, at `telecom/msg`.
pub async fn open(name: &str) -> crate::map::Result<Client<Rfcomm>> {
    let fail = |e: windows::core::Error| crate::map::Error::Io(io(e));
    let device = classic(name)
        .await
        .ok_or(crate::map::Error::Garbled("no classic pairing"))?;
    let id = RfcommServiceId::FromUuid(GUID::from_u128(MAS)).map_err(fail)?;
    let found = device
        .GetRfcommServicesForIdWithCacheModeAsync(&id, BluetoothCacheMode::Uncached)
        .map_err(fail)?
        .await
        .map_err(fail)?;
    let service =
        found
            .Services()
            .map_err(fail)?
            .into_iter()
            .next()
            .ok_or(crate::map::Error::Garbled(
                "the iPhone offers no message service here",
            ))?;
    let socket = StreamSocket::new().map_err(fail)?;
    socket
        .ConnectAsync(
            &service.ConnectionHostName().map_err(fail)?,
            &service.ConnectionServiceName().map_err(fail)?,
        )
        .map_err(fail)?
        .await
        .map_err(fail)?;
    let link = Rfcomm {
        wait: WAIT,
        reader: DataReader::CreateDataReader(&socket.InputStream().map_err(fail)?).map_err(fail)?,
        writer: DataWriter::CreateDataWriter(&socket.OutputStream().map_err(fail)?)
            .map_err(fail)?,
        _socket: socket,
    };
    Client::connect(link).await
}

/// `text` sent from the iPhone to whoever sent the message a notification showed: as on Linux
/// (linux_map.rs `reply`), never to a guessed address.
pub async fn reply(name: &str, from: &str, said: &str, text: &str) -> Result<(), String> {
    let why = |e: crate::map::Error| match e {
        crate::map::Error::Refused(0xC1 | 0xC3) => "notAllowed".to_string(),
        e => e.to_string(),
    };
    let mut client = open(name).await.map_err(why)?;
    let listed = client.list("inbox", 30).await.map_err(why)?;
    let Some(to) = crate::map::reply_address(&listed, from, said) else {
        let _ = client.disconnect().await;
        return Err("unknownSender".into());
    };
    // No answer while sending is not a failure: the iPhone may have sent it (linux_map.rs).
    let sent = client.send(&to, from, text).await.map_err(|e| match e {
        crate::map::Error::Io(e) if e.kind() == std::io::ErrorKind::TimedOut => {
            "maybeSent".to_string()
        }
        e => why(e),
    });
    let _ = client.disconnect().await;
    sent.map(|_| ())
}

/// This computer's Message Notification Server, advertised while kept: its service record as a
/// car kit's (MAP 1.2), and the iPhone's connections to it answered, each on its own thread.
pub struct Offered {
    provider: RfcommServiceProvider,
    _listener: StreamSocketListener,
    /// The connections being served, closed with it, so no thread is left waiting on one.
    open: Arc<Mutex<Vec<StreamSocket>>>,
}

impl Drop for Offered {
    fn drop(&mut self) {
        let _ = self.provider.StopAdvertising();
        for socket in self
            .open
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            let _ = socket.Close();
        }
    }
}

pub async fn offer_notifications() -> Option<Offered> {
    let id = RfcommServiceId::FromUuid(GUID::from_u128(MNS)).ok()?;
    let provider = RfcommServiceProvider::CreateAsync(&id).ok()?.await.ok()?;
    let listener = StreamSocketListener::new().ok()?;
    let open: Arc<Mutex<Vec<StreamSocket>>> = Arc::default();
    let kept = Arc::clone(&open);
    let handler = TypedEventHandler::new(
        move |_: windows::core::Ref<StreamSocketListener>,
              args: windows::core::Ref<StreamSocketListenerConnectionReceivedEventArgs>| {
            let socket = args.ok()?.Socket()?;
            kept.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(socket.clone());
            std::thread::spawn(move || serve(socket));
            Ok(())
        },
    );
    listener.ConnectionReceived(&handler).ok()?;
    listener
        .BindServiceNameWithProtectionLevelAsync(
            &id.AsString().ok()?,
            SocketProtectionLevel::BluetoothEncryptionAllowNullAuthentication,
        )
        .ok()?
        .await
        .ok()?;
    let attributes = provider.SdpRawAttributes().ok()?;
    // Service name (0x0100): a text element.
    let name = b"MAP MNS-server";
    let mut service_name = vec![0x25, name.len() as u8];
    service_name.extend_from_slice(name);
    // Profile descriptor list (0x0009): Message Access Profile (0x1134), version 1.2.
    let profile = [0x35, 0x08, 0x35, 0x06, 0x19, 0x11, 0x34, 0x09, 0x01, 0x02];
    // MAP supported features (0x0317): notification registration and notifications.
    let features = [0x0A, 0x00, 0x00, 0x00, 0x03];
    for (key, value) in [
        (0x0100u32, service_name.as_slice()),
        (0x0009, &profile[..]),
        (0x0317, &features[..]),
    ] {
        let writer = DataWriter::new().ok()?;
        writer.WriteBytes(value).ok()?;
        attributes.Insert(key, &writer.DetachBuffer().ok()?).ok()?;
    }
    provider.StartAdvertising(&listener).ok()?;
    Some(Offered {
        provider,
        _listener: listener,
        open,
    })
}

/// One connection to the server, answered until it closes: OBEX's connect with a connection
/// id, a PUT still going told to carry on, anything else said yes to.
fn serve(socket: StreamSocket) {
    let Ok(reader) = socket
        .InputStream()
        .and_then(|i| DataReader::CreateDataReader(&i))
    else {
        return;
    };
    let Ok(writer) = socket
        .OutputStream()
        .and_then(|o| DataWriter::CreateDataWriter(&o))
    else {
        return;
    };
    let read = |n: u32| -> Option<Vec<u8>> {
        let mut have = reader.UnconsumedBufferLength().ok()?;
        while have < n {
            if reader.LoadAsync(n - have).ok()?.join().ok()? == 0 {
                return None;
            }
            have = reader.UnconsumedBufferLength().ok()?;
        }
        let mut out = vec![0u8; n as usize];
        reader.ReadBytes(&mut out).ok()?;
        Some(out)
    };
    loop {
        let Some(head) = read(3) else { return };
        let len = u32::from(u16::from_be_bytes([head[1], head[2]])).max(3);
        if read(len - 3).is_none() {
            return;
        }
        let answer: &[u8] = match head[0] {
            0x80 => &[0xA0, 0, 12, 0x10, 0x00, 0x20, 0x00, 0xCB, 0, 0, 0, 1],
            0x02 => &[0x90, 0, 3],
            _ => &[0xA0, 0, 3],
        };
        if writer.WriteBytes(answer).is_err()
            || writer.StoreAsync().and_then(|s| s.join()).is_err()
            || head[0] == 0x81
        {
            return;
        }
    }
}
