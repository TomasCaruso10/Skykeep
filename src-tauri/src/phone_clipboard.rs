//! Copy on the iPhone, paste here; copy here, paste on the iPhone — through iCloud, with nothing
//! installed on the iPhone. Apple's Universal Clipboard is for devices holding the account's
//! own keys; this is the same reach over a Reminders list both sides already sync, "Skykeep
//! Clipboard", and two Shortcuts on the iPhone (iOS's own app) on Back Tap:
//!
//! - **iPhone → here.** "Copy to PC" adds the iPhone's clipboard to the list as a reminder.
//!   Apple's push says so within a second (push.rs); its words go on this computer's clipboard
//!   and the reminder is deleted.
//! - **Here → iPhone.** Each text copied here is the list's one "From PC" reminder (its notes),
//!   kept two minutes, as Universal Clipboard keeps a copy. "Paste from PC" copies its notes.
//!
//! Off until turned on in Settings › iPhone. A copy a password manager marks as a password is
//! never sent (wl_clipboard.rs; on Windows, the formats Windows' own clipboard history obeys),
//! and text put here from the iPhone is never sent back.

use crate::{outbox, Data};
use quince_icloud::reminders::ReminderEdit;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once};
use std::time::Duration;
use tauri::{AppHandle, Listener, Manager};
use tokio::sync::mpsc;

/// Whether it is on, kept in the library's app state.
pub const ENABLED: &str = "settings.phone.clipboard";
/// The list both sides meet in. Its name is what the Shortcuts look for.
pub const LIST: &str = "Skykeep Clipboard";
/// The reminder that carries this computer's copy.
pub const FROM_PC: &str = "From PC";
/// How long a copy waits for the iPhone, as Universal Clipboard's does.
const KEEP: Duration = Duration::from_secs(120);
/// The most text sent: a reminder's notes are not a file transfer.
const MOST: usize = 64 * 1024;
/// A burst of copies (an editor's, a browser's) sent once, as it ends.
const SETTLE: Duration = Duration::from_millis(400);

static ON: AtomicBool = AtomicBool::new(false);

/// Whether it is on now.
pub fn is_on() -> bool {
    ON.load(Ordering::SeqCst)
}
/// The text last put on either side: never sent back to where it came from.
static LAST: Mutex<Option<String>> = Mutex::new(None);

fn same_as_last(text: &str) -> bool {
    LAST.lock().unwrap_or_else(|e| e.into_inner()).as_deref() == Some(text)
}

fn remember(text: &str) {
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(text.to_string());
}

/// Whether this computer can see what is copied on it with no window of Skykeep's focused —
/// what sending to the iPhone needs. Receiving from the iPhone works everywhere.
pub fn watchable() -> bool {
    #[cfg(target_os = "linux")]
    return quince_desktop::wl_clipboard::offered() || x11();
    #[cfg(not(target_os = "linux"))]
    true
}

#[cfg(target_os = "linux")]
fn x11() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_some()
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

/// Turned on: the list made if missing, any copy left from before taken away, and both sides
/// watched from now on.
pub fn start(app: &AppHandle) {
    ON.store(true, Ordering::SeqCst);
    static WATCHING: Once = Once::new();
    WATCHING.call_once(|| {
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        watch_here(app, tx);
        tauri::async_runtime::spawn(send_copies(app.clone(), rx));
        let listening = app.clone();
        app.listen(crate::SYNCED, move |_| {
            let app = listening.clone();
            tauri::async_runtime::spawn(async move { take_from_iphone(&app).await });
        });
    });
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if list(&app).await.is_some() {
            clear_ours(&app, None).await;
            take_from_iphone(&app).await;
        }
    });
}

/// Turned off: nothing more is sent or taken; this computer's copy leaves iCloud now.
pub fn stop(app: &AppHandle) {
    ON.store(false, Ordering::SeqCst);
    let app = app.clone();
    tauri::async_runtime::spawn(async move { clear_ours(&app, None).await });
}

fn watch_here(app: &AppHandle, tx: mpsc::UnboundedSender<String>) {
    let told = move |text: String| {
        if ON.load(Ordering::SeqCst) {
            let _ = tx.send(text);
        }
    };
    #[cfg(target_os = "linux")]
    {
        if !quince_desktop::wl_clipboard::watch(told.clone()) && x11() {
            x11_watch(app, told);
        }
    }
    #[cfg(windows)]
    {
        let _ = app;
        win::watch(told);
    }
}

