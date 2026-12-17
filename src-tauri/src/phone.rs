//! The iPhone on this computer (crates/quince-phone): its notifications shown as this desktop's
//! own, as a Mac shows an iPhone's — with the iPhone's own buttons (Answer, Decline, Clear), a
//! Copy button for a one-time code that also clears it on the iPhone, and taken away here when
//! they go from the iPhone. Nothing is installed on the iPhone. Off until the person turns it on
//! (Settings), kept on across restarts.
//!
//! Linux (BlueZ, proven on a real iPhone on 16 Dec 2026) and Windows (WinRT, the iPhone paired in
//! Windows' own Settings). What a notification says and which buttons it has is decided once,
//! here; only showing it, taking it away and copying a code differ by system (`desk`).

use crate::Data;
use serde::Serialize;
use tauri::{AppHandle, Emitter, State};

/// Whether it is on, kept in the library's app state.
const ENABLED: &str = "settings.phone";

/// What the window shows of the iPhone.
#[derive(Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PhoneView {
    /// Built for this system.
    pub supported: bool,
    pub enabled: bool,
    /// noBluetooth · notPaired · pairing · away · connecting · needsSharing · live · recovering
    pub status: String,
    pub name: Option<String>,
    pub battery: Option<u8>,
    /// While pairing: the code to compare with the iPhone's.
    pub code: Option<String>,
    /// Installed as a Snap: Bluetooth is a permission connected once by hand
    /// (`snap connect skykeep:bluez`), and the window says so where it would say "off".
    pub snap: bool,
    /// Copy and paste with the iPhone through iCloud (phone_clipboard.rs) is on.
    pub clipboard: bool,
    /// This computer can see what is copied on it with no window focused: copies go to the
    /// iPhone. Without it (GNOME), only the iPhone's copies come here.
    pub clipboard_sends: bool,
    /// What notifications say is shown (Show Previews); off, only the app's name.
    pub previews: bool,
    /// Files from the iPhone through iCloud Drive (phone_inbox.rs) are taken.
    pub inbox: bool,
    /// The folder in iCloud Drive they are saved into on the iPhone: "To <this computer>".
    pub inbox_folder: String,
}

/// A press on an iPhone notification's button, handed over on a command line (Windows: a toast's
/// button opens `skykeep-alert:phone?k=…&a=…`, which reaches the copy running).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub key: u64,
    /// pos · neg · copy
    pub action: String,
    pub code: Option<String>,
}

/// A press on an iPhone notification's button, from a command line.
pub fn asked(args: &[String]) -> Option<Asked> {
    let prefix = format!("{}:phone?", crate::alerts::SCHEME);
    args.iter().skip(1).find_map(|a| {
        let query = a
            .get(..prefix.len())
            .filter(|p| p.eq_ignore_ascii_case(&prefix))
            .and_then(|_| a.get(prefix.len()..))?;
        let (mut key, mut action, mut code) = (None, None, None);
        for pair in query.split('&') {
            match pair.split_once('=') {
                Some(("k", v)) => key = u64::from_str_radix(v, 16).ok(),
                Some(("a", v)) if matches!(v, "pos" | "neg" | "copy" | "reply") => {
                    action = Some(v.to_string())
                }
                Some(("x", v)) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => {
                    code = Some(v.to_string());
                }
                _ => {}
            }
        }
        Some(Asked {
            key: key?,
            action: action?,
            code,
        })
    })
}

/// Play, pause, next… sent to the iPhone's player (the desktop's media keys and widgets, through
/// phone_media.rs, phone_media_win.rs).
pub fn media(remote: quince_phone::ams::Remote) {
    #[cfg(any(target_os = "linux", windows))]
    imp::send(quince_phone::Command::Media(remote));
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = remote;
}

/// Text on this computer's clipboard (phone_clipboard.rs: what the iPhone copied).
#[cfg(any(target_os = "linux", windows))]
pub fn copy_text(app: &AppHandle, text: String) {
    desk::copy(app, text);
}

/// A press handed over: acted on, as the same press on Linux would be.
pub fn on_asked(app: &AppHandle, asked: Asked) {
    #[cfg(any(target_os = "linux", windows))]
    imp::answer(app, asked.key, &asked.action, asked.code);
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = (app, asked);
}

#[cfg(any(target_os = "linux", windows))]
mod imp {
    use super::{PhoneView, ENABLED};
    use crate::{words, Data};
    use quince_phone::{Action, Command, Event, Notification, Status, Update};
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use tauri::{AppHandle, Emitter, Manager};
    use tokio::sync::mpsc;

    /// How long a new app's first notification waits for the app's icon.
    const ICON_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

