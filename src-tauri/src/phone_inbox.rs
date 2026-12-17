//! Files from the iPhone, through iCloud Drive: Share › Save to Files › iCloud Drive ›
//! "To <this computer>", and seconds later the file is in this computer's Downloads with a
//! notification, as AirDrop puts it in a Mac's. Locked phone in a pocket, another network,
//! across town: iOS uploads it the way it uploads everything to iCloud. Nothing is installed on
//! the iPhone and nothing is paired.
//!
//! Drive's change feed (drive_watch.rs) names the folder within its next check, quicker while
//! this is on; each file there is downloaded whole into Downloads, then deleted from iCloud
//! (into Recently Deleted, where it stays 30 days), so the folder is only ever a doorway. A file
//! that can't be saved is left where it is and tried again; never deleted unsaved.
//!
//! Off until turned on in Settings › iPhone; turning it on makes the folder.

use crate::{saving, Data};
use quince_core::drive::DriveItem;
use quince_vfs::{Remote, ROOT};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, Once};
use std::time::Duration;
use tauri::{AppHandle, Listener, Manager};

/// Whether it is on, kept in the library's app state.
pub const ENABLED: &str = "settings.phone.inbox";
/// The folder this made, by its id: its own, whatever else comes to have the name.
const MADE: &str = "phone.inbox.folder";
/// How often Drive is asked whether it moved while this is on and no Drive window is in front:
/// a sent file is here within about this long (1 minute otherwise, push.rs).
pub const LOOK_EVERY: Duration = Duration::from_secs(10);
/// A file that could not be saved is tried again this long after, this many times, then said.
const RETRY: Duration = Duration::from_secs(30);
const TRIES: u32 = 4;

static ON: AtomicBool = AtomicBool::new(false);
/// The folder's id in iCloud Drive, once found or made.
static FOLDER: Mutex<Option<String>> = Mutex::new(None);
/// One taking at a time: two would download the same file twice.
static TAKING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// The files each notification is about, by its key: a press may only open what arrived.
static RECEIVED: Mutex<Vec<(u32, Vec<PathBuf>)>> = Mutex::new(Vec::new());
static KEYS: AtomicU32 = AtomicU32::new(1);

pub fn is_on() -> bool {
    ON.load(Ordering::SeqCst)
}

/// "To <this computer's name>", as the iPhone's Files app lists it beside "From <name>".
pub fn folder_name() -> String {
    format!("To {}", crate::send::computer_name())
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

/// Turned on: the folder made if missing, anything already in it taken, and Drive's changes
/// heard from now on.
pub fn start(app: &AppHandle) {
    ON.store(true, Ordering::SeqCst);
    static LISTENING: Once = Once::new();
    LISTENING.call_once(|| {
        let listening = app.clone();
        app.listen(crate::drive_watch::CHANGED, move |event| {
            let Ok(folders) = serde_json::from_str::<Vec<String>>(event.payload()) else {
                return;
            };
            let ours = FOLDER.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if ours.is_some_and(|f| folders.contains(&f)) {
                let app = listening.clone();
                take_soon(&app);
            }
        });
    });
    crate::push::wake();
    let app = app.clone();
    take_soon(&app);
}

/// Turned off: nothing more is taken. The folder stays (it is the person's), empty.
pub fn stop() {
    ON.store(false, Ordering::SeqCst);
}

/// The folder in iCloud Drive: the one this made (its id kept in the library), else one of the
/// name that is empty, else made. A folder of the name with someone's files in it is never
/// taken over: its files would be moved out of iCloud. `None` while signed out or offline.
async fn folder(app: &AppHandle, remote: &dyn Remote) -> Option<String> {
    if let Some(id) = FOLDER.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        return Some(id);
    }
    let data = app.state::<Data>();
    let made: Option<String> = data.0.lock().await.state(MADE).ok().flatten();
    let name = folder_name();
    let root = remote.list(ROOT).await.ok()?;
    let mut found = None;
    for item in root.iter().filter(|i| i.is_container()) {
        if made.as_deref() == Some(item.drivewsid.as_str()) {
            found = Some(item.drivewsid.clone());
            break;
        }
        if found.is_none()
            && item.display_name().eq_ignore_ascii_case(&name)
            && remote.list(&item.drivewsid).await.ok()?.is_empty()
        {
            found = Some(item.drivewsid.clone());
        }
    }
    let id = match found {
        Some(id) => id,
        None if root
            .iter()
            .any(|i| i.is_container() && i.display_name().eq_ignore_ascii_case(&name)) =>
        {
            static SAID: Once = Once::new();
            SAID.call_once(|| {
                crate::alerts::tell(
                    app,
                    crate::alerts::Sender::Drive,
                    &format!("\u{201c}{name}\u{201d} is already in iCloud Drive"),
                    "Rename that folder, then turn Files from iPhone off and on again.",
                );
            });
            return None;
        }
        None => {
            let parent = DriveItem {
                drivewsid: ROOT.to_string(),
                parent_id: None,
                name: String::new(),
                extension: None,
                kind: "FOLDER".into(),
                size: None,
                child_count: None,
                created_at: None,
                modified_at: None,
                etag: None,
                share: None,
            };
            remote.mkdir(&parent, &name).await.ok()?.drivewsid
        }
    };
    let _ = data.0.lock().await.set_state(MADE, &id);
    *FOLDER.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.clone());
    Some(id)
}

/// The folder taken now, and what could not be saved tried again [`RETRY`] later, [`TRIES`] times
/// in all, then said by name.
fn take_soon(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        for tried in 1..=TRIES {
            let Some((name, why)) = take(&app).await else {
                return;
            };
            if tried == TRIES {
                crate::alerts::tell(
                    &app,
                    crate::alerts::Sender::Drive,
                    &format!("Couldn't save \u{201c}{name}\u{201d}"),
                    &format!("{why} It's still in iCloud Drive, in {}.", folder_name()),
                );
                return;
            }
            tokio::time::sleep(RETRY).await;
        }
    });
}