/// X11: GTK hears every change of owner, focused or not.
#[cfg(target_os = "linux")]
fn x11_watch(app: &AppHandle, told: impl Fn(String) + Send + Sync + Clone + 'static) {
    let _ = app.run_on_main_thread(move || {
        use gtk::glib::prelude::ObjectExt as _;
        let board = gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD);
        board.connect_local("owner-change", false, move |values| {
            let board = values.first()?.get::<gtk::Clipboard>().ok()?;
            let told = told.clone();
            // A password manager's copy carries this mark; such a copy is never read.
            let mark = gdk::Atom::intern("x-kde-passwordManagerHint");
            board.request_contents(&mark, move |board, marked| {
                if marked.length() > 0 {
                    return;
                }
                board.request_text(move |_, text| {
                    if let Some(text) = text.filter(|t| !t.trim().is_empty()) {
                        told(text.to_string());
                    }
                });
            });
            None
        });
    });
}

async fn send_copies(app: AppHandle, mut rx: mpsc::UnboundedReceiver<String>) {
    while let Some(mut text) = rx.recv().await {
        tokio::time::sleep(SETTLE).await;
        while let Ok(newer) = rx.try_recv() {
            text = newer;
        }
        if !ON.load(Ordering::SeqCst) || same_as_last(&text) || text.len() > MOST {
            continue;
        }
        remember(&text);
        send_to_iphone(&app, text).await;
    }
}

/// The list both sides meet in, made when there is none yet.
async fn list(app: &AppHandle) -> Option<String> {
    let data = app.state::<Data>();
    let find = || async {
        data.0
            .read(|l| l.reminder_lists())
            .await
            .ok()?
            .into_iter()
            .find(|l| l.title == LIST)
            .map(|l| l.guid)
    };
    if let Some(guid) = find().await {
        return Some(guid);
    }
    let auth = app.state::<crate::Auth>();
    let (http, root, params) = crate::cloudkit_context(&auth).await.ok()?;
    quince_icloud::reminders::create_list_cloudkit(&http, &root, params.clone(), LIST)
        .await
        .ok()?;
    crate::resync_reminders(&http, &root, params, &data)
        .await
        .ok()?;
    find().await
}

async fn send_to_iphone(app: &AppHandle, text: String) {
    let Some(list_guid) = list(app).await else {
        return;
    };
    let data = app.state::<Data>();
    let made = {
        let mut l = data.0.lock().await;
        outbox::record_reminder_create(
            &mut l,
            &outbox::Create {
                list_guid,
                title: FROM_PC.into(),
                due_at: None,
                all_day: None,
                flagged: None,
            },
        )
        .and_then(|guid| {
            let Some(r) = l.reminder(&guid)? else {
                return Ok(None);
            };
            outbox::record_reminder_edit(
                &mut l,
                &r,
                &ReminderEdit {
                    notes: Some(Some(text)),
                    ..ReminderEdit::default()
                },
            )?;
            Ok(Some(guid))
        })
    };
    let Ok(Some(guid)) = made else { return };
    // One copy at a time: the one before goes now, this one after `KEEP`.
    clear_ours(app, Some(&guid)).await;
    outbox::kick();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(KEEP).await;
        delete(&app, |r| r.guid == guid).await;
    });
}

/// This computer's copies taken out of iCloud, but for `keep`.
async fn clear_ours(app: &AppHandle, keep: Option<&str>) {
    delete(app, |r| r.title == FROM_PC && Some(r.guid.as_str()) != keep).await;
}

/// The list's reminders that `which` picks, deleted; answers them as they were.
async fn delete(
    app: &AppHandle,
    which: impl Fn(&quince_core::reminders::Reminder) -> bool,
) -> Vec<quince_core::reminders::Reminder> {
    let data = app.state::<Data>();
    let mut l = data.0.lock().await;
    let Some(list) = l
        .reminder_lists()
        .ok()
        .and_then(|ls| ls.into_iter().find(|x| x.title == LIST))
    else {
        return Vec::new();
    };
    let gone: Vec<_> = l
        .reminders_in(&list.guid, true)
        .unwrap_or_default()
        .into_iter()
        .filter(|r| which(r))
        .collect();
    for r in &gone {
        let _ = outbox::record_reminder_delete_kept(&mut l, r);
    }
    drop(l);
    if !gone.is_empty() {
        outbox::kick();
    }
    gone
}

