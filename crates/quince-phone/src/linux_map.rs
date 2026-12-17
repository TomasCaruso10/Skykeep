//! Messages on Linux: BlueZ asked to connect the iPhone's Message Access Server for a client
//! profile registered here, which hands over the RFCOMM channel it found in the iPhone's service
//! record. No obexd: the OBEX and MAP above it are [`crate::map`]'s, the same on every system.

use crate::map::{Client, Link, MAS};
use bluer::rfcomm::{Profile, Role, Stream};
use futures_util::StreamExt;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// How long the iPhone may take to open the channel and answer.
const WAIT: Duration = Duration::from_secs(15);

/// How long the iPhone may take to answer a message pushed to it: it answers once sent.
const SENDING: Duration = Duration::from_secs(60);

/// OBEX packets over an RFCOMM stream: each one's length is in its first three bytes.
pub struct Rfcomm(Stream, Duration);

impl Link for Rfcomm {
    async fn exchange(&mut self, packet: Vec<u8>) -> std::io::Result<Vec<u8>> {
        let io = async {
            self.0.write_all(&packet).await?;
            let mut head = [0u8; 3];
            self.0.read_exact(&mut head).await?;
            let len = usize::from(u16::from_be_bytes([head[1], head[2]])).max(3);
            let mut out = head.to_vec();
            out.resize(len, 0);
            self.0.read_exact(&mut out[3..]).await?;
            Ok(out)
        };
        tokio::time::timeout(self.1, io)
            .await
            .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
    }

    fn patient(&mut self, long: bool) {
        self.1 = if long { SENDING } else { WAIT };
    }
}

/// A session with the iPhone at `address` (its classic address, from its bond), at `telecom/msg`.
pub async fn open(
    session: &bluer::Session,
    adapter: &bluer::Adapter,
    address: bluer::Address,
) -> crate::map::Result<Client<Rfcomm>> {
    let io = |e: bluer::Error| crate::map::Error::Io(std::io::Error::other(e.to_string()));
    let uuid = bluer::Uuid::from_u128(MAS);
    let mut handle = session
        .register_profile(Profile {
            uuid,
            role: Some(Role::Client),
            require_authentication: Some(true),
            auto_connect: Some(false),
            ..Default::default()
        })
        .await
        .map_err(io)?;
    let device = adapter.device(address).map_err(io)?;
    // ConnectProfile returns once BlueZ has handed the channel to the profile (NewConnection);
    // a refusal returns at once, and is said as itself, not as a wait that ran out.
    let accepted = async {
        // Only the iPhone's: a channel from any other device is turned away.
        while let Some(request) = handle.next().await {
            if request.device() == address {
                return request.accept().ok();
            }
            request.reject(bluer::rfcomm::ReqError::Rejected);
        }
        None
    };
    let stream = tokio::time::timeout(WAIT, async {
        tokio::pin!(accepted);
        let connecting = device.connect_profile(&uuid);
        tokio::pin!(connecting);
        tokio::select! {
            connected = &mut connecting => {
                connected.map_err(io)?;
                Ok::<_, crate::map::Error>((&mut accepted).await)
            }
            stream = &mut accepted => Ok(stream),
        }
    })
    .await
    .map_err(|_| crate::map::Error::Io(std::io::ErrorKind::TimedOut.into()))??;
    let stream = stream.ok_or(crate::map::Error::Garbled("no channel handed over"))?;
    // The profile stays registered only while the handle lives; the channel is ours already.
    drop(handle);
    Client::connect(Rfcomm(stream, WAIT)).await
}

/// This computer's Message Notification Server (0x1133), as a car kit offers one: BlueZ writes its
/// service record, and an iPhone offers its messages only to a device that has it. Connections the
/// iPhone makes to it are answered politely (every request accepted) for as long as the handle is
/// kept.
pub async fn offer_notifications(session: &bluer::Session) -> Option<bluer::rfcomm::ProfileHandle> {
    session
        .register_profile(Profile {
            uuid: bluer::Uuid::from_u128(MNS),
            role: Some(Role::Server),
            require_authentication: Some(true),
            ..Default::default()
        })
        .await
        .ok()
}

/// The Message Notification Server's UUID.
pub const MNS: u128 = 0x00001133_0000_1000_8000_00805f9b34fb;

/// One connection to the Message Notification Server, served until it closes: OBEX's connect
/// answered with a connection id, each event report read and handed to `told`, anything else
/// said yes to.
pub async fn serve_notifications(mut stream: Stream, told: impl Fn(Vec<crate::map::Change>)) {
    let mut report = Vec::new();
    loop {
        let mut head = [0u8; 3];
        if stream.read_exact(&mut head).await.is_err() {
            return;
        }
        let len = usize::from(u16::from_be_bytes([head[1], head[2]])).max(3);
        let mut packet = head.to_vec();
        packet.resize(len, 0);
        if stream.read_exact(&mut packet[3..]).await.is_err() {
            return;
        }
        // A report may come over several PUTs: gathered until the last, and no more than a
        // report could ever be.
        if head[0] & 0x7F == 0x02 {
            report.extend(crate::map::body_of(&packet));
            if report.len() > 1 << 20 {
                return;
            }
            if head[0] == 0x82 {
                told(crate::map::changes(&String::from_utf8_lossy(&report)));
                report.clear();
            }
        }
        let answer: Vec<u8> = match head[0] {
            // CONNECT: success, OBEX 1.0, no flags, our largest packet, a connection id.
            0x80 => vec![0xA0, 0, 12, 0x10, 0x00, 0x20, 0x00, 0xCB, 0, 0, 0, 1],
            // A PUT still going: carry on.
            0x02 => vec![0x90, 0, 3],
            _ => vec![0xA0, 0, 3],
        };
        if stream.write_all(&answer).await.is_err() || head[0] == 0x81 {
            return;
        }
    }
}

/// `text` sent from the iPhone to whoever sent the message a notification showed (`from`, `said`):
/// found in the iPhone's inbox, never guessed (see [`crate::map::reply_address`]).
/// One reply at a time: each registers the same client profile, which BlueZ takes once.
static REPLYING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub async fn reply(
    session: &bluer::Session,
    adapter: &bluer::Adapter,
    address: bluer::Address,
    from: &str,
    said: &str,
    text: &str,
) -> Result<(), String> {
    let _one = REPLYING.lock().await;
    // The iPhone's refusal is its Bluetooth setting, said as such; anything else as it was.
    let why = |e: crate::map::Error| match e {
        crate::map::Error::Refused(0xC1 | 0xC3) => "notAllowed".to_string(),
        e => e.to_string(),
    };
    let mut client = open(session, adapter, address).await.map_err(why)?;
    let listed = client.list("inbox", 30).await.map_err(why)?;
    let Some(to) = crate::map::reply_address(&listed, from, said) else {
        let _ = client.disconnect().await;
        return Err("unknownSender".into());
    };
    // No answer while sending is not a failure: the iPhone may have sent it. Said as that, so
    // it is never sent twice by a second try.
    let sent = client.send(&to, from, text).await.map_err(|e| match e {
        crate::map::Error::Io(e) if e.kind() == std::io::ErrorKind::TimedOut => {
            "maybeSent".to_string()
        }
        e => why(e),
    });
    let _ = client.disconnect().await;
    sent.map(|_| ())
}
