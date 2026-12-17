//! Reminder alerts on the desktop, rung when the phone would ring them.
//!
//! One task sleeps until the next alarm and wakes for it — no polling. It also wakes when the
//! reminders change (a pass, or a write here), when the machine resumes from sleep (logind's
//! `PrepareForSleep`), and at the latest every ten minutes, because a sleep measured on the
//! monotonic clock does not count the time a machine spent suspended and a clock can be set.
//! Every alert is recorded as rung before it is shown, so none is ever shown twice — not by
//! two wakes racing, not after a restart.

use crate::words;
use crate::{Auth, Data};
use quince_core::alarms::DueAlarm;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;
use tauri::Emitter;
use tauri::{AppHandle, Manager};
use tokio::sync::watch;

/// Something that can move the next alert has happened: a pass, a write here, a wake from
/// sleep, a notification server back. A count each task watches, so every task hears every
/// change. It was one `Notify` both tasks waited on, which wakes only one of them: the sign-in
/// that let reminders ring at last could be taken by Calendar's task, and a reminder due
/// meanwhile waited up to ten minutes more.
static WAKE: LazyLock<watch::Sender<u64>> = LazyLock::new(|| watch::channel(0).0);

/// The longest the task sleeps without looking again.
const LONGEST_SLEEP: Duration = Duration::from_secs(10 * 60);

/// How late an alert may still be shown. An alarm missed by less — the machine was asleep,
/// or Quince was not running — rings once when it can; one missed by more is recorded and
/// left, so opening Quince after a week away is not a wall of old alerts.
const STILL_WORTH_SAYING: i64 = 6 * 60 * 60;

/// The latest after its event's start an alert is looked for: a day, past the 9 AM of an
/// all-day event's "on the day" alert and any after-the-start alert set on a Mac.
const LATEST_AFTER_START: i64 = 86_400;

/// The earliest start of an event whose alerts are looked at, at `at`. As far ahead as the
/// earliest alert Calendar offers — a week before — and a day more is looked at too (two days
/// ahead, a week-before alert never rang). Back, as far as an alert can ring after its event
/// starts and still be shown: an all-day event's "on the day" alert rings at 9 AM, nine hours
/// after its midnight start, and looking six hours back the event had gone before it rang.
fn coming_from(at: i64) -> i64 {
    at - STILL_WORTH_SAYING - LATEST_AFTER_START
}

/// Snooze, as the phone offers it: an hour, or tomorrow at the same time.
const SNOOZE: i64 = 60 * 60;

/// The same time tomorrow on this computer's clock: a day later in a zone that changes its
/// clocks overnight is not 24 hours.
fn tomorrow_same_time(now: i64, zone: &jiff::tz::TimeZone) -> i64 {
    jiff::Timestamp::from_second(now)
        .ok()
        .and_then(|t| t.to_zoned(zone.clone()).tomorrow().ok())
        .map_or(now + 86_400, |t| t.timestamp().as_second())
}

/// Whose alert it is. Each alert comes from its own app, as on a Mac or a phone: a reminder
/// from Reminders, an event from Calendar, a send from Send to iPhone, and the account's own
/// news (signed out, new terms) from Skykeep, each with that app's icon and name. Every alert
/// used to show Skykeep's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sender {
    Skykeep,
    Notes,
    Reminders,
    Calendar,
    Contacts,
    Drive,
    Photos,
    Send,
}

impl Sender {
    const ALL: [Sender; 8] = [
        Sender::Skykeep,
        Sender::Notes,
        Sender::Reminders,
        Sender::Calendar,
        Sender::Contacts,
        Sender::Drive,
        Sender::Photos,
        Sender::Send,
    ];

    /// The app's icon as an alert shows it (packaging/icons/make.py): the app's own tile, filling
    /// the square notification servers draw it in. Carried in the binary, written beside the library and named by path: an icon
    /// named from the icon theme came up blank for a copy run straight from a download or a
    /// build, where nothing is installed. With the file's name.
    fn image(self) -> (&'static str, &'static [u8]) {
        match self {
            Sender::Skykeep => ("quince-alert.png", include_bytes!("../icons/notify.png")),
            Sender::Notes => (
                "quince-alert-notes.png",
                include_bytes!("../icons/notify-notes.png"),
            ),
            Sender::Reminders => (
                "quince-alert-reminders.png",
                include_bytes!("../icons/notify-reminders.png"),
            ),
            Sender::Calendar => (
                "quince-alert-calendar.png",
                include_bytes!("../icons/notify-calendar.png"),
            ),
            Sender::Contacts => (
                "quince-alert-contacts.png",
                include_bytes!("../icons/notify-contacts.png"),
            ),
            Sender::Drive => (
                "quince-alert-drive.png",
                include_bytes!("../icons/notify-drive.png"),
            ),
            Sender::Photos => (
                "quince-alert-photos.png",
                include_bytes!("../icons/notify-photos.png"),
            ),
            Sender::Send => (
                "quince-alert-send.png",
                include_bytes!("../icons/notify-send.png"),
            ),
        }
    }

    /// The name the alert is shown under: its launcher entry's (packaging/apps), as the launcher
    /// and the Start menu name the app.
    fn name(self) -> &'static str {
        match self {
            Sender::Skykeep => "Skykeep",
            Sender::Notes => "Skykeep Notes",
            Sender::Reminders => "Skykeep Reminders",
            Sender::Calendar => "Skykeep Calendar",
            Sender::Contacts => "Skykeep Contacts",
            Sender::Drive => "Skykeep Drive",
            Sender::Photos => "Skykeep Photos",
            Sender::Send => "Send to iPhone",
        }
    }

    /// Its launcher entry, `<identifier>.Reminders`: a desktop that reads it (GNOME, KDE)
    /// names and groups the alert under that app.
    #[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
    fn desktop_entry(self, identifier: &str) -> String {
        let app = match self {
            Sender::Skykeep => return identifier.to_string(),
            Sender::Notes => "Notes",
            Sender::Reminders => "Reminders",
            Sender::Calendar => "Calendar",
            Sender::Contacts => "Contacts",
            Sender::Drive => "Drive",
            Sender::Photos => "Photos",
            Sender::Send => "SendToiPhone",
        };
        format!("{identifier}.{app}")
    }
}

static ICON_PATHS: std::sync::OnceLock<[Option<String>; Sender::ALL.len()]> =
    std::sync::OnceLock::new();

/// Whether the reminder is still at the occurrence an alert was shown for (`due_then`: its due
/// date then, `None` when it could not be read): not done, and not moved on to a later date.
/// A press on an alert that is not still due does nothing, and such an alert is withdrawn.
fn still_due(
    due_then: Option<Option<i64>>,
    now: Option<&quince_core::reminders::Reminder>,
) -> bool {
    now.is_some_and(|r| r.completed_at.is_none() && Some(r.due_at) == due_then)
}

/// What a press on a reminder's alert does — Linux's notification actions and Windows' toast
/// buttons alike: complete this occurrence, put it off an hour, or open it in Reminders.
/// `resume`: this launch was started by the press (Windows), so the session is taken up first,
/// as a command line's tick does (apps::on_reminder), for the tick to reach Apple.
fn answer(app: &AppHandle, alert: &Answered, action: &str, resume: bool) {
    match action {
        "complete" => {
            let app = app.clone();
            let alert = alert.clone();
            tauri::async_runtime::block_on(async move {
                let auth = app.state::<Auth>();
                let data = app.state::<Data>();
                if resume {
                    if let Err(e) = crate::auth_resume(app.clone(), app.state::<Auth>()).await {
                        quiet!("the session could not be taken up for an alert's tick: {e}");
                    }
                }
                let now = data.0.lock().await.reminder(&alert.reminder).ok().flatten();
                if !still_due(alert.due_then, now.as_ref()) {
                    quiet!("an alert was answered after its reminder had moved on");
                } else if let Err(e) =
                    crate::set_done(&auth, &data, &alert.reminder, &alert.list, true).await
                {
                    quiet!("an alert's reminder could not be completed: {e}");
                }
                // Reminders looks again; no other screen has anything new.
                let report = crate::refresh::status_changed(&data.0, &["reminders"]).await;
                app.emit(crate::SYNCED, &report).ok();
            });
        }
        "snooze" | "snooze-tomorrow" => {
            let app = app.clone();
            let guid = alert.reminder.clone();
            let until = if action == "snooze" {
                now() + SNOOZE
            } else {
                tomorrow_same_time(now(), &jiff::tz::TimeZone::system())
            };
            tauri::async_runtime::block_on(async move {
                let data = app.state::<Data>();
                let mut library = data.0.lock().await;
                library.snooze_reminder(&guid, until).ok();
            });
            changed();
        }
        "default" => {
            // Reminders' own window, open on that reminder in its list.
            crate::apps::reveal(
                app,
                "reminders",
                &serde_json::json!({
                    "screen": "reminders",
                    "id": alert.reminder,
                    "within": alert.list,
                }),
            );
        }
        _ => {}
    }
}

/// The reminder an alert was shown for, as a press on it names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answered {
    reminder: String,
    list: String,
    /// The reminder's due date when the alert was shown; `None` when it could not be read.
    #[serde(with = "due_then")]
    due_then: Option<Option<i64>>,
}

/// `due_then` kept in the library: JSON's one `null` can't tell "no due date" from "not
/// read", and read back, every alert for a reminder without a date was taken for one whose
/// reminder had moved on, and withdrawn.
mod due_then {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Due {
        Unknown,
        Undated,
        At(i64),
    }

    #[allow(clippy::ref_option)]
    pub fn serialize<S: Serializer>(due: &Option<Option<i64>>, s: S) -> Result<S::Ok, S::Error> {
        match due {
            None => Due::Unknown,
            Some(None) => Due::Undated,
            Some(Some(at)) => Due::At(*at),
        }
        .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<i64>>, D::Error> {
        Ok(match Due::deserialize(d)? {
            Due::Unknown => None,
            Due::Undated => Some(None),
            Due::At(at) => Some(Some(at)),
        })
    }
}

impl Answered {
    fn of(due: &DueAlarm, due_then: Option<Option<i64>>) -> Self {
        Self {
            reminder: due.reminder_guid.clone(),
            list: due.list_guid.clone(),
            due_then,
        }
    }
}

/// The scheme a Windows toast's press comes back on. Windows can only answer a press itself
/// while the process that showed the toast is alive: a toast still in Notification Center after
/// Skykeep quit or the computer restarted did nothing when pressed. A press through a protocol
/// is a launch (`skykeep.exe "skykeep-alert:complete?…"`), which starts Skykeep or is handed to
/// the copy already running (single instance), so it is answered either way, through one path.
/// Registered by the app for the .exe and .msi (`offer_answers`), by the MSIX in its manifest.
pub const SCHEME: &str = "skykeep-alert";

/// The address a press on an alert opens: the action, then the reminder, its list and the due
/// date it was shown for (absent when unknown, empty when it has none).
#[cfg_attr(not(windows), allow(dead_code))]
fn answer_uri(action: &str, alert: &Answered) -> String {
    let mut uri = format!(
        "{SCHEME}:{action}?r={}&l={}",
        escape_uri(&alert.reminder),
        escape_uri(&alert.list)
    );
    if let Some(due) = alert.due_then {
        uri.push_str("&d=");
        if let Some(due) = due {
            uri.push_str(&due.to_string());
        }
    }
    uri
}

/// A press on an alert, handed over on a command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asked {
    /// On a reminder's alert: the action, and the reminder it is for.
    Reminder(String, Answered),
    /// A click on an event's alert: the event, its calendar and its start.
    Event {
        event: String,
        calendar: String,
        at: i64,
    },
}