    struct Running {
        commands: mpsc::UnboundedSender<Command>,
        view: PhoneView,
        /// How each iPhone notification shown here was shown, to take it away.
        shown: HashMap<u64, super::desk::Shown>,
    }

    fn running() -> &'static Mutex<Option<Running>> {
        static R: OnceLock<Mutex<Option<Running>>> = OnceLock::new();
        R.get_or_init(|| Mutex::new(None))
    }

    pub fn view() -> PhoneView {
        let r = running().lock().unwrap_or_else(|e| e.into_inner());
        let mut v = r.as_ref().map_or_else(
            || PhoneView {
                supported: true,
                ..PhoneView::default()
            },
            |r| r.view.clone(),
        );
        v.snap = std::env::var_os("SNAP_NAME").is_some();
        v.clipboard = crate::phone_clipboard::is_on();
        v.clipboard_sends = crate::phone_clipboard::watchable();
        v.inbox = crate::phone_inbox::is_on();
        v.previews = super::previews();
        v.inbox_folder = crate::phone_inbox::folder_name();
        v
    }

    fn tell(app: &AppHandle) {
        let _ = app.emit("quince://phone", view());
        // The tray's iPhone line, laid out again only when what it says changed.
        static SAID: Mutex<Option<String>> = Mutex::new(None);
        let line = super::tray_line();
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if *said != line {
            *said = line;
            let app = app.clone();
            tauri::async_runtime::spawn(async move { crate::refresh_tray(&app).await });
        }
    }

    pub fn send(c: Command) {
        if let Some(r) = running().lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = r.commands.send(c);
        }
    }

    /// Started (when on and not already running).
    pub fn start(app: &AppHandle) {
        let (ctx, crx) = mpsc::unbounded_channel();
        let (etx, mut erx) = mpsc::unbounded_channel();
        {
            let mut r = running().lock().unwrap_or_else(|e| e.into_inner());
            if r.is_some() {
                return;
            }
            *r = Some(Running {
                commands: ctx,
                view: PhoneView {
                    supported: true,
                    enabled: true,
                    status: "away".into(),
                    ..PhoneView::default()
                },
                shown: HashMap::new(),
            });
        }
        // BlueZ's side runs on the app's runtime. WinRT's futures stay on one thread: Windows'
        // side gets a thread and a runtime of its own.
        #[cfg(target_os = "linux")]
        tauri::async_runtime::spawn(quince_phone::run(crx, etx));
        #[cfg(windows)]
        std::thread::spawn(move || {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                rt.block_on(quince_phone::run(crx, etx));
            }
        });
        let events_app = app.clone();
        tauri::async_runtime::spawn(async move {
            while let Some(e) = erx.recv().await {
                if let Event::Update(Update::Posted(n) | Update::Changed(n)) = &e {
                    if alerted_here(&events_app, &n.app_id).await {
                        continue;
                    }
                    // A new app's first notification waits a moment for its icon; from then on
                    // it is here at once. One that takes longer is shown without, and the
                    // fetch carries on for the next.
                    let (icon_app, app_id) = (events_app.clone(), n.app_id.clone());
                    let sender = has_sender(n).then(|| n.title.clone());
                    let fetch = tauri::async_runtime::spawn(async move {
                        let icon = crate::phone_icons::ensure(&icon_app, &app_id);
                        let face = async {
                            if let Some(name) = sender {
                                ensure_face(&icon_app, &name).await;
                            }
                        };
                        tokio::join!(icon, face);
                    });
                    let _ = tokio::time::timeout(ICON_WAIT, fetch).await;
                    // Turned off in Settings › iPhone; a new app is listed there, icon and all.
                    if !super::let_through(&events_app, &n.app_id, n.app_name.as_deref()).await {
                        continue;
                    }
                }
                on_event(&events_app, e);
            }
        });
        tell(app);
    }

    pub fn stop(app: &AppHandle) {
        let taken = running().lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(r) = taken {
            let _ = r.commands.send(Command::Stop);
            for shown in r.shown.values() {
                super::desk::close(app, shown);
            }
            #[cfg(target_os = "linux")]
            crate::phone_media::show(app, Default::default());
            #[cfg(windows)]
            crate::phone_media_win::show(app, Default::default());
        }
        tell(app);
    }

    fn take_shown(key: u64) -> Option<super::desk::Shown> {
        running()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .and_then(|r| r.shown.remove(&key))
    }

    fn on_event(app: &AppHandle, e: Event) {
        let mut changed = true;
        {
            let mut guard = running().lock().unwrap_or_else(|e| e.into_inner());
            let Some(r) = guard.as_mut() else { return };
            match &e {
                Event::Status(s) => {
                    r.view.status = status_word(s).into();
                    if *s != Status::Pairing {
                        r.view.code = None;
                    }
                }
                Event::Named(name) => r.view.name = Some(name.clone()),
                Event::Battery(level) => r.view.battery = Some(*level),
                Event::PairingCode(code) => r.view.code = Some(code.clone()),
                Event::Media(_) | Event::Update(_) => changed = false,
            }
        }
        match e {
            Event::Update(Update::Posted(n)) => show(app, &n),
            Event::Update(Update::Changed(n)) => {
                if let Some(old) = take_shown(n.key) {
                    super::desk::close(app, &old);
                }
                show(app, &n);
            }
            Event::Update(Update::Removed { key }) => {
                if let Some(old) = take_shown(key) {
                    super::desk::close(app, &old);
                }
            }
            // Said nowhere else: a button that did nothing on the iPhone has to show up somewhere.
            Event::Update(Update::ActionRefused { why, .. }) => {
                eprintln!("iPhone: refused a notification's action: {why}");
            }
            // What the iPhone plays, on the desktop's own media controls.
            #[cfg(target_os = "linux")]
            Event::Media(playing) => {
                crate::phone_media::show(app, playing);
            }
            #[cfg(windows)]
            Event::Media(playing) => {
                crate::phone_media_win::show(app, playing);
            }
            _ => {}
        }
        if changed {
            tell(app);
        }
    }

    fn status_word(s: &Status) -> &'static str {
        match s {
            Status::NoBluetooth => "noBluetooth",
            Status::NotPaired => "notPaired",
            Status::Pairing => "pairing",
            Status::Away => "away",
            Status::Connecting => "connecting",
            Status::NeedsSharing => "needsSharing",
            Status::Live => "live",
            Status::Recovering => "recovering",
        }
    }

    /// How an iPhone notification looks here, the same on every system: from its app, its
    /// title and words, then Copy for a one-time code and the iPhone's own buttons.
    pub struct Look {
        pub key: u64,
        pub app: String,
        pub summary: String,
        pub body: String,
        pub code: Option<String>,
        /// (pos · neg · copy, label)
        pub buttons: Vec<(&'static str, String)>,
        pub call: bool,
        pub silent: bool,
        /// The app's own icon, from the App Store (phone_icons.rs), once fetched.
        pub icon: Option<std::path::PathBuf>,
        /// The sender's or caller's face, from iCloud Contacts.
        pub face: Option<std::path::PathBuf>,
    }

    /// A message or a call: its title is the person it is from, as the iPhone names them.
    fn has_sender(n: &Notification) -> bool {
        // Incoming call, missed call, voicemail, social (ANCS's CategoryID).
        matches!(n.category.0, 1..=4) && !n.title.is_empty()
    }

    /// How long a face found for a name is used before it is looked for again: a new picture,
    /// or a contact renamed, shows within a day.
    const FACE_FRESH: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

    fn face_path(app: &AppHandle, name: &str) -> Option<std::path::PathBuf> {
        use std::hash::{Hash, Hasher};
        let folded = name
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        folded.hash(&mut h);
        let dir = app.path().app_cache_dir().ok()?.join("iphone-faces");
        Some(dir.join(format!("{:016x}", h.finish())))
    }

    /// The face of the one contact with this exact name, kept where `face_path` says; none
    /// kept when no one (or more than one person) has it.
    async fn ensure_face(app: &AppHandle, name: &str) {
        let Some(path) = face_path(app, name) else {
            return;
        };
        let fresh = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age < FACE_FRESH);
        if fresh {
            return;
        }
        let owned = name.to_string();
        let guid = app
            .state::<Data>()
            .0
            .read(move |l| l.contact_named(&owned))
            .await
            .ok()
            .flatten();
        let Some(guid) = guid else {
            let _ = tokio::fs::remove_file(&path).await;
            return;
        };
        let Ok(photo) = crate::contact_photo(app, &guid).await else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = tokio::fs::create_dir_all(dir).await;
        }
        let part = path.with_extension("part");
        if tokio::fs::write(&part, &photo.bytes).await.is_ok() {
            let _ = tokio::fs::rename(&part, &path).await;
        }
    }

    fn look(app_handle: &AppHandle, n: &Notification) -> Look {
        let app = n.app_name.clone().unwrap_or_else(|| n.app_id.clone());
        let body = [n.subtitle.as_str(), n.message.as_str()]
            .iter()
            .filter(|s| !s.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join("\n");
        let summary = if n.title.is_empty() {
            app.clone()
        } else {
            n.title.clone()
        };
        let code = quince_phone::one_time_code(&body);
        // Show Previews off: the app's name and "Notification", as an iPhone's locked screen
        // shows it; a code is still one press away, without its digits on the button.
        let shown = super::previews();
        let (summary, body) = if shown {
            (summary, body)
        } else {
            (app.clone(), words::NOTIFICATION.get().to_string())
        };
        let mut buttons = Vec::new();
        if let Some(c) = code.as_deref() {
            buttons.push((
                "copy",
                if shown {
                    words::COPY_CODE.get().replace("{code}", c)
                } else {
                    words::COPY_CODE_HIDDEN.get().to_string()
                },
            ));
        }
        // A message, answered from here as a Mac answers it (Message Access Profile).
        if n.app_id == "com.apple.MobileSMS" && has_sender(n) && !n.is_call() {
            buttons.push(("reply", words::REPLY.get().to_string()));
        }
        if let Some(label) = n.positive.clone() {
            buttons.push(("pos", label));
        }
        if let Some(label) = n.negative.clone() {
            buttons.push(("neg", label));
        }
        Look {
            key: n.key,
            app,
            summary,
            body,
            code,
            buttons,
            call: n.is_call(),
            silent: n.silent,
            icon: crate::phone_icons::cached(app_handle, &n.app_id),
            face: (shown && has_sender(n))
                .then(|| face_path(app_handle, &n.title))
                .flatten()
                .filter(|p| p.is_file()),
        }
    }

    /// A message a reply can be written to: who it is from and what it said, as the iPhone
    /// showed it, kept by its notification's key for the Reply window.
    #[derive(Clone)]
    pub struct Replyable {
        pub from: String,
        pub said: String,
        pub face: Option<std::path::PathBuf>,
    }

    fn replyable() -> &'static Mutex<Vec<(u64, Replyable)>> {
        static R: OnceLock<Mutex<Vec<(u64, Replyable)>>> = OnceLock::new();
        R.get_or_init(|| Mutex::new(Vec::new()))
    }

    pub fn reply_to(key: u64) -> Option<Replyable> {
        replyable()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, r)| r.clone())
    }

    /// `text` sent from the iPhone in reply to the message shown under `key`; once sent, the
    /// notification is cleared there and here, as answering it on a Mac does.
    pub async fn send_reply(key: u64, text: String) -> Result<(), String> {
        let to = reply_to(key).ok_or("gone")?;
        let (done, answer) = tokio::sync::oneshot::channel();
        if running()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
        {
            return Err("off".into());
        }
        send(Command::Reply {
            from: to.from,
            said: to.said,
            text,
            done,
        });
        // Past every wait the Bluetooth side has of its own (connect, folders, listing, and the
        // iPhone's minute to answer a message it is sending): a reply is never said to have
        // failed while it may still go.
        let sent = tokio::time::timeout(std::time::Duration::from_secs(300), answer)
            .await
            .map_err(|_| "maybeSent".to_string())?
            .map_err(|_| "off".to_string())?;
        if sent.is_ok() {
            send(Command::Act {
                key,
                action: Action::Negative,
            });
        }
        sent
    }

    fn show(app: &AppHandle, n: &Notification) {
        let look = look(app, n);
        if look.buttons.iter().any(|(k, _)| *k == "reply") {
            let mut r = replyable().lock().unwrap_or_else(|e| e.into_inner());
            r.retain(|(k, _)| *k != look.key);
            r.push((
                look.key,
                Replyable {
                    from: n.title.clone(),
                    said: n.message.clone(),
                    face: look.face.clone(),
                },
            ));
            let over = r.len().saturating_sub(32);
            r.drain(..over);
        }
        if let Some(shown) = super::desk::show(app, &look) {
            if let Some(r) = running().lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                r.shown.insert(look.key, shown);
            }
        }
    }

    /// A button pressed: the iPhone's own action, or the code copied and then cleared there, as
    /// a code is done with once it is used.
    pub fn answer(app: &AppHandle, key: u64, action: &str, code: Option<String>) {
        match action {
            "pos" => send(Command::Act {
                key,
                action: Action::Positive,
            }),
            "neg" => send(Command::Act {
                key,
                action: Action::Negative,
            }),
            "reply" => crate::phone_reply::open(app, key),
            "copy" => {
                if let Some(code) = code {
                    super::desk::copy(app, code);
                }
                send(Command::Act {
                    key,
                    action: Action::Negative,
                });
            }
            _ => {}
        }
    }

    /// Skykeep rings this app's alerts itself, from iCloud: its Reminders or Calendar alerts on,
    /// and that app synced. Its iPhone copy is then left out, as a Mac shows an app's own
    /// notification and not the iPhone's copy of it; without this, one reminder rang twice.
    async fn alerted_here(app: &AppHandle, app_id: &str) -> bool {
        let (setting, service) = match app_id {
            "com.apple.reminders" => (crate::alerts::REMINDER_ALERTS, "reminders"),
            "com.apple.mobilecal" => (crate::alerts::EVENT_ALERTS, "calendar"),
            _ => return false,
        };
        let data = app.state::<Data>();
        let l = data.0.lock().await;
        crate::alerts::allowed(&l, setting)
            && l.sync_health().ok().is_some_and(|h| {
                h.iter()
                    .any(|s| s.service == service && s.last_synced_at.is_some())
            })
    }

    /// On at start when it was on before.
    pub async fn resume(app: &AppHandle) {
        let on = {
            let data = app.state::<Data>();
            let l = data.0.lock().await;
            l.state(ENABLED).ok().flatten().as_deref() == Some("1")
        };
        if on {
            start(app);
        }
    }
}