/// Everything in the folder saved into Downloads and taken out of iCloud; a file that could
/// not be saved is left there, and named with why.
async fn take(app: &AppHandle) -> Option<(String, String)> {
    let _one = TAKING.lock().await;
    if !is_on() {
        return None;
    }
    let remote = crate::mount::drive_remote(app);
    let id = folder(app, remote.as_ref()).await?;
    let Ok(items) = remote.list(&id).await else {
        // Deleted or renamed on another device: found (or made) again next time.
        *FOLDER.lock().unwrap_or_else(|e| e.into_inner()) = None;
        return None;
    };
    let mut saved = Vec::new();
    let mut failed = None;
    for item in items.iter().filter(|i| !i.is_container()) {
        match save(app, item).await {
            Ok(path) => {
                // Only once it is whole on this computer does it leave iCloud.
                if let Err(e) = remote.delete(item).await {
                    quiet!(
                        "phone inbox: saved {} but couldn't clear it: {e}",
                        item.display_name()
                    );
                }
                saved.push(path);
            }
            Err(why) => failed = Some((item.display_name(), why)),
        }
    }
    if !saved.is_empty() {
        tell(app, saved);
    }
    failed
}

/// One file downloaded whole into Downloads, under its own name (numbered when taken).
async fn save(app: &AppHandle, item: &DriveItem) -> Result<PathBuf, String> {
    let (http, root, params) = {
        let auth = app.state::<crate::Auth>();
        let client = auth.client.lock().await;
        let root = client
            .session()
            .service_url("docws")
            .ok_or("Apple hasn't offered downloads for this account.")?;
        (client.http().clone(), root, client.service_params())
    };
    let downloads = crate::downloads(app)?;
    tokio::fs::create_dir_all(&downloads)
        .await
        .map_err(|e| e.to_string())?;
    let path = saving::save_path(&downloads, &item.display_name(), "From iPhone")?;
    quince_icloud::drive::download_to(&http, &root, params, item, &path)
        .await
        .map_err(|e| e.to_string())?;
    saving::mark_from_internet(&path);
    Ok(path)
}

/// The notification: the file's name (or how many), "Saved to Downloads", a photo shown in it.
/// A click opens it; Show in Folder shows it.
fn tell(app: &AppHandle, saved: Vec<PathBuf>) {
    use crate::words;
    let key = KEYS.fetch_add(1, Ordering::SeqCst);
    let title = match saved.as_slice() {
        [one] => one
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
        many => words::N_FILES.get().replace("{n}", &many.len().to_string()),
    };
    let picture = match saved.as_slice() {
        [one] => one
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| {
                ["jpg", "jpeg", "png", "gif", "webp"].contains(&e.to_ascii_lowercase().as_str())
            })
            .map(|_| one.clone()),
        _ => None,
    };
    {
        let mut r = RECEIVED.lock().unwrap_or_else(|e| e.into_inner());
        r.push((key, saved));
        // The last few are enough: a notification older than that has long gone.
        let over = r.len().saturating_sub(16);
        r.drain(..over);
    }
    crate::alerts::tell_acting(
        app,
        crate::alerts::Sender::Drive,
        &title,
        words::SAVED_TO_DOWNLOADS.get(),
        picture.as_deref(),
        &[("reveal", words::SHOW_IN_FOLDER.get())],
        &|action| format!("{}:received?k={key}&a={action}", crate::alerts::SCHEME),
        move |app, action| on_asked(app, key, action),
    );
}

/// A press on a received file's toast, handed over on a command line (Windows):
/// `skykeep-alert:received?k=<key>&a=default|reveal`.
pub fn asked(args: &[String]) -> Option<(u32, String)> {
    let prefix = format!("{}:received?", crate::alerts::SCHEME);
    args.iter().skip(1).find_map(|a| {
        let query = a
            .get(..prefix.len())
            .filter(|p| p.eq_ignore_ascii_case(&prefix))
            .and_then(|_| a.get(prefix.len()..))?;
        let (mut key, mut action) = (None, None);
        for pair in query.split('&') {
            match pair.split_once('=') {
                Some(("k", v)) => key = v.parse().ok(),
                Some(("a", v)) if matches!(v, "default" | "reveal") => action = Some(v.to_string()),
                _ => {}
            }
        }
        Some((key?, action?))
    })
}

/// Open what arrived (a program is only shown, never run), or show it in its folder. Only files
/// this run saved: an address naming any other path does nothing.
pub fn on_asked(app: &AppHandle, key: u32, action: &str) {
    use tauri_plugin_opener::OpenerExt;
    let paths = RECEIVED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, p)| p.clone());
    let Some(paths) = paths else {
        if let Ok(downloads) = crate::downloads(app) {
            let _ = app
                .opener()
                .open_path(downloads.to_string_lossy(), None::<&str>);
        }
        return;
    };
    let Some(first) = paths.iter().find(|p| p.exists()) else {
        return;
    };
    let opens = action == "default" && paths.len() == 1 && !runs_code(first);
    if opens {
        let _ = app
            .opener()
            .open_path(first.to_string_lossy(), None::<&str>);
    } else {
        let _ = app.opener().reveal_item_in_dir(first);
    }
}

fn runs_code(path: &std::path::Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 512];
    let n = std::fs::File::open(path)
        .and_then(|mut f| f.read(&mut head))
        .unwrap_or(0);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    crate::runs_code(&name, &head[..n])
}