/// The address a click on an event's alert opens (Windows): the event, in Calendar.
#[cfg_attr(not(windows), allow(dead_code))]
fn event_uri(event: &quince_core::calendar::Event) -> String {
    format!(
        "{SCHEME}:event?e={}&c={}&t={}",
        escape_uri(&event.guid),
        escape_uri(&event.calendar_guid),
        event.starts_at
    )
}

/// A press on an alert, handed over on a command line.
pub fn asked(args: &[String]) -> Option<Asked> {
    let prefix = format!("{SCHEME}:");
    args.iter().skip(1).find_map(|a| {
        let rest = a
            .get(..prefix.len())
            .filter(|p| p.eq_ignore_ascii_case(&prefix))
            .and_then(|_| a.get(prefix.len()..))?;
        let (action, query) = rest.split_once('?')?;
        let action = action.trim_end_matches('/');
        if !matches!(
            action,
            "complete" | "snooze" | "snooze-tomorrow" | "default" | "event"
        ) {
            return None;
        }
        let (mut reminder, mut list, mut due_then, mut at) = (None, None, None, None);
        for pair in query.split('&') {
            match pair.split_once('=') {
                Some(("r" | "e", v)) => reminder = unescape_uri(v),
                Some(("l" | "c", v)) => list = unescape_uri(v),
                Some(("d", "")) => due_then = Some(None),
                Some(("d", v)) => due_then = Some(Some(v.parse().ok()?)),
                Some(("t", v)) => at = Some(v.parse::<i64>().ok()?),
                _ => {}
            }
        }
        let reminder = reminder.filter(|r| !r.is_empty())?;
        if action == "event" {
            return Some(Asked::Event {
                event: reminder,
                calendar: list.unwrap_or_default(),
                at: at?,
            });
        }
        let alert = Answered {
            reminder,
            list: list.unwrap_or_default(),
            due_then,
        };
        Some(Asked::Reminder(action.to_string(), alert))
    })
}

/// Do what a press handed over on a command line asks, on a thread of its own (it waits on
/// the library). `this_launch`: Skykeep was started by the press.
pub fn on_asked(app: &AppHandle, asked: Asked, this_launch: bool) {
    let app = app.clone();
    std::thread::spawn(move || match asked {
        Asked::Reminder(action, alert) => answer(&app, &alert, &action, this_launch),
        Asked::Event {
            event,
            calendar,
            at,
        } => open_event(&app, &event, &calendar, at),
    });
}

/// Calendar's own window, on the event's day, its calendar showing — a click on its alert.
fn open_event(app: &AppHandle, event: &str, calendar: &str, at: i64) {
    crate::apps::reveal(
        app,
        "calendar",
        &serde_json::json!({
            "screen": "calendar",
            "id": event,
            "within": calendar,
            "at": at,
        }),
    );
}

/// Every byte but letters, digits, `-`, `_` and `.` as `%XX`.
fn escape_uri(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn unescape_uri(s: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(s.len());
    let mut rest = s.as_bytes();
    while let Some((&b, tail)) = rest.split_first() {
        if b == b'%' {
            let hex = std::str::from_utf8(tail.get(..2)?).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            rest = &tail[2..];
        } else {
            bytes.push(b);
            rest = tail;
        }
    }
    String::from_utf8(bytes).ok()
}

/// The scheme registered for this user, so a press on a toast reaches the .exe or .msi's
/// Skykeep (an MSIX declares it in its manifest instead; writes here would be the package's
/// alone). Written each start, so a moved install or an update points at the program running
/// now; the uninstallers take it away.
#[cfg(windows)]
pub fn offer_answers() {
    if crate::package::packaged() {
        return;
    }
    std::thread::spawn(|| {
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let key = format!(r"HKCU\Software\Classes\{SCHEME}");
        let command = format!("\"{}\" \"%1\"", exe.display());
        let done = [
            crate::login::reg(&["add", &key, "/ve", "/d", "URL:Skykeep alert", "/f"]),
            crate::login::reg(&["add", &key, "/v", "URL Protocol", "/d", "", "/f"]),
            crate::login::reg(&[
                "add",
                &format!(r"{key}\shell\open\command"),
                "/ve",
                "/d",
                &command,
                "/f",
            ]),
        ];
        if !done.iter().all(|d| d.as_ref().is_ok_and(|s| s.success())) {
            quiet!("a press on an alert can't start Skykeep: its scheme was not registered");
        }
    });
}

/// A reminder's toast, as Windows reads it: the phone's choices as buttons, every press a
/// protocol launch (`SCHEME`), Windows' reminder chime, and kept on screen until answered.
#[cfg_attr(not(windows), allow(dead_code))]
fn toast_xml(title: &str, body: &str, icon: Option<&str>, alert: &Answered) -> String {
    let image = toast_logo(icon, Sender::Reminders);
    let action = |label: &str, key: &str| {
        format!(
            r#"<action content="{label}" activationType="protocol" arguments="{}"/>"#,
            attr(&answer_uri(key, alert))
        )
    };
    format!(
        concat!(
            r#"<toast launch="{}" activationType="protocol" duration="long" scenario="reminder">"#,
            r#"<visual><binding template="ToastGeneric">{}<text>{}</text><text>{}</text>"#,
            r#"</binding></visual><audio src="ms-winsoundevent:Notification.Reminder"/>"#,
            r#"<actions>{}{}{}</actions></toast>"#
        ),
        attr(&answer_uri("default", alert)),
        image,
        attr(title),
        attr(body),
        action(words::MARK_COMPLETED.get(), "complete"),
        action(words::REMIND_HOUR.get(), "snooze"),
        action(words::REMIND_TOMORROW.get(), "snooze-tomorrow"),
    )
}

/// An event's toast, as Windows reads it: kept on screen until closed, as Calendar's alerts
/// stay on a Mac, with Windows' own Dismiss button and reminder chime; a click opens the event
/// in Calendar through the protocol, so it works after Skykeep quit too. It used to be a plain
/// toast that went after a few seconds and opened nothing.
#[cfg_attr(not(windows), allow(dead_code))]
fn event_toast_xml(
    title: &str,
    body: &str,
    icon: Option<&str>,
    event: &quince_core::calendar::Event,
) -> String {
    format!(
        concat!(
            r#"<toast launch="{}" activationType="protocol" duration="long" scenario="reminder">"#,
            r#"<visual><binding template="ToastGeneric">{}<text>{}</text><text>{}</text>"#,
            r#"</binding></visual><audio src="ms-winsoundevent:Notification.Reminder"/>"#,
            r#"<actions><action activationType="system" arguments="dismiss" content=""/>"#,
            r#"</actions></toast>"#
        ),
        attr(&event_uri(event)),
        toast_logo(icon, Sender::Calendar),
        attr(title),
        attr(body),
    )
}

/// A plain notice — not a reminder or an event — from `from`, the app it is about (a send from
/// Send to iPhone, a lapsed sign-in from Skykeep), opening Skykeep's window when clicked where
/// the desktop allows it.
pub fn tell(app: &AppHandle, from: Sender, title: &str, body: &str) {
    let app = app.clone();
    let (title, body) = (title.to_string(), body.to_string());
    std::thread::spawn(move || {
        let icon = icon_path(&app, from);
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let notice = plain_notice(from, &app.config().identifier, icon, &title, &body);
            let app = app.clone();
            crate::notices::show(&notice, move |action| {
                if action == "default" {
                    crate::apps::open_skykeep(&app);
                }
            });
        }
        #[cfg(windows)]
        {
            let xml = plain_toast_xml(&title, &body, icon, from, None);
            let id = crate::taskbar::own_id(&app.config().identifier);
            if let Err(e) = windows_toast::show_plain(&xml, &id) {
                quiet!("a notice could not be shown: {e}");
            }
        }
        #[cfg(target_os = "macos")]
        notify_rust::Notification::new()
            .appname(from.name())
            .summary(&title)
            .body(&body)
            .icon(icon.unwrap_or("quince"))
            .show()
            .ok();
    });
}

/// A notice from `from` that does something when pressed: a click on it, or one of `buttons`
/// (key, label), gives `answer` the key ("default" for the click). A picture beside the words
/// when there is one (a received photo). Linux: the server's own buttons, answered here.
/// Windows: each press opens the address `uri` makes of its key, which reaches the copy
/// running through its command line (intake.rs), so `answer` is not called there.
#[cfg(any(target_os = "linux", windows))]
#[allow(clippy::too_many_arguments)]
pub fn tell_acting(
    app: &AppHandle,
    from: Sender,
    title: &str,
    body: &str,
    picture: Option<&std::path::Path>,
    buttons: &[(&'static str, &'static str)],
    uri: &dyn Fn(&str) -> String,
    answer: impl FnOnce(&AppHandle, &str) + Send + 'static,
) {
    let icon = icon_path(app, from);
    let picture = picture.map(|p| p.to_string_lossy().into_owned());
    #[cfg(target_os = "linux")]
    {
        let _ = uri;
        let (app, title, body) = (app.clone(), title.to_string(), body.to_string());
        let buttons = buttons.to_vec();
        std::thread::spawn(move || {
            let mut actions = vec![("default", words::OPEN.get())];
            actions.extend(buttons);
            let notice = crate::notices::Notice {
                app_name: from.name(),
                summary: &title,
                body: &body,
                icon: icon.unwrap_or("quince"),
                actions,
                category: Some("transfer.complete"),
                desktop_entry: Some(from.desktop_entry(&app.config().identifier)),
                sound: crate::notices::Sound::Default,
                resident: false,
                hears_dismissal: false,
                image: picture.as_deref(),
            };
            let pressed = app.clone();
            crate::notices::show(&notice, move |action| answer(&pressed, action));
        });
    }
    #[cfg(windows)]
    {
        let _ = answer;
        let mut actions = String::new();
        for (key, label) in buttons {
            actions.push_str(&format!(
                r#"<action content="{}" activationType="protocol" arguments="{}"/>"#,
                attr(label),
                attr(&uri(key))
            ));
        }
        let xml = format!(
            concat!(
                r#"<toast activationType="protocol" launch="{}"><visual><binding template="ToastGeneric">"#,
                r#"{}<text>{}</text><text>{}</text>{}</binding></visual><audio silent="true"/>"#,
                r#"<actions>{}</actions></toast>"#
            ),
            attr(&uri("default")),
            toast_logo(icon, from),
            attr(title),
            attr(body),
            picture.map_or_else(String::new, |p| format!(
                r#"<image src="file:///{}"/>"#,
                attr(&p.replace('\\', "/"))
            )),
            actions,
        );
        let id = crate::taskbar::own_id(&app.config().identifier);
        std::thread::spawn(move || {
            if let Err(e) = windows_toast::show_plain(&xml, &id) {
                quiet!("a notice could not be shown: {e}");
            }
        });
    }
}

