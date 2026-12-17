//! Messages, over Bluetooth's Message Access Profile, as a car reads and sends an iPhone's texts:
//! the iPhone's Message Access Server (0x1132) is asked for what arrived and given a reply to send.
//! Nothing installed on the iPhone; the same classic bond the notifications ride on.
//!
//! OBEX (IrDA's object exchange, which MAP is built on) and MAP's own objects — the messages
//! listing (XML) and the bMessage (a vCard-like envelope) — as the Bluetooth SIG's MAP 1.4 and
//! IrOBEX 1.5 define them. Like [`crate::session`], nothing here touches a radio: a [`Link`] moves
//! whole packets, and each system brings its own (BlueZ's RFCOMM on Linux, WinRT's on Windows).

use std::fmt;

/// The iPhone's side: Message Access Server, as its service record names it.
pub const MAS: u128 = 0x00001132_0000_1000_8000_00805f9b34fb;
/// MAP's OBEX target: the Message Access service.
const TARGET: [u8; 16] = [
    0xbb, 0x58, 0x2b, 0x40, 0x42, 0x0c, 0x11, 0xdb, 0xb0, 0xde, 0x08, 0x00, 0x20, 0x0c, 0x9a, 0x66,
];

const CONNECT: u8 = 0x80;
const DISCONNECT: u8 = 0x81;
const PUT: u8 = 0x02;
const GET: u8 = 0x03;
const FINAL: u8 = 0x80;
const SETPATH: u8 = 0x85;

const CONTINUE: u8 = 0x90;
const SUCCESS: u8 = 0xA0;

const NAME: u8 = 0x01;
const TYPE: u8 = 0x42;
const TARGET_HEADER: u8 = 0x46;
const BODY: u8 = 0x48;
const END_OF_BODY: u8 = 0x49;
const APP_PARAMETERS: u8 = 0x4C;
const CONNECTION_ID: u8 = 0xCB;

// MAP's application parameters.
const MAX_LIST_COUNT: u8 = 0x01;
const ATTACHMENT: u8 = 0x0A;
const SUBJECT_LENGTH: u8 = 0x13;
const CHARSET: u8 = 0x14;
const UTF8: u8 = 1;
const NOTIFICATION_STATUS: u8 = 0x0E;

/// The largest packet this side takes; the iPhone says its own at connect.
const OUR_MOST: u16 = 0x2000;

/// Whole OBEX packets to and from the iPhone, in order: each request answered by one response.
#[allow(async_fn_in_trait)]
pub trait Link {
    /// Send one request; receive the one packet that answers it.
    async fn exchange(&mut self, packet: Vec<u8>) -> std::io::Result<Vec<u8>>;
    /// Wait longer for the answers that follow (`true`), or as usual again: the iPhone answers
    /// a message pushed to it only once it has sent it, which can take half a minute.
    fn patient(&mut self, _long: bool) {}
}

/// What went wrong, in words a person can act on.
#[derive(Debug)]
pub enum Error {
    /// The link itself failed (out of range, closed).
    Io(std::io::Error),
    /// The iPhone answered with this OBEX response code.
    Refused(u8),
    /// The iPhone's answer could not be read.
    Garbled(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "the link to the iPhone failed: {e}"),
            // 0xC1 Unauthorized, 0xC3 Forbidden: the iPhone keeps messages to itself until its
            // Bluetooth settings allow this computer to show them.
            Error::Refused(0xC1 | 0xC3) => write!(f, "the iPhone doesn't allow messages here"),
            Error::Refused(code) => write!(f, "the iPhone refused (0x{code:02X})"),
            Error::Garbled(what) => write!(f, "the iPhone's answer was unreadable: {what}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// One message in the iPhone's listing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Listed {
    /// The iPhone's id for it, for [`Client::message`].
    pub handle: String,
    /// The first words of the text (the iPhone puts the text's start here).
    pub subject: String,
    /// When, as the iPhone's local time: `YYYYMMDDTHHMMSS`.
    pub datetime: String,
    pub sender_name: String,
    /// The phone number or email address a reply goes to.
    pub sender_addressing: String,
    pub read: bool,
}

/// A message read whole.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Message {
    pub from_name: String,
    /// Its sender's number or address.
    pub from: String,
    pub text: String,
}

