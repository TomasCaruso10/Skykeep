<p align="center">
  <img src="docs/media/icons/logo.png" alt="Skykeep logo" width="96" height="96">
</p>

<h1 align="center">Skykeep</h1>

<p align="center"><strong>Your iPhone's iCloud, on Windows, Linux and Android.</strong><br>Apple Notes, Reminders, Calendar, Contacts, iCloud Drive and iCloud Photos as native apps, kept on your device and synced both ways with your iPhone, iPad and Mac.</p>

<p align="center">
  <a href="ARCHITECTURE.md"><img src="https://img.shields.io/badge/built_with-Rust-2f9bff?style=flat-square&labelColor=1c1c1e&color=2f9bff&logo=rust&logoColor=white" alt="Built with Rust"></a>
  <a href="https://github.com/YashwanthKamireddi/Skykeep/releases/latest"><img src="https://img.shields.io/github/v/release/YashwanthKamireddi/Skykeep?style=flat-square&labelColor=1c1c1e&color=2f9bff&label=release" alt="Latest release"></a>
  <a href="https://github.com/YashwanthKamireddi/Skykeep/releases"><img src="https://img.shields.io/github/downloads/YashwanthKamireddi/Skykeep/total?style=flat-square&labelColor=1c1c1e&color=2f9bff&label=downloads" alt="Downloads"></a>
  <a href="#install"><img src="https://img.shields.io/badge/platforms-Windows%20%C2%B7%20Linux%20%C2%B7%20Android-2f9bff?style=flat-square&labelColor=1c1c1e" alt="Windows, Linux and Android"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-2f9bff?style=flat-square&labelColor=1c1c1e" alt="GPL-3.0 license"></a>
</p>

<p align="center"><a href="https://apps.microsoft.com/detail/9P6B042JNK54"><img src="docs/media/badges/windows.svg" alt="Download for Windows (Microsoft Store)" height="52"></a>&nbsp;<a href="#linux"><img src="docs/media/badges/linux.svg" alt="Download for Linux" height="52"></a>&nbsp;<a href="https://github.com/YashwanthKamireddi/Skykeep/releases/latest/download/Skykeep-android.apk"><img src="docs/media/badges/android.svg" alt="Download for Android" height="52"></a></p>

<p align="center"><a href="https://github.com/YashwanthKamireddi/Skykeep/releases/latest">Download</a> · <a href="#install">Install</a> · <a href="docs/faq.md">FAQ</a> · <a href="#how-its-built">How it's built</a> · <a href="#build-from-source">Build from source</a></p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/media/hero-anim-dark.webp">
    <source media="(prefers-color-scheme: light)" srcset="docs/media/hero-anim-light.webp">
    <img src="docs/media/hero-anim-light.webp" width="838" alt="Skykeep's Home with its six apps; Notes, Reminders, Calendar, Contacts, Drive and Photos each open from their card in a window of their own">
  </picture>
</p>

> **Experimental Linux headless host (this fork):** [Setup, MCP permissions, and native urgent reminders](crates/quince-headless/README.md). Build from source on this branch; the upstream downloads above do not include this host.

## Features

- **Six apps, one library.** Notes, Reminders, Calendar, Contacts, Drive and Photos, each with its own window and launcher icon, reading a local library so they open instantly and work offline.
- **Real folders.** iCloud Drive and Photos appear in File Explorer and Linux file managers, and saves from Word, Excel, Obsidian or KeePass go into the same iCloud file.
- **Always in sync.** Changes arrive over Apple's own push channel, your edits show at once, and they're sent in order when you're back online.
- **Alerts without a window open.** Reminder and event alerts ring from the tray, as your phone's would.
- **Back up iCloud.** Every original photo and video, and all of iCloud Drive, copied to a folder or drive you choose and kept current.
- **Send to iPhone.** Right-click any file and send it to your phone.
- **Connections.** AI apps that speak MCP, such as Claude, can read and change your Notes, Reminders and Calendar, with your approval for anything shared.
- **Scriptable.** A [`skykeep` command](docs/cli.md) and, on Linux, [D-Bus](docs/dbus.md) for launchers, status bars and scripts.

## On Android

