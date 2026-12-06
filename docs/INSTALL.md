# Installing KovaaKs Tracker

KovaaKs Tracker is distributed as a self-contained native executable for Linux and Windows. No Python or browser WebView runtime is required.

## Install and run

1. Download the release archive for your OS from the
   [Releases page](https://github.com/Naxeron/kovaaks-tracker/releases):
   - **Windows:** `kovaaks-tracker-windows-x86_64.zip`
   - **Linux:** `kovaaks-tracker-linux-x86_64.tar.gz`
   *(The `scenario-data` prerelease contains shared scenario datasets, not the application.)*
2. Extract the archive to a writable folder.
3. Launch `kovaaks-tracker.exe` (Windows) or `./kovaaks-tracker` (Linux).
4. Enter your KovaaKs credentials in **Settings** and verify your Steam KovaaK's `stats` folder path.

## Linux runtime requirements

The Linux binary renders via OpenGL (`eframe`/`glow`) on X11 or Wayland and stores credentials via D-Bus Secret Service (such as GNOME Keyring or KWallet). Standard desktop Linux distributions already include OpenGL and D-Bus.

## Settings, cache, and upgrades

The app creates a `data/` directory beside the executable (or in your platform local data directory if the binary lives in a read-only path like `/usr/bin`) containing:

- `config.json` — settings, hidden scenarios, visible columns, and column widths
- `cache.sqlite` — local SQLite cache of scenarios, 168-hour popularity history, scores, local stats, and zombies
- `kovaaks.log` — diagnostic log (automatically trimmed to the last 2 sessions)

When upgrading from an older Python version, keep `data/config.json` (your saved OS keyring password under service `KovaaKsTracker` is reused automatically). The new SQLite cache (`data/cache.sqlite`) populates cleanly on your first refresh.

## Credential storage

Passwords are saved through the native OS credential manager (Windows Credential Manager, macOS Keychain, or Linux Secret Service / KWallet) under service name `KovaaKsTracker`. If secure storage is unavailable or locked, the app explains that the password is used for the current session only and never writes a plaintext password to `config.json`.

In **Settings**, leave the password field blank to keep the current password, enter a new one to replace it, or click **Forget saved password** to remove it.