/// Linux: desktop notifications over the session bus (crates/quince-desktop notices.rs), and the
/// clipboard through GTK.
#[cfg(target_os = "linux")]
mod desk {
    use super::imp::Look;
    use crate::notices;
    use tauri::AppHandle;

    /// The notification's id, and the server that gave it.
    pub type Shown = (u32, String);

    pub fn show(app: &AppHandle, look: &Look) -> Option<Shown> {
        let actions: Vec<(&str, &str)> =
            look.buttons.iter().map(|(k, l)| (*k, l.as_str())).collect();
        let notice = notices::Notice {
            app_name: &look.app,
            summary: &look.summary,
            body: &look.body,
            icon: look
                .icon
                .as_deref()
                .and_then(std::path::Path::to_str)
                .unwrap_or("phone"),
            actions,
            category: look.call.then_some("call.incoming"),
            desktop_entry: None,
            sound: if look.silent {
                notices::Sound::PlayedHere
            } else {
                notices::Sound::Default
            },
            // A call stays until it is answered or declined, here or on the iPhone.
            resident: look.call,
            // Dismissed here, it is dismissed on the iPhone too — a call's excepted, as closing
            // its notice must never decline the call.
            hears_dismissal: !look.call && look.buttons.iter().any(|(k, _)| *k == "neg"),
            image: look.face.as_deref().and_then(std::path::Path::to_str),
        };
        let (key, code, app) = (look.key, look.code.clone(), app.clone());
        // Dismissing is the iPhone's own Clear: only for a notification that has one.
        let clears = look.buttons.iter().any(|(k, _)| *k == "neg");
        let id = notices::show(&notice, move |action| {
            let action = match action {
                notices::DISMISSED if clears => "neg",
                notices::DISMISSED => return,
                other => other,
            };
            super::imp::answer(&app, key, action, code);
        })?;
        Some((id, notices::server()?))
    }

