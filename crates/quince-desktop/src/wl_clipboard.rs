//! The desktop's clipboard on Wayland, read and written with no window of ours focused: through
//! the clipboard-manager protocol (data-control), which Wayland keeps for clipboard managers. A
//! focused window's own clipboard (GTK's, clipboard.rs) sees nothing while Skykeep sits in the
//! tray, and cannot set one either. Both versions of the protocol are spoken: `ext-data-control`
//! (the standard one: KDE, Hyprland, Sway, niri, cosmic) and wlr's older one before it. GNOME
//! offers neither; there [`watch`] and [`set_text`] say so by answering false.
//!
//! A copy a password manager marks as a password (`x-kde-passwordManagerHint`, KeePassXC and
//! the rest) is never read.

use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;

/// Text, in the order apps prefer to be asked for it.
const TEXT: [&str; 5] = [
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "TEXT",
    "STRING",
];
/// What a password manager adds to a copy of a password.
const SECRET: &str = "x-kde-passwordManagerHint";
/// The most text read from one copy.
const MOST: usize = 1 << 20;
/// How long a copying app may take to hand its text over.
const WAIT_MS: i32 = 1500;

/// Told each text copied on this desktop, from now on. False when this desktop offers no way to
/// watch it (not Wayland, or GNOME's).
pub fn watch(on_text: impl Fn(String) + Send + Sync + 'static) -> bool {
    if !offered() {
        return false;
    }
    let on_text: Arc<dyn Fn(String) + Send + Sync> = Arc::new(on_text);
    std::thread::Builder::new()
        .name("clipboard watch".into())
        .spawn(move || {
            if !ext::watch(&on_text) {
                wlr::watch(&on_text);
            }
        })
        .is_ok()
}

/// `text` on the clipboard, kept there until something else is copied. False where this
/// desktop offers no way to set it without a focused window.
pub fn set_text(text: String) -> bool {
    if !offered() {
        return false;
    }
    std::thread::Builder::new()
        .name("clipboard source".into())
        .spawn(move || {
            if !ext::serve(&text) {
                wlr::serve(&text);
            }
        })
        .is_ok()
}

/// Whether this session's compositor offers either version, asked once.
pub fn offered() -> bool {
    static OFFERED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFFERED.get_or_init(|| {
        std::env::var_os("WAYLAND_DISPLAY").is_some() && (ext::offered() || wlr::offered())
    })
}