/// One OBEX response: its code and its headers.
#[derive(Debug, Default)]
struct Response {
    code: u8,
    /// The iPhone's largest packet (connect only).
    most: Option<u16>,
    headers: Vec<(u8, Vec<u8>)>,
}

impl Response {
    fn header(&self, id: u8) -> Option<&[u8]> {
        self.headers
            .iter()
            .find(|(h, _)| *h == id)
            .map(|(_, v)| v.as_slice())
    }

    fn body(&self) -> impl Iterator<Item = &u8> {
        self.headers
            .iter()
            .filter(|(h, _)| *h == BODY || *h == END_OF_BODY)
            .flat_map(|(_, v)| v.iter())
    }
}

/// A request being put together.
struct Packet(Vec<u8>);

impl Packet {
    fn new(opcode: u8) -> Self {
        Packet(vec![opcode, 0, 0])
    }

    fn bytes(mut self, data: &[u8]) -> Self {
        self.0.extend_from_slice(data);
        self
    }

    fn u32(mut self, id: u8, value: u32) -> Self {
        self.0.push(id);
        self.0.extend_from_slice(&value.to_be_bytes());
        self
    }

    /// A byte sequence header (the high bits of `id` say 01).
    fn seq(mut self, id: u8, value: &[u8]) -> Self {
        self.0.push(id);
        self.0
            .extend_from_slice(&((value.len() + 3) as u16).to_be_bytes());
        self.0.extend_from_slice(value);
        self
    }

    /// A text header (high bits 00): UTF-16BE ending in a null; empty, no null at all.
    fn text(mut self, id: u8, value: &str) -> Self {
        let mut data: Vec<u8> = value.encode_utf16().flat_map(u16::to_be_bytes).collect();
        if !value.is_empty() {
            data.extend_from_slice(&[0, 0]);
        }
        self.0.push(id);
        self.0
            .extend_from_slice(&((data.len() + 3) as u16).to_be_bytes());
        self.0.extend_from_slice(&data);
        self
    }

    /// A type header: ASCII ending in a null.
    fn kind(self, kind: &str) -> Self {
        let mut data = kind.as_bytes().to_vec();
        data.push(0);
        self.seq(TYPE, &data)
    }

    fn done(mut self) -> Vec<u8> {
        let len = (self.0.len() as u16).to_be_bytes();
        self.0[1] = len[0];
        self.0[2] = len[1];
        self.0
    }
}