    pub fn close(_: &AppHandle, shown: &Shown) {
        notices::close(shown.0, &shown.1);
    }

    /// Text on the desktop's clipboard, through GTK on its own thread (Wayland and X11 alike).
    pub fn copy(app: &AppHandle, text: String) {
        // With no window of ours focused, Wayland takes a clipboard only from a clipboard
        // manager's protocol (wl_clipboard.rs); GTK's is for X11 and GNOME.
        if quince_desktop::wl_clipboard::set_text(text.clone()) {
            return;
        }
        let _ = app.run_on_main_thread(move || {
            gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD).set_text(&text);
        });
    }
}

/// Windows: toasts through Windows' own API, tagged so each is taken back when it goes from the
/// iPhone; a button opens `skykeep-alert:phone?…`, which reaches the copy running (`asked`).
#[cfg(windows)]
mod desk {
    use super::imp::Look;
    use tauri::AppHandle;
    use windows::core::HSTRING;
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};

    const GROUP: &str = "iphone";

    /// The toast's tag: the notification's key.
    pub type Shown = String;

    fn attr(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    }

    fn xml(look: &Look) -> String {
        let scheme = crate::alerts::SCHEME;
        let mut actions = String::new();
        for (action, label) in &look.buttons {
            let code = match (*action, look.code.as_deref()) {
                ("copy", Some(c)) => format!("&amp;x={c}"),
                _ => String::new(),
            };
            actions.push_str(&format!(
                r#"<action content="{}" activationType="protocol" arguments="{scheme}:phone?k={:x}&amp;a={action}{code}"/>"#,
                attr(label),
                look.key
            ));
        }
        format!(
            r#"<toast{}><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text><text placement="attribution">{}</text>{}</binding></visual>{}<actions>{actions}</actions></toast>"#,
            if look.call {
                r#" scenario="incomingCall""#
            } else {
                ""
            },
            attr(&look.summary),
            attr(&look.body),
            attr(&look.app),
            // The app's own icon in the toast's corner, where an app's logo goes.
            // A person's face, round as Windows draws people; else the app's own icon.
            look.face
                .as_deref()
                .map(|p| (p, r#" hint-crop="circle""#))
                .or_else(|| look.icon.as_deref().map(|p| (p, "")))
                .and_then(|(p, crop)| p.to_str().map(|p| (p, crop)))
                .map(|(p, crop)| format!(
                    r#"<image placement="appLogoOverride" src="file:///{}"{crop}/>"#,
                    attr(&p.replace('\\', "/"))
                ))
                .unwrap_or_default(),
            if look.silent {
                r#"<audio silent="true"/>"#
            } else {
                ""
            },
        )
    }

    pub fn show(app: &AppHandle, look: &Look) -> Option<Shown> {
        let id = crate::taskbar::own_id(&app.config().identifier);
        let tag = format!("{:x}", look.key);
        let shown = (|| -> windows::core::Result<()> {
            let doc = XmlDocument::new()?;
            doc.LoadXml(&HSTRING::from(xml(look)))?;
            let toast = ToastNotification::CreateToastNotification(&doc)?;
            toast.SetTag(&HSTRING::from(tag.as_str()))?;
            toast.SetGroup(&HSTRING::from(GROUP))?;
            ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(id))?.Show(&toast)
        })();
        shown.ok().map(|()| tag)
    }

    pub fn close(app: &AppHandle, tag: &Shown) {
        let id = crate::taskbar::own_id(&app.config().identifier);
        if let Ok(history) = ToastNotificationManager::History() {
            let _ = history.RemoveGroupedTagWithId(
                &HSTRING::from(tag.as_str()),
                &HSTRING::from(GROUP),
                &HSTRING::from(id),
            );
        }
    }

    /// Text on the clipboard (Unicode text), held open for a moment while another app has it.
    pub fn copy(_: &AppHandle, text: String) {
        use windows::Win32::Foundation::{GlobalFree, HANDLE};
        use windows::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows::Win32::System::Memory::{
            GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
        };
        use windows::Win32::System::Ole::CF_UNICODETEXT;
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = wide.len() * 2;
        // SAFETY: the clipboard calls in their documented order (open, empty, set, close) on this
        // thread; the block is allocated `bytes` long, locked before the copy, unlocked after,
        // and freed here only when the clipboard didn't take it.
        unsafe {
            let mut opened = false;
            for _ in 0..10 {
                if OpenClipboard(None).is_ok() {
                    opened = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            if !opened {
                return;
            }
            let _ = EmptyClipboard();
            if let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, bytes) {
                let at = GlobalLock(mem).cast::<u16>();
                if at.is_null() {
                    let _ = GlobalFree(Some(mem));
                } else {
                    std::ptr::copy_nonoverlapping(wide.as_ptr(), at, wide.len());
                    let _ = GlobalUnlock(mem);
                    if SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(mem.0))).is_err() {
                        let _ = GlobalFree(Some(mem));
                    }
                }
            }
            let _ = CloseClipboard();
        }
    }
}

