//! The desktop app's own parts that need nothing of its state: the computer it runs on and its
//! buses, what was recorded of a crash, which files the window may name, the backend's few words.
//!
//! Moved out of the app (src-tauri) so its compile is shorter and runs beside the crates it
//! waits for. The app re-exports these modules under their old paths, so its own code reads
//! as it did.

/// What went wrong, said on the terminal in a development build only, and never with anything
/// of the person's in it. The app's own (src-tauri/src/lib.rs) says it the same way.
macro_rules! quiet {
    ($($t:tt)*) => {
        if cfg!(debug_assertions) {
            eprintln!($($t)*);
        }
    };
}

#[cfg(target_os = "linux")]
pub mod bus;
pub mod clipboard;
#[cfg(any(target_os = "linux", test))]
pub mod coredumps;
pub mod diagnostics;
pub mod fetching;
#[cfg(target_os = "linux")]
pub mod file_portal;
pub mod grants;
pub mod guard;
pub mod hello;
pub mod links;
#[cfg(target_os = "linux")]
pub mod notices;
// Whether this copy is an MSIX package's (the Microsoft Store), and its app IDs if so.
pub mod package;
pub mod power;
pub mod system;
pub mod timing;
#[cfg(any(windows, test))]
pub mod win_events;
#[cfg(target_os = "linux")]
pub mod wl_clipboard;
pub mod words;