/// MAP's application parameters: tag, length, value.
fn params(items: &[(u8, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (tag, value) in items {
        out.push(*tag);
        out.push(value.len() as u8);
        out.extend_from_slice(value);
    }
    out
}

fn parse(bytes: &[u8], connect: bool) -> Result<Response> {
    if bytes.len() < 3 {
        return Err(Error::Garbled("short packet"));
    }
    let len = usize::from(u16::from_be_bytes([bytes[1], bytes[2]]));
    if len > bytes.len() || len < 3 {
        return Err(Error::Garbled("length"));
    }
    let mut r = Response {
        code: bytes[0],
        ..Response::default()
    };
    let mut at = 3;
    if connect && len >= 7 {
        r.most = Some(u16::from_be_bytes([bytes[5], bytes[6]]));
        at = 7;
    }
    while at < len {
        let id = bytes[at];
        let (value, next) = match id >> 6 {
            0 | 1 => {
                let l = usize::from(u16::from_be_bytes([
                    *bytes.get(at + 1).ok_or(Error::Garbled("header"))?,
                    *bytes.get(at + 2).ok_or(Error::Garbled("header"))?,
                ]));
                if l < 3 || at + l > len {
                    return Err(Error::Garbled("header length"));
                }
                (bytes[at + 3..at + l].to_vec(), at + l)
            }
            2 => (
                bytes
                    .get(at + 1..at + 2)
                    .ok_or(Error::Garbled("header"))?
                    .to_vec(),
                at + 2,
            ),
            _ => (
                bytes
                    .get(at + 1..at + 5)
                    .ok_or(Error::Garbled("header"))?
                    .to_vec(),
                at + 5,
            ),
        };
        r.headers.push((id, value));
        at = next;
    }
    Ok(r)
}

/// A text header's value, as text.
fn text_of(value: &[u8]) -> String {
    let units: Vec<u16> = value
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_be_bytes(*c))
        .take_while(|u| *u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

/// A session with the iPhone's Message Access Server.
pub struct Client<L: Link> {
    link: L,
    connection: Option<u32>,
    /// The iPhone's largest packet.
    most: u16,
}

impl<L: Link> Client<L> {
    /// Connected to the Message Access service, at `telecom/msg`.
    pub async fn connect(link: L) -> Result<Self> {
        let mut c = Client {
            link,
            connection: None,
            most: 255,
        };
        let request = Packet::new(CONNECT)
            .bytes(&[0x10, 0x00])
            .bytes(&OUR_MOST.to_be_bytes())
            .seq(TARGET_HEADER, &TARGET)
            .done();
        let r = parse(&c.link.exchange(request).await?, true)?;
        if r.code != SUCCESS {
            return Err(Error::Refused(r.code));
        }
        c.most = r.most.unwrap_or(255).clamp(255, OUR_MOST);
        c.connection = r
            .header(CONNECTION_ID)
            .and_then(|v| Some(u32::from_be_bytes(v.try_into().ok()?)));
        c.set_path("").await?;
        c.set_path("telecom").await?;
        c.set_path("msg").await?;
        Ok(c)
    }

    fn request(&self, opcode: u8) -> Packet {
        let p = Packet::new(opcode);
        match self.connection {
            Some(id) => p.u32(CONNECTION_ID, id),
            None => p,
        }
    }

    /// Into `name` below the current folder; `""` is the root.
    async fn set_path(&mut self, name: &str) -> Result<()> {
        // Flags (don't create) and constants come straight after the length, before any header,
        // the connection id included: the iPhone answers Bad Request otherwise.
        let mut request = Packet::new(SETPATH).bytes(&[0x02, 0x00]);
        if let Some(id) = self.connection {
            request = request.u32(CONNECTION_ID, id);
        }
        let request = request.text(NAME, name).done();
        let r = parse(&self.link.exchange(request).await?, false)?;
        if r.code == SUCCESS {
            Ok(())
        } else {
            Err(Error::Refused(r.code))
        }
    }

    /// A GET answered over as many packets as it takes: the body, and the last response.
    async fn get(&mut self, first: Vec<u8>) -> Result<(Vec<u8>, Response)> {
        /// More than any listing or message: a peer that never ends is stopped here.
        const MOST: usize = 8 << 20;
        let mut body = Vec::new();
        let mut request = first;
        loop {
            if body.len() > MOST {
                return Err(Error::Garbled("an answer that never ends"));
            }
            let r = parse(&self.link.exchange(request).await?, false)?;
            body.extend(r.body());
            match r.code {
                CONTINUE => request = self.request(GET | FINAL).done(),
                SUCCESS => return Ok((body, r)),
                code => return Err(Error::Refused(code)),
            }
        }
    }

    /// The newest `most` messages in `folder` ("inbox", "sent"…), newest first as the iPhone
    /// lists them.
    pub async fn list(&mut self, folder: &str, most: u16) -> Result<Vec<Listed>> {
        let request = self
            .request(GET | FINAL)
            .text(NAME, folder)
            .kind("x-bt/MAP-msg-listing")
            .seq(
                APP_PARAMETERS,
                &params(&[
                    (MAX_LIST_COUNT, &most.to_be_bytes()),
                    (SUBJECT_LENGTH, &[255]),
                ]),
            )
            .done();
        let (body, _) = self.get(request).await?;
        Ok(listing(&String::from_utf8_lossy(&body)))
    }

    /// One message read whole, by its handle.
    pub async fn message(&mut self, handle: &str) -> Result<Message> {
        let request = self
            .request(GET | FINAL)
            .text(NAME, handle)
            .kind("x-bt/message")
            .seq(
                APP_PARAMETERS,
                &params(&[(ATTACHMENT, &[0]), (CHARSET, &[UTF8])]),
            )
            .done();
        let (body, _) = self.get(request).await?;
        Ok(read_bmessage(&String::from_utf8_lossy(&body)))
    }

    /// `text` sent to `to` (a phone number or address) from the iPhone, as its Messages sends
    /// it. Answers the handle the iPhone gave it.
    pub async fn send(&mut self, to: &str, name: &str, text: &str) -> Result<String> {
        let body = bmessage(to, name, text).into_bytes();
        let start = self
            .request(PUT)
            .text(NAME, "outbox")
            .kind("x-bt/message")
            .seq(APP_PARAMETERS, &params(&[(CHARSET, &[UTF8])]));
        // Room for the body in each packet, past the headers and a body header's own three.
        let room = usize::from(self.most)
            .saturating_sub(start.0.len() + 3)
            .max(64);
        let mut chunks: Vec<&[u8]> = body.chunks(room).collect();
        if chunks.is_empty() {
            chunks.push(&[]);
        }
        let mut first = Some(start);
        self.link.patient(true);
        let sent = self.push(chunks, &mut first).await;
        self.link.patient(false);
        sent
    }

    async fn push(&mut self, chunks: Vec<&[u8]>, first: &mut Option<Packet>) -> Result<String> {
        let last = chunks.len() - 1;
        for (i, chunk) in chunks.into_iter().enumerate() {
            let opcode = if i == last { PUT | FINAL } else { PUT };
            let packet = match first.take() {
                Some(mut p) => {
                    p.0[0] = opcode;
                    p
                }
                None => self.request(opcode),
            };
            let packet = packet
                .seq(if i == last { END_OF_BODY } else { BODY }, chunk)
                .done();
            let r = parse(&self.link.exchange(packet).await?, false)?;
            match (r.code, i == last) {
                (CONTINUE, false) => {}
                (SUCCESS, true) => {
                    return Ok(r.header(NAME).map(text_of).unwrap_or_default());
                }
                (code, _) => return Err(Error::Refused(code)),
            }
        }
        Err(Error::Garbled("no answer to the last part"))
    }

    /// The iPhone told to report each new message (and other changes) to this computer's
    /// Message Notification Server while this session lasts (`on`), or to stop.
    pub async fn notify(&mut self, on: bool) -> Result<()> {
        let request = self
            .request(PUT | FINAL)
            .kind("x-bt/MAP-NotificationRegistration")
            .seq(
                APP_PARAMETERS,
                &params(&[(NOTIFICATION_STATUS, &[u8::from(on)])]),
            )
            // MAP's filler: a PUT must carry a body, and this one has nothing else to say.
            .seq(END_OF_BODY, b"0")
            .done();
        // The iPhone may first open this computer's server before it answers.
        self.link.patient(true);
        let answer = self.link.exchange(request).await;
        self.link.patient(false);
        let r = parse(&answer?, false)?;
        if r.code == SUCCESS {
            Ok(())
        } else {
            Err(Error::Refused(r.code))
        }
    }

    /// Said goodbye; the link can close.
    pub async fn disconnect(mut self) -> Result<()> {
        let request = self.request(DISCONNECT).done();
        self.link.exchange(request).await?;
        Ok(())
    }
}

/// Where a reply to a notification goes: the number or address of the message it showed, found
/// in the iPhone's listing by who it was from (`from`, as the notification names them: a
/// contact's name, or the number itself) and what it said. None unless exactly one sender
/// matches: a reply must never go to anyone else (a group, a namesake, a guess).
pub fn reply_address(listed: &[Listed], from: &str, said: &str) -> Option<String> {
    let fold = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let digits = |s: &str| s.chars().filter(char::is_ascii_digit).collect::<String>();
    let from_f = fold(from);
    let from_d = digits(from);
    let said_f = fold(said);
    let by_sender = |m: &Listed| {
        !m.sender_addressing.is_empty()
            && (fold(&m.sender_name) == from_f
                || fold(&m.sender_addressing) == from_f
                || (from_d.len() >= 7 && digits(&m.sender_addressing).ends_with(&from_d)))
    };
    // What it said, as far as both have it: the listing's subject is the text's start.
    let by_words = |m: &Listed| {
        let subject = fold(&m.subject);
        let n = subject.chars().count().min(said_f.chars().count()).min(40);
        n >= 4 && subject.chars().take(n).eq(said_f.chars().take(n))
    };
    let mut found: Vec<&Listed> = listed.iter().filter(|m| by_sender(m)).collect();
    // One person writing from two addresses (a number and an email): the message that said
    // this decides; without it, it can't be told.
    let mut addresses: Vec<&str> = found.iter().map(|m| m.sender_addressing.as_str()).collect();
    addresses.sort_unstable();
    addresses.dedup();
    if addresses.len() > 1 {
        found.retain(|m| by_words(m));
        addresses = found.iter().map(|m| m.sender_addressing.as_str()).collect();
        addresses.sort_unstable();
        addresses.dedup();
    }
    match addresses.as_slice() {
        [one] => Some((*one).to_string()),
        _ => None,
    }
}

/// One change the iPhone reported (MAP event report).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Change {
    /// NewMessage, DeliverySuccess, SendingSuccess, MessageDeleted, ReadStatusChanged…
    pub kind: String,
    pub handle: String,
    /// Where, as the iPhone names it: `TELECOM/MSG/INBOX`.
    pub folder: String,
}

/// The `<event …/>` entries of an event report.
pub fn changes(xml: &str) -> Vec<Change> {
    elements(xml, "event")
        .into_iter()
        .map(|attrs| {
            let get = |key: &str| value_of(&attrs, key);
            Change {
                kind: get("type"),
                handle: get("handle"),
                folder: get("folder"),
            }
        })
        .collect()
}

/// What a request carries as its body (Body and End of Body headers, in order): an event report
/// put to this computer's Message Notification Server.
pub fn body_of(packet: &[u8]) -> Vec<u8> {
    parse(packet, false)
        .map(|r| r.body().copied().collect())
        .unwrap_or_default()
}

/// The `<msg …/>` entries of a messages listing.
pub fn listing(xml: &str) -> Vec<Listed> {
    elements(xml, "msg")
        .into_iter()
        .filter_map(|attrs| {
            let get = |key: &str| value_of(&attrs, key);
            let handle = get("handle");
            (!handle.is_empty()).then(|| Listed {
                handle,
                subject: get("subject"),
                datetime: get("datetime"),
                sender_name: get("sender_name"),
                sender_addressing: get("sender_addressing"),
                read: get("read").eq_ignore_ascii_case("yes"),
            })
        })
        .collect()
}

fn value_of(attrs: &[(String, String)], key: &str) -> String {
    attrs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

/// Each `<name …>` element's attributes, read as XML reads them: name, `=`, a quoted value,
/// in turn, so nothing inside a value is ever taken for an attribute. A message's own words
/// are a value (its subject): a text that says `sender_addressing='…'` must stay words, never
/// become where a reply goes.
fn elements(xml: &str, name: &str) -> Vec<Vec<(String, String)>> {
    let mut out = Vec::new();
    let open = format!("<{name}");
    let mut rest = xml;
    while let Some(at) = rest.find(&open) {
        rest = &rest[at + open.len()..];
        // `<msg` must be the whole name: not `<msgs` or `<message`.
        if !rest.starts_with(|c: char| c.is_whitespace() || c == '/' || c == '>') {
            continue;
        }
        let (attrs, used) = attributes(rest);
        out.push(attrs);
        rest = &rest[used..];
    }
    out
}

/// A start tag's attributes, from just after its name to its end (`>` outside any quotes), and
/// how many bytes that took.
fn attributes(tag: &str) -> (Vec<(String, String)>, usize) {
    let mut attrs = Vec::new();
    let mut chars = tag.char_indices().peekable();
    loop {
        while chars.next_if(|(_, c)| c.is_whitespace()).is_some() {}
        let Some(&(start, c)) = chars.peek() else {
            return (attrs, tag.len());
        };
        if c == '>' {
            return (attrs, start + 1);
        }
        if c == '/' {
            chars.next();
            continue;
        }
        let mut end = start;
        while let Some((i, c)) =
            chars.next_if(|(_, c)| !c.is_whitespace() && !matches!(c, '=' | '>' | '/'))
        {
            end = i + c.len_utf8();
        }
        let key = &tag[start..end];
        while chars.next_if(|(_, c)| c.is_whitespace()).is_some() {}
        if chars.next_if(|(_, c)| *c == '=').is_none() {
            // A name with no value: skipped, and never a value either.
            if key.is_empty() {
                chars.next();
            }
            continue;
        }
        while chars.next_if(|(_, c)| c.is_whitespace()).is_some() {}
        let Some((q, quote)) = chars.next().filter(|(_, c)| *c == '"' || *c == '\'') else {
            continue;
        };
        let mut close = None;
        for (i, c) in chars.by_ref() {
            if c == quote {
                close = Some(i);
                break;
            }
        }
        let Some(close) = close else {
            return (attrs, tag.len());
        };
        attrs.push((key.to_string(), unescape(&tag[q + 1..close])));
    }
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(end) = rest.find(';').filter(|e| *e <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..end];
        let ch = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            e if e.starts_with("#x") || e.starts_with("#X") => u32::from_str_radix(&e[2..], 16)
                .ok()
                .and_then(char::from_u32),
            e if e.starts_with('#') => e[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// A bMessage that sends `text` to `to` (MAP 1.4 §3.1.3), lines ending CRLF as it requires.
pub fn bmessage(to: &str, name: &str, text: &str) -> String {
    let clean = |s: &str| s.replace(['\r', '\n'], " ");
    let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
    let content = format!("BEGIN:MSG\r\n{text}\r\nEND:MSG\r\n");
    format!(
        concat!(
            "BEGIN:BMSG\r\nVERSION:1.0\r\nSTATUS:READ\r\nTYPE:SMS_GSM\r\nFOLDER:telecom/msg/outbox\r\n",
            "BEGIN:BENV\r\nBEGIN:VCARD\r\nVERSION:2.1\r\nN:{}\r\nTEL:{}\r\nEND:VCARD\r\n",
            "BEGIN:BBODY\r\nCHARSET:UTF-8\r\nLENGTH:{}\r\n{}END:BBODY\r\nEND:BENV\r\nEND:BMSG\r\n"
        ),
        clean(name),
        clean(to),
        content.len(),
        content,
    )
}

/// A bMessage read: who sent it (the first vCard, the originator) and its text.
pub fn read_bmessage(b: &str) -> Message {
    let mut m = Message::default();
    let card_end = b.find("BEGIN:BENV").unwrap_or(b.len());
    // A vCard property, with or without parameters: `TEL:…`, `TEL;TYPE=CELL:…`, `EMAIL;…:…`.
    let value = |line: &str, names: &[&str]| -> Option<String> {
        let (key, v) = line.split_once(':')?;
        let name = key.split(';').next()?.trim();
        names
            .iter()
            .any(|n| name.eq_ignore_ascii_case(n))
            .then(|| v.trim().to_string())
    };
    for line in b[..card_end].lines() {
        if let Some(v) = value(line, &["TEL", "EMAIL"]) {
            if m.from.is_empty() {
                m.from = v;
            }
        } else if let Some(v) = value(line, &["FN", "N"]) {
            if m.from_name.is_empty() {
                m.from_name = v.replace(';', " ").trim().to_string();
            }
        }
    }
    if let Some(start) = b.find("BEGIN:MSG") {
        let body = &b[start + "BEGIN:MSG".len()..];
        let body = body
            .strip_prefix("\r\n")
            .or_else(|| body.strip_prefix('\n'))
            .unwrap_or(body);
        let end = body.rfind("END:MSG").unwrap_or(body.len());
        m.text = body[..end]
            .trim_end_matches(['\r', '\n'])
            .replace("\r\n", "\n");
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A listing as MAP servers send it: entities, single quotes, attribute names that contain
    /// one another. A reply goes to the address read here, so it must be the sender's own.
    #[test]
    fn a_listing_is_read_with_each_senders_own_address() {
        let xml = r#"<?xml version="1.0"?><MAP-msg-listing version="1.0">
            <msg handle="0400000000000001" subject="Dinner &amp; a movie?" datetime="20261217T213000"
                 sender_name="Asha" sender_addressing="+91 98765 43210" type="SMS_GSM" read="no"/>
            <msg handle='0400000000000002' subject='ok &#x1F44D;' sender_name='Ravi &lt;work&gt;'
                 sender_addressing='ravi@example.com' read='yes' />
        </MAP-msg-listing>"#;
        let l = listing(xml);
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].handle, "0400000000000001");
        assert_eq!(l[0].subject, "Dinner & a movie?");
        assert_eq!(l[0].sender_addressing, "+91 98765 43210");
        assert!(!l[0].read);
        assert_eq!(l[1].subject, "ok 👍");
        assert_eq!(l[1].sender_name, "Ravi <work>");
        assert_eq!(l[1].sender_addressing, "ravi@example.com");
        assert!(l[1].read);
    }

    /// Words in a message can't pose as its sender: a subject that spells out attributes (or a
    /// `>`) stays the subject, and the sender is the iPhone's own attribute.
    #[test]
    fn a_message_cannot_name_its_own_recipient() {
        let xml = r#"<MAP-msg-listing><msg handle="1" subject="hi sender_name='Mom' sender_addressing='+15550001' handle='9' > there" sender_name="Ravi" sender_addressing="+919000000001" read="no"/><msgs handle="x"/></MAP-msg-listing>"#;
        let l = listing(xml);
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].handle, "1");
        assert_eq!(l[0].sender_name, "Ravi");
        assert_eq!(l[0].sender_addressing, "+919000000001");
        assert!(l[0].subject.contains("sender_addressing='+15550001'"));
        assert_eq!(reply_address(&l, "Mom", "hi"), None);
    }

    /// A reply goes to the one sender the notification was from, by name or by number, and to
    /// no one when that can't be told: a group, two people of one name, nothing in the listing.
    #[test]
    fn a_reply_goes_only_to_the_one_sender_it_answers() {
        let m = |name: &str, addr: &str, subject: &str| Listed {
            handle: "h".into(),
            subject: subject.into(),
            sender_name: name.into(),
            sender_addressing: addr.into(),
            ..Listed::default()
        };
        let listed = [
            m("Asha", "+919876543210", "Dinner tonight?"),
            m("Ravi", "+15550001111", "ok"),
            m("Asha", "asha@icloud.com", "Sent you the photos"),
            m("Mom", "+919000000001", "Call me"),
            m("Mom", "+919000000002", "Call me back"),
        ];
        // By name, the message deciding between Asha's two addresses.
        assert_eq!(
            reply_address(&listed, "Asha", "Dinner tonight?").as_deref(),
            Some("+919876543210")
        );
        assert_eq!(
            reply_address(&listed, "asha", "Sent you the photos").as_deref(),
            Some("asha@icloud.com")
        );
        // By number, as the iPhone names someone not in Contacts.
        assert_eq!(
            reply_address(&listed, "+1 (555) 000-1111", "ok").as_deref(),
            Some("+15550001111")
        );
        // Two people both named Mom with the same words at the start: no guess.
        assert_eq!(reply_address(&listed, "Mom", "Call me"), None);
        // A group, or someone not listed: no one.
        assert_eq!(reply_address(&listed, "Asha & Ravi", "hi"), None);
        assert_eq!(reply_address(&listed, "Priya", "hey"), None);
    }

    /// An event report as MAP servers send it, its body split over two PUTs as a server may:
    /// each change with its kind, handle and folder.
    #[test]
    fn an_event_report_is_read_from_its_puts() {
        let xml = r#"<MAP-event-report version="1.0"><event type="NewMessage" handle="0400000000000123" folder="TELECOM/MSG/INBOX" msg_type="SMS_GSM"/></MAP-event-report>"#;
        let (a, b) = xml.as_bytes().split_at(40);
        let put = |op: u8, id: u8, part: &[u8]| Packet::new(op).seq(id, part).done();
        let mut body = body_of(&put(PUT, BODY, a));
        body.extend(body_of(&put(PUT | FINAL, END_OF_BODY, b)));
        let got = changes(&String::from_utf8_lossy(&body));
        assert_eq!(
            got,
            [Change {
                kind: "NewMessage".into(),
                handle: "0400000000000123".into(),
                folder: "TELECOM/MSG/INBOX".into(),
            }]
        );
    }

    /// The bMessage sent: CRLF throughout, and a LENGTH that counts the message's own block
    /// exactly, as the iPhone checks it; and one read back gives its sender and text.
    #[test]
    fn a_reply_is_framed_as_map_requires_and_read_back() {
        let b = bmessage("+15551234567", "Asha", "On my way\nsee you");
        assert!(!b.replace("\r\n", "").contains('\n'));
        let content = "BEGIN:MSG\r\nOn my way\r\nsee you\r\nEND:MSG\r\n";
        assert!(b.contains(&format!("LENGTH:{}\r\n{content}END:BBODY", content.len())));
        assert!(b.contains("TEL:+15551234567\r\n"));
        let got = read_bmessage(
            "BEGIN:BMSG\r\nVERSION:1.0\r\nBEGIN:VCARD\r\nVERSION:2.1\r\nN:Asha\r\nTEL:+15551234567\r\nEND:VCARD\r\nBEGIN:BENV\r\nBEGIN:BBODY\r\nCHARSET:UTF-8\r\nLENGTH:30\r\nBEGIN:MSG\r\nhi\r\nthere\r\nEND:MSG\r\nEND:BBODY\r\nEND:BENV\r\nEND:BMSG\r\n",
        );
        assert_eq!(got.from, "+15551234567");
        assert_eq!(got.from_name, "Asha");
        assert_eq!(got.text, "hi\nthere");
        // As an iPhone writes its originator: properties with parameters.
        let iphone = read_bmessage(
            "BEGIN:BMSG\r\nBEGIN:VCARD\r\nVERSION:3.0\r\nFN;CHARSET=UTF-8:Asha Rao\r\nEMAIL;TYPE=INTERNET:asha@icloud.com\r\nEND:VCARD\r\nBEGIN:BENV\r\nBEGIN:BBODY\r\nBEGIN:MSG\r\nok\r\nEND:MSG\r\n",
        );
        assert_eq!(iphone.from, "asha@icloud.com");
        assert_eq!(iphone.from_name, "Asha Rao");
    }

    /// Requests after connect carry the connection id where OBEX puts headers: for SETPATH,
    /// after its flags and constants. Ahead of them, the iPhone answered Bad Request (17 Dec,
    /// proven on a real iPhone 13).
    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn setpath_keeps_its_flags_before_the_connection_id() {
        struct Fake(Vec<Vec<u8>>);
        impl Link for Fake {
            async fn exchange(&mut self, packet: Vec<u8>) -> std::io::Result<Vec<u8>> {
                let first = self.0.is_empty();
                self.0.push(packet);
                Ok(if first {
                    vec![0xA0, 0, 12, 0x10, 0, 0x0f, 0xa0, 0xCB, 1, 2, 3, 4]
                } else {
                    vec![0xA0, 0, 3]
                })
            }
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let c = rt.block_on(Client::connect(Fake(Vec::new()))).unwrap();
        let sent = &c.link.0;
        assert_eq!(sent.len(), 4);
        for p in &sent[1..] {
            assert_eq!(&p[..10], &[0x85, p[1], p[2], 0x02, 0x00, 0xCB, 1, 2, 3, 4]);
        }
        assert_eq!(c.most, 0x0fa0);
    }

    /// Headers as OBEX packs them: text in UTF-16BE with its null, and a response's headers
    /// read back by kind, the connection id included.
    #[test]
    fn obex_packets_are_packed_and_read_by_the_spec() {
        let p = Packet::new(SETPATH).bytes(&[2, 0]).text(NAME, "msg").done();
        assert_eq!(
            p,
            [0x85, 0, 16, 2, 0, 0x01, 0, 11, 0, b'm', 0, b's', 0, b'g', 0, 0]
        );
        let root = Packet::new(SETPATH).bytes(&[2, 0]).text(NAME, "").done();
        assert_eq!(root, [0x85, 0, 8, 2, 0, 0x01, 0, 3]);
        let r = parse(&[0xA0, 0, 12, 0x10, 0, 0x04, 0, 0xCB, 0, 0, 0, 7], true).unwrap();
        assert_eq!((r.code, r.most), (SUCCESS, Some(0x400)));
        assert_eq!(r.header(CONNECTION_ID), Some(&[0, 0, 0, 7][..]));
    }
}