/// `text` as a notification shows it whatever it holds: where the server reads markup in a
/// body (`body-markup`: dunst, KDE, GNOME), `&`, `<` and `>` are written as entities, so
/// text another program chose is shown as text and never drawn or followed as markup.
#[must_use]
pub fn plain(text: &str) -> String {
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        static MARKUP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let markup = *MARKUP.get_or_init(|| {
            notify_rust::get_capabilities().is_ok_and(|c| c.iter().any(|x| x == "body-markup"))
        });
        if markup {
            return escaped(text);
        }
    }
    text.to_string()
}

/// `&`, `<` and `>` as entities.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// A question from Skykeep with buttons — a connected app's change waiting for the person
/// (connections.rs): `actions` as (key, label), `answer` called with the key pressed, or
/// "default" for a click on the notice itself. Kept until answered or taken back with
/// [`take_back`]. Answers what takes it back: the notification and the server that showed it.
///
/// On Linux the notification server's own buttons, heard over the session bus from that server
/// alone. Elsewhere a plain notice that opens Skykeep, where the card is: Windows' toast buttons
/// answer through a launch any program could make, which is no way to allow a change.
#[cfg(target_os = "linux")]
pub fn ask(
    app: &AppHandle,
    title: &str,
    body: &str,
    actions: &[(&'static str, &'static str)],
    answer: impl FnOnce(&str) + Send + 'static,
) -> Option<(u32, String)> {
    let icon = icon_path(app, Sender::Skykeep);
    let mut buttons = vec![("default", words::OPEN.get())];
    buttons.extend_from_slice(actions);
    let notice = crate::notices::Notice {
        app_name: Sender::Skykeep.name(),
        summary: title,
        body,
        icon: icon.unwrap_or("quince"),
        actions: buttons,
        category: None,
        desktop_entry: Some(Sender::Skykeep.desktop_entry(&app.config().identifier)),
        sound: crate::notices::Sound::Default,
        resident: true,
        hears_dismissal: false,
        image: None,
    };
    let id = crate::notices::show(&notice, answer)?;
    Some((id, crate::notices::server()?))
}

/// A question from Skykeep with buttons; outside Linux, a plain notice that opens Skykeep.
#[cfg(not(target_os = "linux"))]
pub fn ask(
    app: &AppHandle,
    title: &str,
    body: &str,
    _actions: &[(&'static str, &'static str)],
    _answer: impl FnOnce(&str) + Send + 'static,
) -> Option<(u32, String)> {
    tell(app, Sender::Skykeep, title, body);
    None
}

/// A question [`ask`] showed, taken back: answered in the window, or no longer waiting.
pub fn take_back(shown: &(u32, String)) {
    #[cfg(target_os = "linux")]
    crate::notices::close(shown.0, &shown.1);
    #[cfg(not(target_os = "linux"))]
    let _ = shown;
}

/// A plain notice as a Linux notification server is sent it: from `from`'s name, with its icon
/// and its launcher entry, opened with a click.
#[cfg(all(unix, not(target_os = "macos")))]
fn plain_notice<'a>(
    from: Sender,
    identifier: &str,
    icon: Option<&'a str>,
    title: &'a str,
    body: &'a str,
) -> crate::notices::Notice<'a> {
    crate::notices::Notice {
        app_name: from.name(),
        summary: title,
        body,
        icon: icon.unwrap_or("quince"),
        actions: vec![("default", words::OPEN.get())],
        category: None,
        desktop_entry: Some(from.desktop_entry(identifier)),
        sound: crate::notices::Sound::Default,
        resident: false,
        hears_dismissal: false,
        image: None,
    }
}

/// A toast with no buttons, as Windows reads it: the app's icon in the logo's place, so a
/// notice from Send to iPhone shows Send's and an event Calendar's. Sent through Windows' own
/// API, as a reminder's is: notify-rust's toasts drop the icon they are given.
///
/// Every toast is Skykeep's, the one ID every installer registers (taskbar.rs). The six apps'
/// own IDs are only stamped on Start-menu shortcuts that may not be there (Scoop's, a /NS
/// install, a shortcut the person removed), and a toast for an ID nothing registers is dropped.
#[cfg_attr(not(windows), allow(dead_code))]
fn plain_toast_xml(
    title: &str,
    body: &str,
    icon: Option<&str>,
    from: Sender,
    sound: Option<&str>,
) -> String {
    // Windows' own sound by name ("Reminder"), or none: a notice comes quietly, as it did.
    let audio = sound.map_or_else(
        || r#"<audio silent="true"/>"#.to_string(),
        |s| {
            format!(
                r#"<audio src="ms-winsoundevent:Notification.{}"/>"#,
                attr(s)
            )
        },
    );
    format!(
        concat!(
            r#"<toast><visual><binding template="ToastGeneric">{}<text>{}</text><text>{}</text>"#,
            r#"</binding></visual>{}</toast>"#
        ),
        toast_logo(icon, from),
        attr(title),
        attr(body),
        audio,
    )
}

/// The app's icon where a toast shows its sender's logo.
#[cfg_attr(not(windows), allow(dead_code))]
fn toast_logo(icon: Option<&str>, from: Sender) -> String {
    icon.map_or_else(String::new, |path| {
        format!(
            r#"<image placement="appLogoOverride" src="file:///{}" alt="{}"/>"#,
            attr(path),
            attr(from.name())
        )
    })
}

/// `s` as an XML attribute's or element's text.
#[cfg_attr(not(windows), allow(dead_code))]
fn attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// An alert's sound: the desktop's own notification sound ("message-new-instant" in its sound
/// theme), as Reminders and Calendar on a Mac use the system's alert sound rather than an alarm.
/// The theme's "alarm-clock-elapsed" rang like an alarm clock, unlike anything else on the desktop.
/// A notification server that plays sounds is asked for it; one that does not — Quickshell,
/// mako, dunst and others say no "sound" capability — leaves it to the app, as the spec says,
/// and it is played here through libcanberra, which keeps to the sound theme and to the
/// desktop's "event sounds" switch, and the server is asked to add none (Quickshell plays one
/// anyway, and the alert sounded twice). Without this every alert on such a desktop was silent.
#[cfg(all(unix, not(target_os = "macos")))]
fn chime() -> crate::notices::Sound {
    const SOUND: &str = "message-new-instant";
    static SERVER_PLAYS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let server_plays = *SERVER_PLAYS.get_or_init(|| {
        notify_rust::get_capabilities().is_ok_and(|c| c.iter().any(|x| x == "sound"))
    });
    if server_plays {
        return crate::notices::Sound::Named(SOUND);
    }
    // The alert never stands behind its sound, and the sound is waited for on a thread of its own:
    // left unwaited, every alert left a finished player behind as a zombie process.
    match std::process::Command::new("canberra-gtk-play")
        .args(["--id", SOUND, "--description", "Skykeep alert"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(mut player) => {
            std::thread::spawn(move || {
                let _ = player.wait();
            });
            crate::notices::Sound::PlayedHere
        }
        // No player here: the server is left to sound it, if it does.
        Err(_) => crate::notices::Sound::Default,
    }
}

/// The path of `from`'s icon, every app's written beside the library by the first alert.
fn icon_path(app: &AppHandle, from: Sender) -> Option<&'static str> {
    let paths = ICON_PATHS.get_or_init(|| {
        Sender::ALL.map(|f| {
            let (name, bytes) = f.image();
            let path = crate::state_dir(app).join(name);
            let current = std::fs::read(&path).ok();
            if current.as_deref() != Some(bytes) {
                std::fs::create_dir_all(path.parent()?).ok()?;
                std::fs::write(&path, bytes).ok()?;
            }
            Some(path.to_string_lossy().into_owned())
        })
    });
    let at = Sender::ALL.iter().position(|s| *s == from)?;
    paths[at].as_deref()
}

/// Tell the tasks to look again: the reminders, their alarms or the events may have changed.
pub fn changed() {
    WAKE.send_modify(|n| *n = n.wrapping_add(1));
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// What is due now, each recorded as rung, and when to look next.
///
/// Recording happens here, under the library's lock, before anything is shown: whatever
/// happens to the notification afterwards, this alert has had its one chance. One the desktop
/// could not take (no notification server at that moment) is kept and shown when one is
/// there (`UNDELIVERED`).
pub fn take_due(library: &mut quince_core::Library, now: i64) -> (Vec<DueAlarm>, Option<i64>) {
    let mut ring = Vec::new();
    for due in library.due_alarms(now).unwrap_or_default() {
        if library
            .mark_alarm_fired(&due.key, due.fires_at, now)
            .is_err()
        {
            // Not recorded means it could ring again; better to stay quiet than to repeat.
            continue;
        }
        if now - due.fires_at <= STILL_WORTH_SAYING {
            ring.push(due);
        }
    }
    (ring, library.next_alarm_after(now).unwrap_or(None))
}

/// Settings' switches for each kind of alert. An alert due while its switch is off is let
/// go, not saved for later: turned back on, it does not ring for what has passed.
pub const REMINDER_ALERTS: &str = "settings.alerts.reminders";
pub const EVENT_ALERTS: &str = "settings.alerts.events";

/// Whether a kind of alert may ring. On unless Settings turned it off.
pub fn allowed(library: &quince_core::Library, key: &str) -> bool {
    library.state(key).ok().flatten().as_deref() != Some("off")
}

/// The app, for the notification server's news (`notices::on_closed`), which comes with none.
static APP: std::sync::OnceLock<AppHandle> = std::sync::OnceLock::new();

/// Start the task. It runs for the life of the process, window open or not.
pub fn spawn(app: AppHandle) {
    let _ = APP.set(app.clone());
    watch_for_resume();
    let mut wake = WAKE.subscribe();
    tauri::async_runtime::spawn(async move {
        // The desktop's notification server, asked off the async threads (a blocking call). A
        // server back after a restart (kestrel restarts on every update) wakes the task, to
        // show what it could not take.
        let server = tauri::async_runtime::spawn_blocking(|| {
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                crate::notices::on_closed(closed);
                crate::notices::on_server(changed);
                crate::notices::server()
            }
            #[cfg(not(all(unix, not(target_os = "macos"))))]
            None::<String>
        })
        .await
        .ok()
        .flatten();
        {
            let data = app.state::<Data>();
            let mut library = data.0.lock().await;
            words::load(&library);
            restore(&app, &mut library, server.as_deref());
        }
        loop {
            let at = now();
            // Only the signed-in account's reminders ring: after a sign-out (its copy kept) or
            // while another account is signing in, the library open is not theirs to show.
            // Nothing is taken as rung meanwhile, so the account's own alerts still come when
            // it is back.
            if !crate::same_account(&app).await {
                tokio::select! {
                    () = tokio::time::sleep(LONGEST_SLEEP) => {}
                    _ = wake.changed() => {}
                }
                continue;
            }
            let (ring, again, next, on) = {
                let data = app.state::<Data>();
                let mut library = data.0.lock().await;
                let (ring, next) = take_due(&mut library, at);
                withdraw_gone(&app, &mut library);
                let again = undelivered_still_due(&library, at);
                (ring, again, next, allowed(&library, REMINDER_ALERTS))
            };
            for due in ring.into_iter().filter(|_| on) {
                show(app.clone(), due);
            }
            for missed in again {
                match missed {
                    Undelivered::Reminder(due) if on => show(app.clone(), due),
                    Undelivered::Event(event, minutes) => show_event(app.clone(), event, minutes),
                    Undelivered::Reminder(_) => {}
                }
            }
            let wait = next.map_or(LONGEST_SLEEP, |t| {
                Duration::from_secs(u64::try_from(t - at).unwrap_or(1).max(1)).min(LONGEST_SLEEP)
            });
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                _ = wake.changed() => {}
            }
        }
    });
}