/// A pipe, both ends closed on exec.
fn pipe() -> Option<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` is two ints, as pipe2 asks; each fd it fills is ours alone from here.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return None;
    }
    // SAFETY: both were just made by pipe2 and are owned by nothing else.
    Some(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// All a copying app writes, up to `MOST`, waiting no more than `WAIT_MS` at a time: an app that
/// never closes its end cannot hold the watch up.
fn read_all(fd: OwnedFd) -> Option<Vec<u8>> {
    let mut file = std::fs::File::from(fd);
    let mut out = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let mut p = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for a file we hold open.
        if unsafe { libc::poll(&mut p, 1, WAIT_MS) } <= 0 {
            return None;
        }
        match file.read(&mut buf) {
            Ok(0) => return Some(out),
            Ok(n) if out.len() + n <= MOST => out.extend_from_slice(&buf[..n]),
            Ok(_) => return None,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

/// One version of the protocol: its four interfaces, the same in both but for their names.
macro_rules! data_control {
    ($family:ident, $version:literal, $($proto:ident)::+, $mgr:ident :: $Mgr:ident, $dev:ident :: $Dev:ident,
     $off:ident :: $Off:ident, $src:ident :: $Src:ident) => {
        mod $family {
            use super::{pipe, read_all, SECRET, TEXT};
            use std::collections::HashMap;
            use std::os::fd::AsFd as _;
            use std::sync::Arc;
            use wayland_client::backend::ObjectId;
            use wayland_client::globals::{registry_queue_init, GlobalListContents};
            use wayland_client::protocol::{wl_registry::WlRegistry, wl_seat::WlSeat};
            use wayland_client::{
                delegate_noop, event_created_child, Connection, Dispatch, EventQueue, Proxy,
                QueueHandle,
            };
            use $($proto)::+::{$dev::{self, $Dev}, $mgr::$Mgr, $off::{self, $Off}, $src::{self, $Src}};

            /// The seat's clipboard device, on a connection of its own.
            fn open<S>() -> Option<(Connection, EventQueue<S>, $Mgr, $Dev)>
            where
                S: Dispatch<WlRegistry, GlobalListContents>
                    + Dispatch<WlSeat, ()>
                    + Dispatch<$Mgr, ()>
                    + Dispatch<$Dev, ()>
                    + 'static,
            {
                let conn = Connection::connect_to_env().ok()?;
                let (globals, queue) = registry_queue_init::<S>(&conn).ok()?;
                let qh = queue.handle();
                let manager: $Mgr = globals.bind(&qh, 1..=$version, ()).ok()?;
                let seat: WlSeat = globals.bind(&qh, 1..=7, ()).ok()?;
                let device = manager.get_data_device(&seat, &qh, ());
                Some((conn, queue, manager, device))
            }

            pub(super) fn offered() -> bool {
                open::<Serve>().is_some()
            }

            /// Watching: each offer and what it can be had as, until it is the clipboard.
            pub(super) struct Watch {
                offers: HashMap<ObjectId, ($Off, Vec<String>)>,
                on_text: Arc<dyn Fn(String) + Send + Sync>,
                conn: Connection,
                ended: bool,
            }

            impl Watch {
                fn take(&mut self, offer: Option<$Off>) -> Option<($Off, Vec<String>)> {
                    offer.and_then(|o| self.offers.remove(&o.id()))
                }
                fn read(&self, offer: &$Off, mimes: &[String]) {
                    if mimes.iter().any(|m| m == SECRET) {
                        return;
                    }
                    let Some(mime) = TEXT.iter().find(|t| mimes.iter().any(|m| m == *t)) else {
                        return;
                    };
                    let Some((r, w)) = pipe() else { return };
                    offer.receive((*mime).to_string(), w.as_fd());
                    drop(w);
                    if self.conn.flush().is_err() {
                        return;
                    }
                    if let Some(bytes) = read_all(r) {
                        let text = String::from_utf8_lossy(&bytes).into_owned();
                        if !text.trim().is_empty() {
                            (self.on_text)(text);
                        }
                    }
                }
            }

            pub(super) fn watch(on_text: &Arc<dyn Fn(String) + Send + Sync>) -> bool {
                let Some((conn, mut queue, _manager, _device)) = open::<Watch>() else {
                    return false;
                };
                // The clipboard as it is now arrives first: not a copy made, so not told.
                let mut state = Watch {
                    offers: HashMap::new(),
                    on_text: Arc::new(|_| {}),
                    conn,
                    ended: false,
                };
                let _ = queue.roundtrip(&mut state);
                state.on_text = Arc::clone(on_text);
                while !state.ended && queue.blocking_dispatch(&mut state).is_ok() {}
                true
            }

            impl Dispatch<$Dev, ()> for Watch {
                fn event(
                    state: &mut Self,
                    _: &$Dev,
                    event: $dev::Event,
                    _: &(),
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                    match event {
                        $dev::Event::DataOffer { id } => {
                            state.offers.insert(id.id(), (id, Vec::new()));
                        }
                        $dev::Event::Selection { id } => {
                            if let Some((offer, mimes)) = state.take(id) {
                                state.read(&offer, &mimes);
                                offer.destroy();
                            }
                        }
                        $dev::Event::PrimarySelection { id } => {
                            if let Some((offer, _)) = state.take(id) {
                                offer.destroy();
                            }
                        }
                        $dev::Event::Finished => state.ended = true,
                        _ => {}
                    }
                }
                event_created_child!(Watch, $Dev, [$dev::EVT_DATA_OFFER_OPCODE => ($Off, ())]);
            }

            impl Dispatch<$Off, ()> for Watch {
                fn event(
                    state: &mut Self,
                    offer: &$Off,
                    event: $off::Event,
                    _: &(),
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                    if let $off::Event::Offer { mime_type } = event {
                        if let Some((_, mimes)) = state.offers.get_mut(&offer.id()) {
                            mimes.push(mime_type);
                        }
                    }
                }
            }

            impl Dispatch<WlRegistry, GlobalListContents> for Watch {
                fn event(
                    _: &mut Self,
                    _: &WlRegistry,
                    _: wayland_client::protocol::wl_registry::Event,
                    _: &GlobalListContents,
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                }
            }
            delegate_noop!(Watch: ignore WlSeat);
            delegate_noop!(Watch: $Mgr);

            /// Serving one text as the clipboard until something else is copied.
            pub(super) struct Serve {
                text: Vec<u8>,
                replaced: bool,
            }

            pub(super) fn serve(text: &str) -> bool {
                let Some((_conn, mut queue, manager, device)) = open::<Serve>() else {
                    return false;
                };
                let mut state = Serve {
                    text: text.as_bytes().to_vec(),
                    replaced: false,
                };
                let source = manager.create_data_source(&queue.handle(), ());
                for mime in TEXT {
                    source.offer(mime.to_string());
                }
                device.set_selection(Some(&source));
                while !state.replaced && queue.blocking_dispatch(&mut state).is_ok() {}
                source.destroy();
                device.destroy();
                true
            }

            impl Dispatch<$Src, ()> for Serve {
                fn event(
                    state: &mut Self,
                    _: &$Src,
                    event: $src::Event,
                    _: &(),
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                    match event {
                        $src::Event::Send { fd, .. } => {
                            use std::io::Write as _;
                            let _ = std::fs::File::from(fd).write_all(&state.text);
                        }
                        $src::Event::Cancelled => state.replaced = true,
                        _ => {}
                    }
                }
            }

            impl Dispatch<$Dev, ()> for Serve {
                fn event(
                    _: &mut Self,
                    _: &$Dev,
                    event: $dev::Event,
                    _: &(),
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                    // Offers of what others copy are not wanted here.
                    match event {
                        $dev::Event::Selection { id: Some(o) }
                        | $dev::Event::PrimarySelection { id: Some(o) } => o.destroy(),
                        _ => {}
                    }
                }
                event_created_child!(Serve, $Dev, [$dev::EVT_DATA_OFFER_OPCODE => ($Off, ())]);
            }

            impl Dispatch<WlRegistry, GlobalListContents> for Serve {
                fn event(
                    _: &mut Self,
                    _: &WlRegistry,
                    _: wayland_client::protocol::wl_registry::Event,
                    _: &GlobalListContents,
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                }
            }
            delegate_noop!(Serve: ignore WlSeat);
            delegate_noop!(Serve: $Mgr);
            delegate_noop!(Serve: ignore $Off);
        }
    };
}

data_control!(
    ext,
    1,
    wayland_protocols::ext::data_control::v1::client,
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_device_v1::ExtDataControlDeviceV1,
    ext_data_control_offer_v1::ExtDataControlOfferV1,
    ext_data_control_source_v1::ExtDataControlSourceV1
);
data_control!(
    wlr,
    2,
    wayland_protocols_wlr::data_control::v1::client,
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
    zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
    zwlr_data_control_source_v1::ZwlrDataControlSourceV1
);