/// Turned on at start when the person had it on.
pub fn resume(app: &AppHandle) {
    #[cfg(any(target_os = "linux", windows))]
    {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let hidden = {
                let data = tauri::Manager::state::<Data>(&app);
                let l = data.0.lock().await;
                l.state(PREVIEWS).ok().flatten().as_deref() == Some("0")
            };
            HIDE_PREVIEWS.store(hidden, std::sync::atomic::Ordering::Relaxed);
            imp::resume(&app).await
        });
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = app;
}

/// The iPhone in the tray's menu, as a Mac's Batteries widget shows it: its name and battery,
/// or that it is away. None while iPhone notifications are off.
pub fn tray_line() -> Option<String> {
    let view = phone_view();
    if !view.enabled || view.status == "notPaired" || view.status == "pairing" {
        return None;
    }
    let name = view.name.unwrap_or_else(|| "iPhone".into());
    Some(match (view.status.as_str(), view.battery) {
        ("live", Some(level)) => format!("{name} \u{2014} {level}%"),
        ("live" | "connecting" | "needsSharing", _) => name,
        _ => format!("{name} \u{2014} {}", crate::words::NOT_CONNECTED.get()),
    })
}

#[tauri::command]
pub fn phone_view() -> PhoneView {
    #[cfg(any(target_os = "linux", windows))]
    return imp::view();
    #[cfg(not(any(target_os = "linux", windows)))]
    PhoneView::default()
}