/// Wake when the machine comes back from sleep, where logind says so. Where it cannot be
/// asked — no system bus, no logind, not Linux — the ten-minute ceiling still holds.
#[cfg(not(target_os = "linux"))]
fn watch_for_resume() {}

#[cfg(target_os = "linux")]
fn watch_for_resume() {
    tauri::async_runtime::spawn(async {
        let Some(bus) = crate::bus::system().await else {
            return;
        };
        let Ok(logind) = zbus::Proxy::new(
            &bus,
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        )
        .await
        else {
            return;
        };
        let Ok(mut signals) = logind.receive_signal("PrepareForSleep").await else {
            return;
        };
        use futures_util::StreamExt;
        while let Some(signal) = signals.next().await {
            // `true` on the way down, `false` on the way back up.
            if let Ok(false) = signal.body().deserialize::<bool>() {
                changed();
            }
        }
    });
}

/// An alert the desktop could not take when it rang: no notification server at that moment
/// (one starting with the session, or restarting), or Windows refusing the toast. It is shown
/// when one is there — the server's return wakes the task — while it is still worth saying
/// and still true. It used to be recorded as rung and lost.
#[derive(Clone, Debug)]
enum Undelivered {
    Reminder(DueAlarm),
    Event(quince_core::calendar::Event, i64),
}

static UNDELIVERED: std::sync::Mutex<Vec<Undelivered>> = std::sync::Mutex::new(Vec::new());

fn undelivered(missed: Undelivered) {
    UNDELIVERED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(missed);
}

/// The alerts not yet shown that still should be, taken out to be tried again: a reminder
/// still to do at the same due date, an event alert still within the hours it may be late.
fn undelivered_still_due(library: &quince_core::Library, now: i64) -> Vec<Undelivered> {
    let taken = std::mem::take(
        &mut *UNDELIVERED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    retry_which(library, now, taken)
}

fn retry_which(
    library: &quince_core::Library,
    now: i64,
    taken: Vec<Undelivered>,
) -> Vec<Undelivered> {
    taken
        .into_iter()
        .filter(|missed| match missed {
            Undelivered::Reminder(due) => {
                now - due.fires_at <= STILL_WORTH_SAYING
                    && library
                        .reminder(&due.reminder_guid)
                        .ok()
                        .flatten()
                        .is_some_and(|r| r.completed_at.is_none())
            }
            Undelivered::Event(event, minutes) => {
                now - (event.starts_at - minutes * 60) <= STILL_WORTH_SAYING
            }
        })
        .collect()
}

/// The alert, with the phone's choices on it, waiting for an answer on its own thread.
fn show(app: AppHandle, due: DueAlarm) {
    std::thread::spawn(move || {
        let body = due
            .notes
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(ToString::to_string)
            .or_else(|| due.list_title.clone())
            .unwrap_or_default();
        // The occurrence this alert is for: a repeating reminder ticked since (here or on the
        // phone) has moved on, and a press on this alert must not move it on again.
        let due_then = {
            let app = app.clone();
            let guid = due.reminder_guid.clone();
            tauri::async_runtime::block_on(async move {
                let data = app.state::<Data>();
                let library = data.0.lock().await;
                library.reminder(&guid).ok().flatten().map(|r| r.due_at)
            })
        };
        let alert = Answered::of(&due, due_then);
        // On Windows the phone's choices are the toast's own buttons, and the toast is sent as
        // the app the Start menu knows (the installer stamps its shortcut with this ID; without
        // it every alert came from "Windows PowerShell"), with Windows' reminder chime. Tagged
        // with its reminder, so a newer alert for it (its due time after its early one)
        // replaces it, and it is withdrawn when the reminder is done elsewhere.
        #[cfg(windows)]
        {
            let xml = toast_xml(
                &due.title,
                &body,
                icon_path(&app, Sender::Reminders),
                &alert,
            );
            let id = crate::taskbar::own_id(&app.config().identifier);
            match windows_toast::show(&xml, &due.reminder_guid, &id) {
                Ok(()) => remember(&app, alert, 0, None),
                Err(e) => {
                    quiet!("a reminder's alert could not be shown: {e}");
                    undelivered(Undelivered::Reminder(due));
                }
            }
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            // One alert a reminder, as Windows' tag keeps it: its due time's alert takes the
            // place of its early one, which would otherwise stay behind with buttons that
            // name a moment gone.
            if let Some(old) = forget(&app, &due.reminder_guid) {
                if let Some(server) = old.server.as_deref() {
                    crate::notices::close(old.id, server);
                }
            }
            let notice = reminder_notice(
                &app.config().identifier,
                icon_path(&app, Sender::Reminders),
                &due.title,
                &body,
            );
            let answering = app.clone();
            let pressed = alert.clone();
            let shown = crate::notices::show(&notice, move |action| {
                answer(&answering, &pressed, action, false);
            });
            match shown {
                Some(id) => remember(&app, alert, id, crate::notices::server()),
                None => undelivered(Undelivered::Reminder(due)),
            }
        }
    });
}

/// A reminder's alert as a Linux notification server is sent it: from Reminders, with its
/// title and notes, the phone's choices, the desktop's alert sound, kept until answered.
#[cfg(all(unix, not(target_os = "macos")))]
fn reminder_notice<'a>(
    identifier: &str,
    icon: Option<&'a str>,
    title: &'a str,
    body: &'a str,
) -> crate::notices::Notice<'a> {
    crate::notices::Notice {
        app_name: Sender::Reminders.name(),
        summary: title,
        body,
        icon: icon.unwrap_or("quince"),
        actions: reminder_actions(),
        category: Some("reminder"),
        desktop_entry: Some(Sender::Reminders.desktop_entry(identifier)),
        sound: chime(),
        resident: true,
        hears_dismissal: false,
        image: None,
    }
}

/// An event's alert as a Linux notification server is sent it: from Calendar, opened with a
/// click, the desktop's alert sound, kept until closed.
#[cfg(all(unix, not(target_os = "macos")))]
fn event_notice<'a>(
    identifier: &str,
    icon: Option<&'a str>,
    title: &'a str,
    body: &'a str,
) -> crate::notices::Notice<'a> {
    crate::notices::Notice {
        app_name: Sender::Calendar.name(),
        summary: title,
        body,
        icon: icon.unwrap_or("quince"),
        actions: vec![("default", words::OPEN.get())],
        category: Some("calendar"),
        desktop_entry: Some(Sender::Calendar.desktop_entry(identifier)),
        sound: chime(),
        resident: true,
        hears_dismissal: false,
        image: None,
    }
}

/// A reminder alert's buttons, in the window's language: Open (a click), then the phone's.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
fn reminder_actions() -> Vec<(&'static str, &'static str)> {
    vec![
        ("default", words::OPEN.get()),
        ("complete", words::MARK_COMPLETED.get()),
        ("snooze", words::REMIND_HOUR.get()),
        ("snooze-tomorrow", words::REMIND_TOMORROW.get()),
    ]
}

/// A reminder's alert on screen: the occurrence it was shown for, the notification's id (0 on
/// Windows, where its tag names it) and the server that showed it. Kept in the library too
/// (`SHOWN_KEY`), so a Skykeep started again — after an update, say — still withdraws it when
/// the reminder is done on the iPhone, and still answers its buttons. Before, a press on an
/// alert left by the last run did nothing, and it stayed after the reminder was done.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OnScreen {
    alert: Answered,
    id: u32,
    server: Option<String>,
}

/// The reminders' alerts on screen, by reminder. Withdrawn once that occurrence is no longer
/// due — done or moved on on the iPhone, or here — as Reminders on a Mac and the phone take
/// theirs back.
static SHOWN: std::sync::Mutex<Option<Shown>> = std::sync::Mutex::new(None);
type Shown = HashMap<String, OnScreen>;

const SHOWN_KEY: &str = "alerts.shown";

fn with_shown<T>(f: impl FnOnce(&mut Shown) -> T) -> T {
    let mut shown = SHOWN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(shown.get_or_insert_with(HashMap::new))
}

fn save(library: &mut quince_core::Library, shown: &Shown) {
    let list: Vec<&OnScreen> = shown.values().collect();
    if let Ok(json) = serde_json::to_string(&list) {
        library.set_state(SHOWN_KEY, &json).ok();
    }
}

/// Keep the library's copy as `SHOWN` is now.
fn persist(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::block_on(async move {
        let data = app.state::<Data>();
        let mut library = data.0.lock().await;
        let shown = with_shown(|s| s.clone());
        save(&mut library, &shown);
    });
}

#[cfg_attr(
    not(any(windows, all(unix, not(target_os = "macos")))),
    allow(dead_code)
)]
fn remember(app: &AppHandle, alert: Answered, id: u32, server: Option<String>) {
    with_shown(|s| {
        s.insert(alert.reminder.clone(), OnScreen { alert, id, server });
    });
    persist(app);
}

/// The reminder's alert on screen, taken out of what is remembered.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
fn forget(app: &AppHandle, reminder: &str) -> Option<OnScreen> {
    let old = with_shown(|s| s.remove(reminder))?;
    persist(app);
    Some(old)
}

