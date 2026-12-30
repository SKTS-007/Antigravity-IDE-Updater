# Antigravity 2.0 & IDE Updater (Fedora KDE + Windows)

Lightweight native Rust CLI and `egui` desktop GUI to install, update, launch, and manage **Antigravity 2.0** (`antigravity-app`) and **Antigravity IDE** (`antigravity-ide`) on **Fedora KDE** (Workstation, Silverblue, Kinoite) and **Windows 10/11** (`x86_64` & `aarch64`).Built for myself...;)

## Highlights

- **Single tiny binary, zero runtime dependencies:** Built in Rust (`eframe`/`egui` with OpenGL `glow`, `ureq`, `flate2`, `tar`, `zip`, `sha2`).
  - CLI & background checks never initialize the GUI window, keeping background timer RAM under a few megabytes.
  - Streaming downloads (`64 KB` chunks), streaming `.tar.gz` extraction (immediately deleting temporary archives after extraction), and direct-seek ASAR icon extraction.
- **Robust Desktop GUI:**
  - Dashboard cards for Antigravity 2.0 and Antigravity IDE with live version status, running PIDs, progress bar + cancellation, Launch, Uninstall, and Custom URL / Dry-Run support.
  - Settings & Automation tab for auto-updates, background timer management, Wayland GPU flags (Fedora KDE), and storage paths.
  - Live Activity Log & running-process confirmation dialogs.
- **OS-Native Integration:**
  - **Fedora KDE:** Installs into `~/.local/share/antigravity-2/` with no `sudo`, creates `.desktop` entries with Wayland/GPU flags and KDE `kbuildsycoca6` cache refresh, manages a `systemd --user` 6-hour timer, and sends clickable `notify-send` notifications (opening `konsole` / `ptyxis` / `xdg-terminal-exec`).
  - **Windows 10/11:** Installs per-user under `%LOCALAPPDATA%\antigravity-2\` via silent NSIS (App) and SHA-256-verified Inno Setup (IDE) installers, creates Start Menu shortcuts, manages a Windows Scheduled Task, and sends native Windows Toast notifications.

## Quick Start

### Fedora KDE / Linux

```bash
bash <(curl -fsSL https://raw.githubusercontent.com/SKTS-007/Antigravity-IDE-Updater/main/install.sh)
```

Or build and run from a local clone (requires Rust `cargo`):

```bash
./install.sh --gui          # Open the desktop GUI
./install.sh --mode app     # CLI install
```

### Windows (PowerShell)

```powershell
irm https://raw.githubusercontent.com/SKTS-007/Antigravity-IDE-Updater/main/install.ps1 | iex
```

Or from a local clone:

```powershell
.\install.ps1 -Gui
.\install.ps1 -Mode ide
```

## CLI Commands

Running `antigravity-update` with no arguments in a graphical session opens the GUI. All CLI subcommands remain available:

```bash
antigravity-update gui          # Launch the GUI
antigravity-update check        # Check for upstream updates (--json supported)
antigravity-update status       # Show installed versions, paths, and running PIDs
antigravity-update install      # Install App or IDE (--mode app|ide, --url, --dry-run)
antigravity-update update       # Update installed apps
antigravity-update uninstall    # Remove App, IDE, or both (--self to remove updater)
antigravity-update timer status|enable|disable
antigravity-update config --auto-update on|off
antigravity-update self-update  # Update antigravity-update from GitHub Releases
```

## Building From Source

```bash
cargo test
cargo build --release
```

The release binary is placed at `target/release/antigravity-update` (or `target\release\antigravity-update.exe` on Windows).

## License

This project is under the [MIT License](LICENSE). The upstream Antigravity binaries it installs are proprietary and subject to Google Terms of Service.