/// On or off, kept across restarts.
#[tauri::command]
pub async fn phone_set_enabled(
    on: bool,
    app: AppHandle,
    data: State<'_, Data>,
) -> Result<PhoneView, String> {
    {
        let mut l = data.0.lock().await;
        l.set_state(ENABLED, if on { "1" } else { "0" })
            .map_err(|e| e.to_string())?;
    }
    #[cfg(any(target_os = "linux", windows))]
    {
        if on {
            imp::start(&app);
        } else {
            imp::stop(&app);
        }
    }
    let _ = app.emit("quince://phone", phone_view());
    Ok(phone_view())
}

/// Copy and paste with the iPhone through iCloud, on or off, kept across restarts. Needs no
/// Bluetooth: it works with the notifications off.
#[tauri::command]
pub async fn phone_clipboard_set_enabled(
    on: bool,
    app: AppHandle,
    data: State<'_, Data>,
) -> Result<PhoneView, String> {
    {
        let mut l = data.0.lock().await;
        #[cfg(any(target_os = "linux", windows))]
        let key = crate::phone_clipboard::ENABLED;
        #[cfg(not(any(target_os = "linux", windows)))]
        let key = "settings.phone.clipboard";
        l.set_state(key, if on { "1" } else { "0" })
            .map_err(|e| e.to_string())?;
    }
    #[cfg(any(target_os = "linux", windows))]
    {
        if on {
            crate::phone_clipboard::start(&app);
        } else {
            crate::phone_clipboard::stop(&app);
        }
    }
    let _ = app.emit("quince://phone", phone_view());
    Ok(phone_view())
}