/// One of our notifications closed (dismissed, pressed, taken back): it is no longer on screen.
#[cfg(all(unix, not(target_os = "macos")))]
fn closed(id: u32) {
    let server = crate::notices::server();
    let gone = with_shown(|s| {
        let before = s.len();
        s.retain(|_, on| !(on.id == id && on.server == server));
        before != s.len()
    });
    if let (true, Some(app)) = (gone, APP.get()) {
        let app = app.clone();
        // Off the notification listener's thread: the library may be busy.
        std::thread::spawn(move || persist(&app));
    }
}

/// The alerts the last run left on screen, as the library kept them: on Linux only those the
/// same notification server still shows (one restarted since took them with it, and its ids
/// are another app's now), with their buttons answered again; on Windows every one, whose
/// toasts stay in Notification Center and whose presses come back through the protocol.
fn restore(app: &AppHandle, library: &mut quince_core::Library, server_now: Option<&str>) {
    let kept: Vec<OnScreen> = library
        .state(SHOWN_KEY)
        .ok()
        .flatten()
        .and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or_default();
    let still = still_on_screen(kept, server_now);
    #[cfg(all(unix, not(target_os = "macos")))]
    for on in &still {
        let answering = app.clone();
        let alert = on.alert.clone();
        crate::notices::adopt(on.id, move |action| {
            answer(&answering, &alert, action, false);
        });
    }
    let _ = app;
    let shown: Shown = still
        .into_iter()
        .map(|on| (on.alert.reminder.clone(), on))
        .collect();
    save(library, &shown);
    with_shown(|s| *s = shown);
}

/// Which of the alerts kept from the last run are still on screen, with the notification
/// server now `server` (`None` on Windows, whose toasts outlive the process).
fn still_on_screen(kept: Vec<OnScreen>, server: Option<&str>) -> Vec<OnScreen> {
    kept.into_iter()
        .filter(|on| on.server.as_deref() == server)
        .collect()
}

/// The alerts in `shown` whose reminder is no longer due as it was, taken out of it.
fn gone_by(library: &quince_core::Library, shown: &mut Shown) -> Vec<OnScreen> {
    let gone: Vec<String> = shown
        .iter()
        .filter(|(guid, on)| {
            !still_due(
                on.alert.due_then,
                library.reminder(guid).ok().flatten().as_ref(),
            )
        })
        .map(|(guid, _)| guid.clone())
        .collect();
    gone.iter().filter_map(|guid| shown.remove(guid)).collect()
}

/// Take back the alerts whose reminder is no longer due as it was.
fn withdraw_gone(app: &AppHandle, library: &mut quince_core::Library) {
    let (gone, shown) = with_shown(|s| (gone_by(library, s), s.clone()));
    if gone.is_empty() {
        return;
    }
    save(library, &shown);
    // Off the library's lock and the async runtime: each is a blocking call to the desktop.
    let app = app.clone();
    std::thread::spawn(move || withdraw(&app, gone));
}

fn withdraw(app: &AppHandle, gone: Vec<OnScreen>) {
    for on in gone {
        #[cfg(windows)]
        {
            let app_id = crate::taskbar::own_id(&app.config().identifier);
            if let Err(e) = windows_toast::remove(&on.alert.reminder, &app_id) {
                quiet!("a done reminder's alert could not be taken back: {e}");
            }
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(server) = on.server.as_deref() {
            crate::notices::close(on.id, server);
        }
        #[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
        let _ = on;
    }
    let _ = app;
}

/// Reminders' toasts through Windows' own API: tauri-winrt-notification sets no tag, so a toast
/// could never be taken back, and its presses only reached a process still running.
#[cfg(windows)]
mod windows_toast {
    use windows::core::HSTRING;
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};

    const GROUP: &str = "reminders";

    /// A toast's tag is at most 64 characters.
    fn tag(reminder: &str) -> HSTRING {
        HSTRING::from(reminder.chars().take(64).collect::<String>())
    }

    pub fn show(xml: &str, reminder: &str, app_id: &str) -> windows::core::Result<()> {
        let doc = XmlDocument::new()?;
        doc.LoadXml(&HSTRING::from(xml))?;
        let toast = ToastNotification::CreateToastNotification(&doc)?;
        toast.SetTag(&tag(reminder))?;
        toast.SetGroup(&HSTRING::from(GROUP))?;
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(app_id))?.Show(&toast)
    }

    /// A toast that is never taken back: no tag, no group.
    pub fn show_plain(xml: &str, app_id: &str) -> windows::core::Result<()> {
        let doc = XmlDocument::new()?;
        doc.LoadXml(&HSTRING::from(xml))?;
        let toast = ToastNotification::CreateToastNotification(&doc)?;
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(app_id))?.Show(&toast)
    }

    pub fn remove(reminder: &str, app_id: &str) -> windows::core::Result<()> {
        ToastNotificationManager::History()?.RemoveGroupedTagWithId(
            &tag(reminder),
            &HSTRING::from(GROUP),
            &HSTRING::from(app_id),
        )
    }
}

/// Alerts read for events no longer coming let go of.
fn forget_gone<T>(
    known: &mut std::collections::HashMap<String, T>,
    coming: &[quince_core::calendar::Event],
) {
    let still: std::collections::HashSet<&str> = coming.iter().map(|e| e.guid.as_str()).collect();
    known.retain(|guid, _| still.contains(guid.as_str()));
}

/// Calendar alerts on the desktop, rung as the phone rings them.
///
/// Apple keeps an event's alerts beside it, read one event at a time, so this looks only at
/// what is coming: the events starting in the next two days, their alerts asked for once and
/// asked again only when the event changes. Each alert is recorded as rung before it shows,
/// under the same rule as reminders' — never twice, and one missed by more than a few hours
/// is let go rather than shown late.
pub fn spawn_events(app: AppHandle) {
    let mut wake = WAKE.subscribe();
    tauri::async_runtime::spawn(async move {
        // Alerts already read, by event: its version, and minutes before its start.
        let mut known: std::collections::HashMap<String, (Option<String>, Vec<i64>)> =
            std::collections::HashMap::new();
        loop {
            let at = now();
            // As reminders: only the signed-in account's events are said (CalDAV accounts are
            // the account's too, kept in its library).
            if !crate::same_account(&app).await {
                tokio::select! {
                    () = tokio::time::sleep(LONGEST_SLEEP) => {}
                    _ = wake.changed() => {}
                }
                continue;
            }
            let coming: Vec<quince_core::calendar::Event> = {
                let data = app.state::<Data>();
                let library = data.0.lock().await;
                library
                    .events_starting_between(coming_from(at), at + 8 * 86_400)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|(guid, _)| {
                        !guid.starts_with("quince:") || quince_core::dav::is_dav(guid)
                    })
                    .filter_map(|(guid, _)| library.event(&guid).ok().flatten())
                    .collect()
            };
            // What is no longer coming is forgotten: kept, the map grew by every event that
            // ever came near, for as long as the app ran.
            forget_gone(&mut known, &coming);
            // Ask for the alerts of any event not yet read, or changed since.
            let stale: Vec<_> = coming
                .iter()
                .filter(|e| known.get(&e.guid).is_none_or(|(tag, _)| *tag != e.etag))
                .cloned()
                .collect();
            // A calendar account's alerts are in the text kept here; only iCloud's are asked for.
            let (accounts, stale): (Vec<_>, Vec<_>) =
                stale.into_iter().partition(crate::dav::is_account_event);
            for e in &accounts {
                let alerts = crate::dav::alerts_of(&app.state::<Data>(), e).await;
                known.insert(e.guid.clone(), (e.etag.clone(), alerts));
            }
            if !stale.is_empty() {
                let session = {
                    let auth = app.state::<Auth>();
                    let client = auth.client.lock().await;
                    client
                        .session()
                        .service_url("calendar")
                        .map(|root| (client.http().clone(), root, client.service_params()))
                };
                if let Some((http, root, params)) = session {
                    let cal = quince_icloud::calendar::CalendarClient::new(&http, &root, params);
                    for e in &stale {
                        if let Ok(alerts) = cal.alerts(e).await {
                            known.insert(e.guid.clone(), (e.etag.clone(), alerts));
                        }
                    }
                }
            }
            let mut next: Option<i64> = None;
            for e in &coming {
                let Some((_, alerts)) = known.get(&e.guid) else {
                    continue;
                };
                for minutes in alerts {
                    let fires_at = e.starts_at - minutes * 60;
                    if fires_at > at {
                        next = Some(next.map_or(fires_at, |n| n.min(fires_at)));
                        continue;
                    }
                    if at - fires_at > STILL_WORTH_SAYING {
                        continue;
                    }
                    let key = format!("event:{}:{minutes}", e.guid);
                    let ring = {
                        let data = app.state::<Data>();
                        let mut library = data.0.lock().await;
                        !library.alarm_already_fired(&key, fires_at).unwrap_or(true)
                            && library.mark_alarm_fired(&key, fires_at, at).is_ok()
                            && allowed(&library, EVENT_ALERTS)
                    };
                    if ring {
                        show_event(app.clone(), e.clone(), *minutes);
                    }
                }
            }
            // Until the next alert, but look again every two minutes for new and moved events,
            // and at once after a wake from sleep or a pass: a sleep here is on the monotonic
            // clock, which stands still while the machine is suspended.
            let wait = next.map_or(120, |t| (t - at).clamp(1, 120));
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(u64::try_from(wait).unwrap_or(120))) => {}
                _ = wake.changed() => {}
            }
        }
    });
}

/// "Dentist" — "In 15 minutes · 4:30 PM", then where, as Calendar words an alert. It stays
/// until it is closed, as Calendar's alerts do on a Mac, and a click opens the event.
fn show_event(app: AppHandle, event: quince_core::calendar::Event, minutes: i64) {
    std::thread::spawn(move || {
        let zone = jiff::tz::TimeZone::system();
        let twelve = crate::hour_cycle::twelve_hour_now();
        let mut body = event_lead(&event, minutes, &zone, twelve, words::now());
        if let Some(place) = event.location.as_deref().filter(|p| !p.trim().is_empty()) {
            body.push_str(&format!("\n{place}"));
        }
        // Windows names a toast's sender by the app ID it claims, matched to the Start menu
        // shortcut the installer stamps with the same ID; without it every alert came from
        // "Windows PowerShell". Windows' own reminder chime: without a sound named the toast
        // was silent.
        #[cfg(windows)]
        {
            let icon = icon_path(&app, Sender::Calendar);
            let xml = event_toast_xml(&event.title, &body, icon, &event);
            let id = crate::taskbar::own_id(&app.config().identifier);
            if let Err(e) = windows_toast::show_plain(&xml, &id) {
                quiet!("an event's alert could not be shown: {e}");
                undelivered(Undelivered::Event(event, minutes));
            }
        }
        #[cfg(target_os = "macos")]
        notify_rust::Notification::new()
            .appname(Sender::Calendar.name())
            .summary(&event.title)
            .body(&body)
            .icon(icon_path(&app, Sender::Calendar).unwrap_or("quince"))
            .show()
            .ok();
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let notice = event_notice(
                &app.config().identifier,
                icon_path(&app, Sender::Calendar),
                &event.title,
                &body,
            );
            let opening = app.clone();
            let (guid, calendar, at) = (
                event.guid.clone(),
                event.calendar_guid.clone(),
                event.starts_at,
            );
            let shown = crate::notices::show(&notice, move |action| {
                if action == "default" {
                    open_event(&opening, &guid, &calendar, at);
                }
            });
            if shown.is_none() {
                undelivered(Undelivered::Event(event, minutes));
            }
        }
    });
}