/// What the iPhone copied, put on this computer's clipboard; taken out of iCloud once here.
async fn take_from_iphone(app: &AppHandle) {
    if !ON.load(Ordering::SeqCst) {
        return;
    }
    let taken = delete(app, |r| r.title != FROM_PC).await;
    // The newest last; a reminder's notes are its text when it has any, else its title (a
    // Shortcut's "Add New Reminder" puts what it is given in the title).
    let Some(text) = taken
        .into_iter()
        .rev()
        .find_map(|r| {
            r.notes
                .filter(|n| !n.trim().is_empty())
                .or_else(|| Some(r.title).filter(|t| !t.trim().is_empty()))
        })
    else {
        return;
    };
    remember(&text);
    crate::phone::copy_text(app, text);
}

/// Windows: a message-only window told of each change to the clipboard
/// (`AddClipboardFormatListener`), on a thread of its own.
#[cfg(windows)]
mod win {
    use std::sync::OnceLock;
    use windows::core::w;
    use windows::Win32::Foundation::{HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::DataExchange::{
        AddClipboardFormatListener, CloseClipboard, GetClipboardData, IsClipboardFormatAvailable,
        OpenClipboard, RegisterClipboardFormatW,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows::Win32::System::Ole::CF_UNICODETEXT;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW,
        HWND_MESSAGE, MSG, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLIPBOARDUPDATE, WNDCLASSW,
    };

    type Told = Box<dyn Fn(String) + Send + Sync>;
    static TOLD: OnceLock<Told> = OnceLock::new();

    pub fn watch(told: impl Fn(String) + Send + Sync + 'static) {
        if TOLD.set(Box::new(told)).is_err() {
            return;
        }
        std::thread::spawn(|| {
            // SAFETY: a window class and a message-only window made and used on this thread
            // alone, as Win32 asks; the message loop runs until the process ends.
            unsafe {
                let Ok(module) = GetModuleHandleW(None) else {
                    return;
                };
                let instance = HINSTANCE(module.0);
                let class = WNDCLASSW {
                    lpfnWndProc: Some(on_message),
                    hInstance: instance,
                    lpszClassName: w!("SkykeepClipboardWatch"),
                    ..Default::default()
                };
                RegisterClassW(&class);
                let Ok(hwnd) = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("SkykeepClipboardWatch"),
                    w!(""),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    Some(instance),
                    None,
                ) else {
                    return;
                };
                if AddClipboardFormatListener(hwnd).is_err() {
                    return;
                }
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
        });
    }

    extern "system" fn on_message(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        if msg == WM_CLIPBOARDUPDATE {
            if let (Some(text), Some(told)) = (read(hwnd), TOLD.get()) {
                told(text);
            }
            return LRESULT(0);
        }
        // SAFETY: every other message handled as Windows does by default.
        unsafe { DefWindowProcW(hwnd, msg, w, l) }
    }

    /// The text copied, unless it is marked as not for clipboard history or the cloud — how
    /// password managers mark a password on Windows.
    fn read(hwnd: HWND) -> Option<String> {
        // SAFETY: the clipboard opened, read and closed on this one thread; the text's memory is
        // read only between its lock and unlock, never past its size.
        unsafe {
            let marked = |name: windows::core::PCWSTR| {
                let format = RegisterClipboardFormatW(name);
                format != 0 && IsClipboardFormatAvailable(format).is_ok()
            };
            if marked(w!("ExcludeClipboardContentFromMonitorProcessing"))
                || marked(w!("Clipboard Viewer Ignore"))
            {
                return None;
            }
            IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT.0)).ok()?;
            // Another program may hold it a moment longer.
            let mut opened = false;
            for _ in 0..5 {
                if OpenClipboard(Some(hwnd)).is_ok() {
                    opened = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            if !opened {
                return None;
            }
            let text = (|| {
                let handle = GetClipboardData(u32::from(CF_UNICODETEXT.0)).ok()?;
                let memory = HGLOBAL(handle.0);
                let units = GlobalSize(memory) / 2;
                let at = GlobalLock(memory).cast::<u16>();
                if at.is_null() {
                    return None;
                }
                let all = std::slice::from_raw_parts(at, units);
                let end = all.iter().position(|&u| u == 0).unwrap_or(units);
                let text = String::from_utf16_lossy(&all[..end]);
                let _ = GlobalUnlock(memory);
                Some(text)
            })();
            let _ = CloseClipboard();
            text.filter(|t| !t.trim().is_empty())
        }
    }
}
