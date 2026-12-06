//! Runtime data paths, platform default stats directory, and legacy file migration.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Resolve the runtime `data/` directory.
///
/// Priority:
/// 1. `KOVAAKS_DATA_DIR` environment variable (used for isolation/tests).
/// 2. `./data` when running from a checkout or folder already containing `data/` or `Cargo.toml`.
/// 3. `<exe_dir>/data` when the executable's directory is writable (portable release folder).
/// 4. Platform user data dir (`~/.local/share/kovaaks-tracker` or `%LOCALAPPDATA%\kovaaks-tracker`).
pub fn resolve_data_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("KOVAAKS_DATA_DIR")
        && !override_dir.trim().is_empty()
    {
        return PathBuf::from(override_dir);
    }

    if let Ok(cwd) = std::env::current_dir()
        && (cwd.join("data").is_dir() || cwd.join("Cargo.toml").is_file())
    {
        return cwd.join("data");
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        // When launching directly from `<repo>/target/{debug,release}/kovaaks-tracker`
        // outside the repo CWD, resolve to `<repo>/data` rather than creating `target/release/data`.
        if let Some(repo_data) = cargo_workspace_data_dir(exe_dir) {
            return repo_data;
        }
        let candidate = exe_dir.join("data");
        if candidate.is_dir() || is_dir_writable(exe_dir) {
            return candidate;
        }
    }

    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("kovaaks-tracker")
}

/// If `exe_dir` is `<repo>/target/{debug,release}` (or `<repo>/target/<triple>/{debug,release}`),
/// return `<repo>/data` when `<repo>` contains `Cargo.toml` or `data/`.
pub fn cargo_workspace_data_dir(exe_dir: &Path) -> Option<PathBuf> {
    let dir_name = exe_dir.file_name()?.to_str()?;
    if dir_name != "debug" && dir_name != "release" {
        return None;
    }
    let mut ancestor = exe_dir.parent()?;
    // Handle both `target/release` and `target/<triple>/release`.
    if ancestor.file_name().and_then(|n| n.to_str()) != Some("target") {
        ancestor = ancestor.parent()?;
    }
    if ancestor.file_name().and_then(|n| n.to_str()) != Some("target") {
        return None;
    }
    let repo_root = ancestor.parent()?;
    if repo_root.join("Cargo.toml").is_file() || repo_root.join("data").is_dir() {
        Some(repo_root.join("data"))
    } else {
        None
    }
}

fn is_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".kovaaks_write_probe_{}", std::process::id()));
    match fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Prefer `destination` inside `data/`, otherwise locate a legacy sibling in its parent folder.
pub fn existing_data_path(destination: &Path) -> PathBuf {
    if destination.symlink_metadata().is_ok() {
        return destination.to_path_buf();
    }
    let Some(dir) = destination.parent() else {
        return destination.to_path_buf();
    };
    if dir.file_name().and_then(|n| n.to_str()) != Some("data") {
        return destination.to_path_buf();
    }
    let Some(parent) = dir.parent() else {
        return destination.to_path_buf();
    };
    let Some(file_name) = destination.file_name() else {
        return destination.to_path_buf();
    };
    let legacy = parent.join(file_name);
    if legacy.symlink_metadata().is_ok() {
        legacy
    } else {
        destination.to_path_buf()
    }
}

/// Move a legacy root file into `data/` atomically without replacing an existing file.
pub fn migrate_legacy_file(source: &Path, destination: &Path) -> io::Result<PathBuf> {
    let meta = fs::symlink_metadata(source)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Cannot migrate a symbolic link; keeping the original path",
        ));
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::hard_link(source, destination) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            return Ok(destination.to_path_buf());
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if destination.symlink_metadata().is_ok() {
                return Ok(destination.to_path_buf());
            }
            return Err(err);
        }
        Err(err) => return Err(err),
    }

    if let Err(err) = fs::remove_file(source) {
        let _ = fs::remove_file(destination);
        return Err(err);
    }
    Ok(destination.to_path_buf())
}

/// Return the platform-specific default KovaaK's stats directory.
pub fn default_stats_dir() -> String {
    if cfg!(windows) {
        r"C:\Program Files (x86)\Steam\steamapps\common\FPSAimTrainer\FPSAimTrainer\stats"
            .to_string()
    } else {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("~"));
        home.join(".local/share/Steam/steamapps/common/FPSAimTrainer/FPSAimTrainer/stats/")
            .to_string_lossy()
            .into_owned()
    }
}

/// Expand leading `~` or `~/` to the user's home directory.
pub fn expand_user_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~"
        && let Some(home) = dirs::home_dir()
    {
        return home;
    }
    if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\"))
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(trimmed)
}