/// What an event's alert says under its title, in `lang`. A timed event: how long until it
/// starts and when, on this computer's clock — "In 15 minutes · 4:30 PM", or "16:30" where the
/// clock is a 24-hour one. An all-day event has no time: the day, as Calendar says it —
/// "Today", "Tomorrow", "In 2 days" — counted from the day the alert rings. Its 9 AM alerts
/// had read "In 15 hours" and "Started 540 minutes ago".
fn event_lead(
    event: &quince_core::calendar::Event,
    minutes: i64,
    zone: &jiff::tz::TimeZone,
    twelve: bool,
    lang: words::Lang,
) -> String {
    let say = |w: &words::Word| w.in_lang(lang).to_string();
    let count = |w: &words::Word, n: i64| w.in_lang(lang).replace("{n}", &n.to_string());
    let local = |s: i64| {
        jiff::Timestamp::from_second(s)
            .ok()
            .map(|t| t.to_zoned(zone.clone()))
    };
    if event.all_day {
        let days = local(event.starts_at)
            .zip(local(event.starts_at - minutes * 60))
            .and_then(|(day, rung)| rung.date().until(day.date()).ok())
            .map_or(0, |span| i64::from(span.get_days()));
        return match days {
            ..=0 => say(&words::TODAY),
            1 => say(&words::TOMORROW),
            n => count(&words::IN_DAYS, n),
        };
    }
    let when = local(event.starts_at)
        .map(|t| {
            t.strftime(if twelve { "%-I:%M %p" } else { "%H:%M" })
                .to_string()
        })
        .unwrap_or_default();
    let lead = match minutes {
        0 => say(&words::NOW),
        1440 => say(&words::IN_DAY),
        m if m % 1440 == 0 => count(&words::IN_DAYS, m / 1440),
        60 => say(&words::IN_HOUR),
        m if m % 60 == 0 => count(&words::IN_HOURS, m / 60),
        1 => say(&words::IN_MINUTE),
        m if m > 0 => count(&words::IN_MINUTES, m),
        -1 => say(&words::STARTED_MINUTE),
        m => count(&words::STARTED_MINUTES, -m),
    };
    format!("{lead} · {when}")
}

#[cfg(test)]
mod tests {

    /// Text another program chose is never read as a notification server's markup.
    #[test]
    fn markup_is_written_as_text() {
        assert_eq!(
            escaped("<a href=\"x\">Pay</a> & go"),
            "&lt;a href=\"x\"&gt;Pay&lt;/a&gt; &amp; go"
        );
    }

    /// Each alert shows its own app's icon, made for it (src-tauri/icons/notify-<app>.png):
    /// Reminders' for a reminder, Send's for a send, Skykeep's for the account's own news;
    /// each a different picture, written to a file of its own.
    #[test]
    fn each_alert_carries_its_own_apps_icon() {
        use super::Sender;
        let made = |name: &str| {
            std::fs::read(format!("{}/icons/{name}.png", env!("CARGO_MANIFEST_DIR"))).unwrap()
        };
        let expected = [
            (Sender::Skykeep, "notify"),
            (Sender::Notes, "notify-notes"),
            (Sender::Reminders, "notify-reminders"),
            (Sender::Calendar, "notify-calendar"),
            (Sender::Contacts, "notify-contacts"),
            (Sender::Drive, "notify-drive"),
            (Sender::Photos, "notify-photos"),
            (Sender::Send, "notify-send"),
        ];
        assert_eq!(
            expected.len(),
            Sender::ALL.len(),
            "every sender is named here"
        );
        for (s, file) in expected {
            assert_eq!(s.image().1, made(file).as_slice(), "{s:?} shows {file}.png");
        }
        let names: std::collections::HashSet<_> = Sender::ALL.iter().map(|s| s.image().0).collect();
        let pictures: std::collections::HashSet<_> =
            Sender::ALL.iter().map(|s| s.image().1).collect();
        assert_eq!(names.len(), Sender::ALL.len(), "a file each");
        assert_eq!(
            pictures.len(),
            Sender::ALL.len(),
            "a different picture each"
        );
    }

    /// Every alert's icon is its app's own tile filling the square, as notification servers draw
    /// it (kestrel, GNOME, KDE, mako): no transparent margin making it a size smaller than the
    /// others beside it.
    #[test]
    fn every_alert_icon_fills_its_square() {
        for s in super::Sender::ALL {
            let icon = tauri::image::Image::from_bytes(s.image().1).unwrap();
            let (w, h) = (icon.width() as usize, icon.height() as usize);
            assert_eq!(w, h, "{s:?}: square");
            let rgba = icon.rgba();
            let px = |x: usize, y: usize| rgba[(y * w + x) * 4 + 3];
            // Opaque across the middle of every edge: the tile reaches the square's sides.
            for (x, y) in [(w / 2, 1), (w / 2, h - 2), (1, h / 2), (w - 2, h / 2)] {
                assert!(
                    px(x, y) > 200,
                    "{s:?}: transparent at ({x}, {y}): a margin round the tile"
                );
            }
        }
    }

    /// Each alert is named as its app's launcher entry names it, and points the desktop at
    /// that entry: a desktop that reads the entry finds the same app (packaging/apps).
    #[test]
    fn each_alert_names_its_own_app() {
        let id = "io.github.yashwanthkamireddi.Skykeep";
        for s in super::Sender::ALL {
            let entry = s.desktop_entry(id);
            if s == super::Sender::Skykeep {
                assert_eq!(entry, id);
                assert_eq!(s.name(), "Skykeep");
                continue;
            }
            let file = format!(
                "{}/../packaging/apps/{entry}.desktop",
                env!("CARGO_MANIFEST_DIR")
            );
            let text = std::fs::read_to_string(&file).unwrap_or_else(|_| panic!("{s:?}: {file}"));
            assert!(
                text.lines().any(|l| l == format!("Name={}", s.name())),
                "{s:?}: named {} as in {file}",
                s.name()
            );
        }
    }