/// Files from the iPhone through iCloud Drive, on or off, kept across restarts. Needs no
/// Bluetooth either.
#[tauri::command]
pub async fn phone_inbox_set_enabled(
    on: bool,
    app: AppHandle,
    data: State<'_, Data>,
) -> Result<PhoneView, String> {
    {
        let mut l = data.0.lock().await;
        #[cfg(any(target_os = "linux", windows))]
        let key = crate::phone_inbox::ENABLED;
        #[cfg(not(any(target_os = "linux", windows)))]
        let key = "settings.phone.inbox";
        l.set_state(key, if on { "1" } else { "0" })
            .map_err(|e| e.to_string())?;
    }
    #[cfg(any(target_os = "linux", windows))]
    {
        if on {
            crate::phone_inbox::start(&app);
        } else {
            crate::phone_inbox::stop();
        }
    }
    let _ = app.emit("quince://phone", phone_view());
    Ok(phone_view())
}

/// The message a Reply window answers: who from, what it said, their face as a picture.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplyView {
    from: String,
    said: String,
    face: Option<String>,
}

/// What the Reply window for notification `key` (hex) answers.
#[tauri::command]
pub fn phone_reply_info(key: String) -> Result<ReplyView, String> {
    #[cfg(any(target_os = "linux", windows))]
    {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let key = u64::from_str_radix(&key, 16).map_err(|_| "gone")?;
        let r = imp::reply_to(key).ok_or("gone")?;
        let face = r
            .face
            .and_then(|p| std::fs::read(p).ok())
            .map(|b| format!("data:image/png;base64,{}", STANDARD.encode(b)));
        Ok(ReplyView {
            from: r.from,
            said: r.said,
            face,
        })
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = key;
        Err("gone".into())
    }
}

/// The reply sent from the iPhone. Errors are words the window says: notAllowed, unknownSender,
/// notPaired, off, gone, timeout, unsupported; anything else is the iPhone's own why.
#[tauri::command]
pub async fn phone_reply_send(key: String, text: String) -> Result<(), String> {
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err("empty".into());
    }
    #[cfg(any(target_os = "linux", windows))]
    {
        let key = u64::from_str_radix(&key, 16).map_err(|_| "gone")?;
        imp::send_reply(key, text).await
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = key;
        Err("unsupported".into())
    }
}

/// The Reply window, done with: closed.
#[tauri::command]
pub fn phone_reply_close(app: AppHandle) {
    if let Some(w) = tauri::Manager::get_webview_window(&app, "reply") {
        w.close().ok();
    }
}