Notes, Reminders, Photos and iCloud Drive as apps, with your iCloud contacts and calendars inside Android's own Contacts and Calendar.

<p align="center">
  <a href="docs/media/android/home-light.webp"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/media/android/home-dark.webp"><source media="(prefers-color-scheme: light)" srcset="docs/media/android/home-light.webp"><img src="docs/media/android/home-light.webp" width="260" alt="Home: the account and each service syncing"></picture></a>
  <a href="docs/media/android/notes-light.webp"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/media/android/notes-dark.webp"><source media="(prefers-color-scheme: light)" srcset="docs/media/android/notes-light.webp"><img src="docs/media/android/notes-light.webp" width="260" alt="Notes, pinned first"></picture></a>
  <a href="docs/media/android/photos-light.webp"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/media/android/photos-dark.webp"><source media="(prefers-color-scheme: light)" srcset="docs/media/android/photos-light.webp"><img src="docs/media/android/photos-light.webp" width="260" alt="The photo library by month"></picture></a>
</p>

## Privacy and security

Skykeep runs only on your devices and talks only to Apple, plus any calendar or contact servers you add and GitHub for its own updates. There are no Skykeep servers, accounts or analytics. You sign in exactly as on icloud.com, your session stays in your system keyring, and every release is built in the open by GitHub Actions. More in the [FAQ](docs/faq.md#is-skykeep-safe-to-use-with-my-apple-account), [PRIVACY.md](PRIVACY.md) and [SECURITY.md](.github/SECURITY.md).

## How it's built

A Rust engine with a light [Tauri](https://tauri.app) window on top. One codebase covers Windows and Linux on x86 and ARM, and the Android app runs the same engine through UniFFI.

- Every screen reads a local SQLite library, never the network, so it opens instantly, online or not.
- Changes from your iPhone arrive over Apple's own push channel. Nothing polls, and the engine idles under 0.1% of one CPU core.
- Your edits show at once and go out through an outbox: in order, held while offline, safe to send twice.
- Notes merge with Apple's own CRDT, so typing on two devices at once keeps both edits.
- Each release runs 1,700+ Rust tests and is installed and launched on Ubuntu, Debian, Mint, Fedora, openSUSE, Arch and Windows before it ships.

| Crate | What it does |
|---|---|
| [`quince-core`](crates/quince-core) | The local library: SQLite, migrations and the outbox every change goes through |
| [`quince-icloud`](crates/quince-icloud) | Apple's web services, one module per service |
| [`quince-sync`](crates/quince-sync) | Reads iCloud into the library and sends the outbox |
| [`quince-auth`](crates/quince-auth) | Sign-in (SRP), two-factor codes, security keys and the session |
| [`quince-vfs`](crates/quince-vfs) | iCloud Drive and Photos as folders: FUSE on Linux, Cloud Files on Windows |
| [`quince-connect`](crates/quince-connect) | Connections: the MCP server for AI apps, with access levels and approvals |
| [`quince-mobile`](crates/quince-mobile) | The engine for Android, through UniFFI |
| [`src-tauri`](src-tauri), [`src`](src) | The desktop app and its React interface |

[ARCHITECTURE.md](ARCHITECTURE.md) has the full tour.

## Install

### Windows

Windows 10 (version 2004 or later) and Windows 11, on x64 and ARM.

- **[Microsoft Store](https://apps.microsoft.com/detail/9P6B042JNK54)** (recommended): signed by Microsoft and updated by the Store.
- **Installer:** [x64](https://github.com/YashwanthKamireddi/Skykeep/releases/latest/download/Skykeep-windows-x64-setup.exe) · [ARM64](https://github.com/YashwanthKamireddi/Skykeep/releases/latest/download/Skykeep-windows-arm64-setup.exe) · [MSI](https://github.com/YashwanthKamireddi/Skykeep/releases/latest/download/Skykeep-windows-x64.msi) for managed installs. The installer keeps Skykeep up to date.

### Linux

From a store, which keeps Skykeep up to date:

| Store | Command |
|---|---|
| [Snap Store](https://snapcraft.io/skykeep) | `sudo snap install skykeep && sudo snap connect skykeep:password-manager-service` |
| Fedora and Fedora Asahi (COPR) | `sudo dnf copr enable yashonfed/skykeep && sudo dnf install skykeep` |
| Arch (AUR) | `yay -S skykeep` |

Or a package file from the [latest release](https://github.com/YashwanthKamireddi/Skykeep/releases/latest):

| Format | x86_64 | ARM64 | Install |
|---|---|---|---|
| `.deb` (Ubuntu, Debian, Mint) | [download](https://github.com/YashwanthKamireddi/Skykeep/releases/latest/download/Skykeep-linux-amd64.deb) | [download](https://github.com/YashwanthKamireddi/Skykeep/releases/latest/download/Skykeep-linux-arm64.deb) | `sudo apt install ./Skykeep-linux-amd64.deb` |
| `.rpm` (Fedora, openSUSE) | [download](https://github.com/YashwanthKamireddi/Skykeep/releases/latest/download/Skykeep-linux-x86_64.rpm) | [download](https://github.com/YashwanthKamireddi/Skykeep/releases/latest/download/Skykeep-linux-aarch64.rpm) | `sudo dnf install ./Skykeep-linux-x86_64.rpm` |
| AppImage (any distribution) | [download](https://github.com/YashwanthKamireddi/Skykeep/releases/latest/download/Skykeep-linux-x86_64.AppImage) | | `chmod +x Skykeep-linux-x86_64.AppImage && ./Skykeep-linux-x86_64.AppImage` |

The AppImage updates itself; for a `.deb` or `.rpm`, install the new one over the old.

<details>
<summary>Notes for Ubuntu, Fedora, openSUSE and Arch</summary>

- **Snap:** the second command lets Skykeep keep you signed in through your keyring.
- **AppImage on Ubuntu:** needs `libfuse2t64` once (`libfuse2` on 22.04).
- **iPhone photos (HEIC) on Fedora and openSUSE:** these leave the decoder out for patent reasons. On Fedora, enable RPM Fusion and `sudo dnf install libheif-freeworld`; on openSUSE, add Packman and install `libheif1`.
- **openSUSE Tumbleweed:** `sudo zypper install --allow-unsigned-rpm ./Skykeep-linux-x86_64.rpm`
- **Arch:** for Drive and Photos as folders, also `sudo pacman -S fuse3`.
</details>

### Android

Android 10 or newer, 64-bit ARM. Install with [Obtainium](https://apps.obtainium.imranr.dev/redirect?r=obtainium://add/https://github.com/YashwanthKamireddi/Skykeep), which keeps it up to date, or download the [APK](https://github.com/YashwanthKamireddi/Skykeep/releases/latest/download/Skykeep-android.apk).

### Sign in

Sign in with your Apple Account and approve it on your iPhone, iPad or Mac, as for icloud.com. Using Advanced Data Protection? Turn on **Access iCloud Data on the Web** first (iPhone: Settings, your name, iCloud).

## Build from source

```sh
git clone https://github.com/YashwanthKamireddi/Skykeep.git && cd Skykeep
npm ci
scripts/run.sh     # builds the interface and the app, then opens it
npm run live       # interface work, reloading as you save
```

The Rust toolchain is pinned in `rust-toolchain.toml`. [CONTRIBUTING.md](.github/CONTRIBUTING.md) lists what each system needs (Linux, Windows, Android) and how to run the tests.

## Contributing

Bug reports, packaging for your distro, design ideas and code are all welcome. [CONTRIBUTING.md](.github/CONTRIBUTING.md) has the setup and a map of the code, and [Discussions](https://github.com/YashwanthKamireddi/Skykeep/discussions) is the place for questions and ideas. Security problems go to a [private report](https://github.com/YashwanthKamireddi/Skykeep/security/advisories/new).

## License

Skykeep is free and open source under the [GPL-3.0](LICENSE). Windows builds follow the [code signing policy](CODE_SIGNING_POLICY.md).

Copyright (C) 2026 Yashwanth Kamireddi. Skykeep is an independent app, not made or endorsed by Apple Inc. Apple, iCloud, iPhone, iPad and Mac are trademarks of Apple Inc., registered in the U.S. and other countries and regions. The Android robot is reproduced from work created and shared by Google, used under the Creative Commons 3.0 Attribution License. Tux was drawn by Larry Ewing with The GIMP.