    /// On Windows a notice and an event's alert show their app's icon in the logo's place (the
    /// toasts notify-rust made dropped it); a notice comes quietly, an event with the chime.
    #[test]
    fn a_toast_shows_its_apps_icon() {
        let xml = super::plain_toast_xml(
            "Sent",
            "a & b",
            Some(r"C:\Users\x\notify-send.png"),
            super::Sender::Send,
            None,
        );
        assert!(xml.contains(
            r#"<image placement="appLogoOverride" src="file:///C:\Users\x\notify-send.png" alt="Send to iPhone"/>"#
        ));
        assert!(xml.contains("<text>a &amp; b</text>"));
        assert!(xml.contains(r#"<audio silent="true"/>"#));
        let event = super::plain_toast_xml(
            "Dentist",
            "Now",
            None,
            super::Sender::Calendar,
            Some("Reminder"),
        );
        assert!(event.contains(r#"<audio src="ms-winsoundevent:Notification.Reminder"/>"#));
        assert!(!event.contains("<image"));
    }

    /// One notice from each sender, sent as `tell` sends it, to a stand-in notification server
    /// on a private session bus: watched with dbus-monitor, each Notify call shows its app's
    /// name, icon file and launcher entry. Refuses the desktop's own bus, so nothing reaches a
    /// real desktop:
    /// `SKYKEEP_PRIVATE_BUS=1 dbus-run-session -- sh -c 'dbus-monitor "interface=org.freedesktop.Notifications" & sleep 1; cargo test -p quince-app -- --ignored one_notice_per_sender'`
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    #[ignore = "posts notifications: run on a private bus, as above"]
    fn one_notice_per_sender() {
        assert!(
            std::env::var_os("SKYKEEP_PRIVATE_BUS").is_some(),
            "only on a private session bus (dbus-run-session)"
        );
        struct Server;
        #[zbus::interface(name = "org.freedesktop.Notifications")]
        impl Server {
            #[allow(clippy::too_many_arguments)]
            fn notify(
                &self,
                _app: &str,
                _replaces: u32,
                _icon: &str,
                _summary: &str,
                _body: &str,
                _actions: Vec<String>,
                _hints: std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
                _timeout: i32,
            ) -> u32 {
                7
            }
        }
        let _server = zbus::blocking::connection::Builder::session()
            .unwrap()
            .name("org.freedesktop.Notifications")
            .unwrap()
            .serve_at("/org/freedesktop/Notifications", Server)
            .unwrap()
            .build()
            .unwrap();
        let dir = std::env::temp_dir().join(format!("skykeep-notices-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for s in super::Sender::ALL {
            let (name, bytes) = s.image();
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            let path = path.to_string_lossy();
            let title = format!("{s:?}");
            let notice = super::plain_notice(
                s,
                "io.github.yashwanthkamireddi.Skykeep",
                Some(&path),
                &title,
                "",
            );
            assert_eq!(crate::notices::show(&notice, |_| {}), Some(7), "{s:?}");
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// A reminder's and an event's alert, built as `show` and `show_event` build them and sent
    /// through `notices::show`. On a private bus (`SKYKEEP_PRIVATE_BUS=1 dbus-run-session --
    /// cargo test -p quince-app -- --ignored alerts_as_sent --nocapture`) a stand-in server that
    /// says it plays sounds, as kestrel does, records each Notify and the test checks every
    /// hint. With `SKYKEEP_REAL_DESKTOP=1` instead it sends the same two to the desktop's own
    /// server under the name "Skykeep (test)", for a capture with dbus-monitor, and takes them
    /// back after two seconds; nothing is read from or written to any library.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    #[ignore = "posts notifications: see above"]
    fn alerts_as_sent() {
        let real = std::env::var_os("SKYKEEP_REAL_DESKTOP").is_some();
        assert!(
            real || std::env::var_os("SKYKEEP_PRIVATE_BUS").is_some(),
            "only on a private session bus, or on purpose on the desktop's"
        );
        type Sent = (
            String,
            String,
            String,
            Vec<String>,
            Vec<(String, String)>,
            i32,
        );
        let sent: std::sync::Arc<std::sync::Mutex<Vec<Sent>>> = Default::default();
        struct Server(std::sync::Arc<std::sync::Mutex<Vec<Sent>>>);
        #[zbus::interface(name = "org.freedesktop.Notifications")]
        impl Server {
            #[allow(clippy::too_many_arguments)]
            fn notify(
                &self,
                app: &str,
                _replaces: u32,
                _icon: &str,
                summary: &str,
                body: &str,
                actions: Vec<String>,
                hints: std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
                timeout: i32,
            ) -> u32 {
                let mut hints: Vec<(String, String)> = hints
                    .into_iter()
                    .map(|(k, v)| (k, format!("{v:?}")))
                    .collect();
                hints.sort();
                let mut sent = self.0.lock().unwrap();
                sent.push((
                    app.into(),
                    summary.into(),
                    body.into(),
                    actions,
                    hints,
                    timeout,
                ));
                u32::try_from(sent.len()).unwrap()
            }
            fn get_capabilities(&self) -> Vec<&'static str> {
                vec!["body", "actions", "persistence", "sound"]
            }
            fn close_notification(&self, _id: u32) {}
        }
        let _server = (!real).then(|| {
            zbus::blocking::connection::Builder::session()
                .unwrap()
                .name("org.freedesktop.Notifications")
                .unwrap()
                .serve_at("/org/freedesktop/Notifications", Server(sent.clone()))
                .unwrap()
                .build()
                .unwrap()
        });
        words::set(words::Lang::En);
        let id = "io.github.yashwanthkamireddi.Skykeep";
        let mut reminder = reminder_notice(id, None, "Skykeep test reminder", "Notes of it");
        let mut event = event_notice(
            id,
            None,
            "Skykeep test event",
            "In 15 minutes · 4:30 PM\nRoom 4",
        );
        if real {
            for n in [&mut reminder, &mut event] {
                n.app_name = "Skykeep (test)";
                n.desktop_entry = None;
            }
        }
        let shown: Vec<u32> = [reminder, event]
            .iter()
            .map(|n| crate::notices::show(n, |_| {}).expect("the server took it"))
            .collect();
        if real {
            let server = crate::notices::server().expect("a server");
            println!("shown by {server} as {shown:?}");
            std::thread::sleep(std::time::Duration::from_secs(2));
            for n in shown {
                crate::notices::close(n, &server);
            }
            return;
        }
        let sent = sent.lock().unwrap();
        for s in sent.iter() {
            println!("{s:?}");
        }
        let (app, summary, body, actions, hints, timeout) = &sent[0];
        assert_eq!(
            (app.as_str(), summary.as_str(), body.as_str()),
            ("Skykeep Reminders", "Skykeep test reminder", "Notes of it")
        );
        assert_eq!(
            actions,
            &[
                "default",
                "Open",
                "complete",
                "Mark as Completed",
                "snooze",
                "Remind Me in 1 Hour",
                "snooze-tomorrow",
                "Remind Me Tomorrow"
            ]
        );
        let hint = |hints: &[(String, String)], k: &str| {
            hints
                .iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.clone())
        };
        assert!(hint(hints, "sound-name")
            .unwrap()
            .contains("message-new-instant"));
        assert!(
            hint(hints, "suppress-sound").is_none(),
            "the server sounds it"
        );
        assert!(hint(hints, "resident").unwrap().contains("true"));
        assert!(hint(hints, "desktop-entry")
            .unwrap()
            .contains(&format!("{id}.Reminders")));
        assert_eq!(*timeout, 0, "kept until answered");
        let (app, _, body, actions, hints, timeout) = &sent[1];
        assert_eq!(app, "Skykeep Calendar");
        assert!(body.ends_with("\nRoom 4"));
        assert_eq!(actions, &["default", "Open"]);
        assert!(hint(hints, "sound-name")
            .unwrap()
            .contains("message-new-instant"));
        assert!(hint(hints, "resident").unwrap().contains("true"));
        assert_eq!(*timeout, 0, "kept until closed");
    }

    #[test]
    fn an_all_day_alert_names_the_day_not_the_hours() {
        let zone = jiff::tz::TimeZone::get("Asia/Kolkata").unwrap();
        // Midnight on 2 November 2026 in Kolkata.
        let midnight = jiff::civil::date(2026, 11, 2)
            .to_zoned(zone.clone())
            .unwrap()
            .timestamp()
            .as_second();
        let event = quince_core::calendar::Event {
            title: "Trip".into(),
            starts_at: midnight,
            ends_at: midnight + 86_400,
            all_day: true,
            ..Default::default()
        };
        assert_eq!(
            super::event_lead(&event, -540, &zone, true, words::Lang::En),
            "Today"
        );
        assert_eq!(
            super::event_lead(&event, 900, &zone, true, words::Lang::En),
            "Tomorrow"
        );
        assert_eq!(
            super::event_lead(&event, 2340, &zone, true, words::Lang::En),
            "In 2 days"
        );
        assert_eq!(
            super::event_lead(&event, 9540, &zone, true, words::Lang::En),
            "In 7 days"
        );
    }

    #[test]
    fn a_timed_alert_says_when_on_this_computers_clock() {
        let zone = jiff::tz::TimeZone::get("Asia/Kolkata").unwrap();
        let start = jiff::civil::date(2026, 11, 2)
            .at(16, 30, 0, 0)
            .to_zoned(zone.clone())
            .unwrap()
            .timestamp()
            .as_second();
        let event = quince_core::calendar::Event {
            starts_at: start,
            ends_at: start + 3_600,
            ..Default::default()
        };
        assert_eq!(
            super::event_lead(&event, 15, &zone, true, words::Lang::En),
            "In 15 minutes · 4:30 PM"
        );
        assert_eq!(
            super::event_lead(&event, 60, &zone, false, words::Lang::En),
            "In 1 hour · 16:30"
        );
        assert_eq!(
            super::event_lead(&event, 0, &zone, false, words::Lang::En),
            "Now · 16:30"
        );
    }

    #[test]
    fn an_on_the_day_alert_is_looked_for_after_its_event_starts() {
        let midnight = 1_793_000_000;
        // 9 AM, when the alert rings, and 2 PM, five hours late after a sleep: the event that
        // started at midnight is still among those looked at.
        for at in [midnight + 9 * 3_600, midnight + 14 * 3_600] {
            assert!(super::coming_from(at) <= midnight);
        }
    }

    #[test]
    fn alerts_of_events_no_longer_coming_are_let_go_of() {
        let mut known: std::collections::HashMap<String, ()> =
            [("past".to_string(), ()), ("soon".to_string(), ())].into();
        let soon = quince_core::calendar::Event {
            guid: "soon".into(),
            ..Default::default()
        };
        super::forget_gone(&mut known, &[soon]);
        assert_eq!(known.keys().collect::<Vec<_>>(), ["soon"]);
    }

    #[test]
    fn an_alert_rings_unless_settings_turned_it_off() {
        let mut library = quince_core::Library::in_memory().unwrap();
        assert!(allowed(&library, EVENT_ALERTS), "on until turned off");
        library.set_state(EVENT_ALERTS, "off").unwrap();
        assert!(!allowed(&library, EVENT_ALERTS));
        assert!(
            allowed(&library, REMINDER_ALERTS),
            "one switch does not turn off the other"
        );
        library.set_state(EVENT_ALERTS, "on").unwrap();
        assert!(allowed(&library, EVENT_ALERTS));
    }

    use super::*;
    use quince_core::alarms::{Alarm, AlarmTrigger};
    use quince_core::reminders::{Reminder, ReminderList};

    fn library_with(fires: &[(&str, i64)]) -> quince_core::Library {
        let dir = tempfile::tempdir().unwrap();
        let mut lib = quince_core::Library::open(&dir.keep()).unwrap();
        lib.put_reminder_lists(&[ReminderList {
            guid: "L".into(),
            title: "Home".into(),
            enabled: true,
            ..Default::default()
        }])
        .unwrap();
        let mut reminders = Vec::new();
        let mut alarms = Vec::new();
        let mut triggers = Vec::new();
        for (id, at) in fires {
            reminders.push(Reminder {
                guid: format!("R{id}"),
                list_guid: "L".into(),
                title: format!("Do {id}"),
                ..Default::default()
            });
            alarms.push(Alarm {
                id: format!("A{id}"),
                reminder_guid: format!("R{id}"),
                trigger_id: format!("T{id}"),
                acknowledged_at: None,
            });
            triggers.push(AlarmTrigger {
                id: format!("T{id}"),
                fires_at: *at,
            });
        }
        lib.put_reminders(&reminders).unwrap();
        lib.put_alarms(&alarms, &triggers, &[], true).unwrap();
        lib
    }

    fn alert(due_then: Option<Option<i64>>) -> Answered {
        Answered {
            reminder: "R a/b&c".into(),
            list: "L".into(),
            due_then,
        }
    }

    fn launched(uri: &str) -> Vec<String> {
        vec![r"C:\Program Files\Skykeep\skykeep.exe".into(), uri.into()]
    }

    #[test]
    fn a_press_on_a_toast_comes_back_as_it_was_sent() {
        for due_then in [Some(Some(1_700_000_000)), Some(None), None] {
            for action in ["complete", "snooze", "snooze-tomorrow", "default"] {
                let uri = answer_uri(action, &alert(due_then));
                assert_eq!(
                    asked(&launched(&uri)),
                    Some(Asked::Reminder(action.to_string(), alert(due_then)))
                );
            }
        }
        // Windows may hand the scheme back in another case, or with a slash after the action.
        assert!(matches!(
            asked(&launched("SKYKEEP-ALERT:complete/?r=R1&l=L&d=5")),
            Some(Asked::Reminder(a, _)) if a == "complete"
        ));
        // Anything else is not a press: another action, no reminder, a bad date, or the
        // address in the program's own place on the line.
        assert_eq!(asked(&launched("skykeep-alert:delete?r=R1&l=L")), None);
        assert_eq!(asked(&launched("skykeep-alert:complete?l=L")), None);
        assert_eq!(asked(&launched("skykeep-alert:complete?r=R1&d=soon")), None);
        assert_eq!(asked(&["skykeep-alert:complete?r=R1".to_string()]), None);
        assert_eq!(asked(&launched("--complete-reminder")), None);
    }

    /// A click on an event's toast opens that event in Calendar, through the protocol: it
    /// used to be a plain toast that went in seconds and opened nothing.
    #[test]
    fn a_click_on_an_events_toast_opens_the_event() {
        let event = quince_core::calendar::Event {
            guid: "E 1/2".into(),
            calendar_guid: "home".into(),
            title: "Dentist & co".into(),
            starts_at: 1_800_000_000,
            ..Default::default()
        };
        let xml = event_toast_xml("Dentist & co", "In 15 minutes", None, &event);
        assert!(
            xml.contains(r#"launch="skykeep-alert:event?e=E%201%2F2&amp;c=home&amp;t=1800000000""#)
        );
        assert!(xml.contains(r#"scenario="reminder""#), "stays until closed");
        assert!(xml.contains(r#"<action activationType="system" arguments="dismiss" content=""/>"#));
        assert!(xml.contains(r#"<audio src="ms-winsoundevent:Notification.Reminder"/>"#));
        assert!(xml.contains("<text>Dentist &amp; co</text>"));
        assert_eq!(
            asked(&launched(&event_uri(&event))),
            Some(Asked::Event {
                event: "E 1/2".into(),
                calendar: "home".into(),
                at: 1_800_000_000
            })
        );
        assert_eq!(asked(&launched("skykeep-alert:event?e=E&c=home")), None);
    }

    #[test]
    fn every_press_on_a_reminders_toast_is_a_protocol_launch() {
        words::set(words::Lang::En);
        let xml = toast_xml(
            "Milk & <eggs>",
            "say \"now\"",
            Some(r"C:\Users\a\icon.png"),
            &alert(Some(Some(5))),
        );
        // Each press goes through the protocol, the toast itself included.
        assert_eq!(xml.matches(r#"activationType="protocol""#).count(), 4);
        assert!(xml.contains(r#"launch="skykeep-alert:default?r=R%20a%2Fb%26c&amp;l=L&amp;d=5""#));
        assert!(
            xml.contains(r#"arguments="skykeep-alert:complete?r=R%20a%2Fb%26c&amp;l=L&amp;d=5""#)
        );
        assert!(xml.contains(r#"arguments="skykeep-alert:snooze?"#));
        assert!(xml.contains(r#"content="Remind Me Tomorrow" activationType="protocol" arguments="skykeep-alert:snooze-tomorrow?"#));
        // What the person wrote can't break out of the XML.
        assert!(xml.contains("<text>Milk &amp; &lt;eggs&gt;</text>"));
        assert!(xml.contains("<text>say &quot;now&quot;</text>"));
        assert!(xml.contains(r#"src="file:///C:\Users\a\icon.png""#));
    }

    /// The buttons are in the window's language: they were English whatever it spoke.
    #[test]
    fn an_alerts_buttons_are_in_the_windows_language() {
        words::set(words::Lang::De);
        let labels: Vec<_> = reminder_actions().into_iter().map(|(_, l)| l).collect();
        assert_eq!(
            labels,
            [
                "Öffnen",
                "Als erledigt markieren",
                "In 1 Stunde erinnern",
                "Morgen erinnern"
            ]
        );
        let xml = toast_xml("Milch", "", None, &alert(None));
        assert!(xml.contains(r#"content="Als erledigt markieren""#));
        words::set(words::Lang::En);
    }

    /// "Remind Me Tomorrow" is the same time on the next day by this computer's clock, across
    /// a change of the clocks overnight too.
    #[test]
    fn tomorrow_is_the_same_time_on_the_next_day() {
        let zone = jiff::tz::TimeZone::get("America/Chicago").unwrap();
        let at = |d: i8, h: i8| {
            jiff::civil::date(2026, 11, d)
                .at(h, 30, 0, 0)
                .to_zoned(zone.clone())
                .unwrap()
                .timestamp()
                .as_second()
        };
        assert_eq!(tomorrow_same_time(at(2, 9), &zone), at(3, 9));
        // The clocks went back early on 1 November 2026: that night had 25 hours.
        let oct31 = jiff::civil::date(2026, 10, 31)
            .at(9, 30, 0, 0)
            .to_zoned(zone.clone())
            .unwrap()
            .timestamp()
            .as_second();
        assert_eq!(tomorrow_same_time(oct31, &zone), at(1, 9));
        assert_eq!(at(1, 9) - oct31, 25 * 3_600);
    }

    /// A change wakes both tasks — reminders' and Calendar's — however many there are; with
    /// one `Notify` between them, one change woke one task, and the other slept on.
    #[test]
    fn a_change_wakes_every_task() {
        let reminders = WAKE.subscribe();
        let calendar = WAKE.subscribe();
        assert!(!reminders.has_changed().unwrap() && !calendar.has_changed().unwrap());
        changed();
        assert!(reminders.has_changed().unwrap(), "reminders' task wakes");
        assert!(calendar.has_changed().unwrap(), "and Calendar's");
    }

    /// An alert the desktop could not take is tried again while it is still worth saying and
    /// still true: not once the reminder is done, nor hours too late.
    #[test]
    fn an_alert_not_taken_is_tried_again_while_it_still_holds() {
        let now = 10_000_000;
        let mut lib = library_with(&[("soon", now - 60), ("done", now - 60), ("old", now)]);
        let due = |id: &str, at: i64| DueAlarm {
            key: format!("A{id}"),
            reminder_guid: format!("R{id}"),
            list_guid: "L".into(),
            title: format!("Do {id}"),
            notes: None,
            list_title: None,
            fires_at: at,
        };
        lib.put_reminders(&[Reminder {
            guid: "Rdone".into(),
            list_guid: "L".into(),
            title: "Do done".into(),
            completed_at: Some(now - 10),
            ..Default::default()
        }])
        .unwrap();
        let event = |minutes_ago: i64| {
            Undelivered::Event(
                quince_core::calendar::Event {
                    guid: format!("E{minutes_ago}"),
                    starts_at: now - minutes_ago * 60,
                    ..Default::default()
                },
                0,
            )
        };
        let again = retry_which(
            &lib,
            now,
            vec![
                Undelivered::Reminder(due("soon", now - 60)),
                Undelivered::Reminder(due("done", now - 60)),
                Undelivered::Reminder(due("old", now - STILL_WORTH_SAYING - 1)),
                event(5),
                event(60 * 24),
            ],
        );
        let names: Vec<String> = again
            .iter()
            .map(|u| match u {
                Undelivered::Reminder(d) => d.reminder_guid.clone(),
                Undelivered::Event(e, _) => e.guid.clone(),
            })
            .collect();
        assert_eq!(names, ["Rsoon", "E5"]);
    }

    fn on_screen(reminder: &str, id: u32, server: Option<&str>) -> OnScreen {
        OnScreen {
            alert: Answered {
                reminder: reminder.into(),
                list: "L".into(),
                due_then: Some(None),
            },
            id,
            server: server.map(str::to_string),
        }
    }

    /// An alert left on screen by the last run is still known after a restart while the same
    /// notification server shows it; one from a server since restarted is gone with it, and
    /// its id may be another app's now.
    #[test]
    fn alerts_on_screen_outlive_a_restart_of_skykeep_not_of_the_server() {
        let kept = vec![
            on_screen("Ra", 1, Some(":1.40")),
            on_screen("Rb", 2, Some(":1.40")),
            on_screen("Rc", 3, Some(":1.12")),
        ];
        let still: Vec<_> = still_on_screen(kept.clone(), Some(":1.40"))
            .into_iter()
            .map(|o| o.alert.reminder)
            .collect();
        assert_eq!(still, ["Ra", "Rb"]);
        assert!(
            still_on_screen(kept, None).is_empty(),
            "no server, none shown"
        );
        // Windows' toasts (no server) outlive Skykeep.
        let toasts = vec![on_screen("Ra", 0, None)];
        assert_eq!(still_on_screen(toasts, None).len(), 1);
        // Kept in the library as JSON, and read back as it was.
        let mut lib = quince_core::Library::in_memory().unwrap();
        // Each kind of due date survives: none, a date, and not read.
        for due_then in [Some(None), Some(Some(1_800_000_000)), None] {
            let mut on = on_screen("Ra", 1, Some(":1.40"));
            on.alert.due_then = due_then;
            let shown: Shown = [("Ra".to_string(), on.clone())].into();
            save(&mut lib, &shown);
            let back: Vec<OnScreen> =
                serde_json::from_str(&lib.state(SHOWN_KEY).unwrap().unwrap()).unwrap();
            assert_eq!(back, [on]);
        }
    }

    #[test]
    fn an_alert_is_withdrawn_once_its_reminder_is_done_or_moved_on() {
        let mut lib = library_with(&[("a", 1), ("b", 2), ("c", 3), ("d", 4)]);
        let mut shown: Shown = HashMap::new();
        for (guid, id) in [("Ra", 1), ("Rb", 2), ("Rc", 3), ("Rd", 4)] {
            shown.insert(guid.into(), on_screen(guid, id, Some(":1.40")));
        }
        // Nothing has changed: every alert stays.
        assert!(gone_by(&lib, &mut shown).is_empty());
        // On the iPhone: a completed, b moved on to its next date, d deleted; c untouched.
        let put = |guid: &str, completed_at: Option<i64>, due_at: Option<i64>| Reminder {
            guid: guid.into(),
            list_guid: "L".into(),
            title: format!("Do {guid}"),
            completed_at,
            due_at,
            ..Default::default()
        };
        lib.put_reminders(&[put("Ra", Some(10), None), put("Rb", None, Some(86_400))])
            .unwrap();
        lib.forget_reminders(&["Rd".to_string()], &[]).unwrap();
        let mut gone: Vec<(String, u32)> = gone_by(&lib, &mut shown)
            .into_iter()
            .map(|o| (o.alert.reminder, o.id))
            .collect();
        gone.sort();
        assert_eq!(
            gone,
            [
                ("Ra".to_string(), 1),
                ("Rb".to_string(), 2),
                ("Rd".to_string(), 4)
            ]
        );
        // Each is taken back once; the one still due is kept.
        assert_eq!(shown.keys().collect::<Vec<_>>(), ["Rc"]);
        assert!(gone_by(&lib, &mut shown).is_empty());
    }
    #[test]
    fn a_due_alert_is_taken_once_and_the_next_is_named() {
        let mut lib = library_with(&[("now", 1_000_000), ("later", 1_003_600)]);
        let (ring, next) = take_due(&mut lib, 1_000_000);
        assert_eq!(
            ring.iter().map(|d| d.title.as_str()).collect::<Vec<_>>(),
            ["Do now"]
        );
        assert_eq!(next, Some(1_003_600));
        // A second wake at the same moment — resume and a pass together — rings nothing.
        let (again, _) = take_due(&mut lib, 1_000_000);
        assert!(again.is_empty());
    }

    #[test]
    fn missed_while_away_rings_once_but_long_gone_stays_quiet() {
        let now = 10_000_000;
        let mut lib = library_with(&[
            ("an hour ago", now - 3_600),
            ("last week", now - 7 * 86_400),
        ]);
        let (ring, _) = take_due(&mut lib, now);
        assert_eq!(
            ring.iter().map(|d| d.title.as_str()).collect::<Vec<_>>(),
            ["Do an hour ago"]
        );
        // And the old one is recorded, not left to surface later.
        assert!(lib.due_alarms(now).unwrap().is_empty());
    }
}