/// Show Previews, kept in the library's app state: on unless turned off.
const PREVIEWS: &str = "settings.phone.previews";
static HIDE_PREVIEWS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether what notifications say is shown, or only the app's name (Settings › iPhone).
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn previews() -> bool {
    !HIDE_PREVIEWS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Show Previews on or off, kept across restarts: off, a notification says only which app it is
/// from ("Notification"), with no sender, face or code in it — what a shared screen shows.
#[tauri::command]
pub async fn phone_set_previews(
    on: bool,
    app: AppHandle,
    data: State<'_, Data>,
) -> Result<PhoneView, String> {
    data.0
        .lock()
        .await
        .set_state(PREVIEWS, if on { "1" } else { "0" })
        .map_err(|e| e.to_string())?;
    HIDE_PREVIEWS.store(!on, std::sync::atomic::Ordering::Relaxed);
    let _ = app.emit("quince://phone", phone_view());
    Ok(phone_view())
}

/// This computer's Bluetooth turned on (Settings › iPhone, while it is off).
#[tauri::command]
pub fn phone_bluetooth_on() {
    #[cfg(any(target_os = "linux", windows))]
    imp::send(quince_phone::Command::PowerOn);
}

/// Forget the paired iPhone: its pairing removed from this computer.
#[tauri::command]
pub fn phone_forget() {
    #[cfg(any(target_os = "linux", windows))]
    imp::send(quince_phone::Command::Forget);
}

/// Each iPhone app that has notified here, by its bundle ID: its name, and whether it may
/// notify here (Settings › iPhone, as a Mac's Notifications settings list the iPhone's apps).
const APPS: &str = "phone.apps";

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Seen {
    name: String,
    allowed: bool,
}

type SeenApps = std::collections::BTreeMap<String, Seen>;

async fn seen_apps(data: &Data) -> SeenApps {
    edit_apps(data, |_| false).await
}

/// The apps kept, changed by `edit` under one hold of the library, so a switch pressed while a
/// new app arrives is never lost; stored when `edit` says it changed them.
async fn edit_apps(data: &Data, edit: impl FnOnce(&mut SeenApps) -> bool) -> SeenApps {
    let mut l = data.0.lock().await;
    let mut apps: SeenApps = l
        .state(APPS)
        .ok()
        .flatten()
        .and_then(|k| serde_json::from_str(&k).ok())
        .unwrap_or_default();
    if edit(&mut apps) {
        if let Ok(json) = serde_json::to_string(&apps) {
            let _ = l.set_state(APPS, &json);
        }
    }
    apps
}

/// Whether an app's notification is shown here: every app may until turned off. An app seen
/// for the first time (or newly named) is kept, and Settings told.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
async fn let_through(app: &AppHandle, app_id: &str, name: Option<&str>) -> bool {
    let data = tauri::Manager::state::<Data>(app);
    let name = name.filter(|n| !n.is_empty()).unwrap_or(app_id);
    let mut new = false;
    let apps = edit_apps(&data, |apps| {
        let seen = apps.entry(app_id.to_string()).or_insert_with(|| {
            new = true;
            Seen {
                name: name.to_string(),
                allowed: true,
            }
        });
        if seen.name != name {
            seen.name = name.to_string();
            new = true;
        }
        new
    })
    .await;
    if new {
        let _ = app.emit("quince://phone-apps", ());
    }
    apps.get(app_id).is_none_or(|s| s.allowed)
}

/// An iPhone app as Settings lists it, its icon as a picture the window shows.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhoneApp {
    id: String,
    name: String,
    allowed: bool,
    icon: Option<String>,
}

async fn listed(app: &AppHandle, data: &Data) -> Vec<PhoneApp> {
    let mut list: Vec<PhoneApp> = seen_apps(data)
        .await
        .into_iter()
        .map(|(id, seen)| PhoneApp {
            icon: icon_picture(app, &id),
            id,
            name: seen.name,
            allowed: seen.allowed,
        })
        .collect();
    list.sort_by_key(|a| a.name.to_lowercase());
    list
}

fn icon_picture(app: &AppHandle, app_id: &str) -> Option<String> {
    #[cfg(any(target_os = "linux", windows))]
    {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let bytes = std::fs::read(crate::phone_icons::cached(app, app_id)?).ok()?;
        Some(format!("data:image/png;base64,{}", STANDARD.encode(bytes)))
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (app, app_id);
        None
    }
}

/// The iPhone apps that have notified here, by name.
#[tauri::command]
pub async fn phone_apps(app: AppHandle, data: State<'_, Data>) -> Result<Vec<PhoneApp>, String> {
    Ok(listed(&app, &data).await)
}

/// One iPhone app's notifications allowed here, or not.
#[tauri::command]
pub async fn phone_app_set_allowed(
    id: String,
    allowed: bool,
    app: AppHandle,
    data: State<'_, Data>,
) -> Result<Vec<PhoneApp>, String> {
    edit_apps(&data, |apps| {
        apps.get_mut(&id)
            .map(|seen| seen.allowed = allowed)
            .is_some()
    })
    .await;
    Ok(listed(&app, &data).await)
}

/// Pair an iPhone: on Linux, found while its Settings › Bluetooth is open; on Windows, through
/// Windows' own Bluetooth settings, opened for it.
#[tauri::command]
pub fn phone_pair() {
    #[cfg(any(target_os = "linux", windows))]
    imp::send(quince_phone::Command::Pair);
}

#[tauri::command]
pub fn phone_cancel_pair() {
    #[cfg(any(target_os = "linux", windows))]
    imp::send(quince_phone::Command::CancelPair);
}
