//! A non-graphical host for Skykeep's existing MCP broker on Linux.
#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux::run()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("skykeep-headless currently requires Linux");
    std::process::exit(1);
}
