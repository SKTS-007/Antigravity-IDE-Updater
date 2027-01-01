use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::error::{Result, UpdaterError};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_REPO: &str = "SKTS-007/Antigravity-IDE-Updater";

#[cfg_attr(windows, allow(dead_code))]
pub const WAYLAND_FLAGS: &str = concat!(
    "--ozone-platform-hint=wayland ",
    "--enable-features=WaylandWindowDecorations,CanvasOopRasterization ",
    "--enable-gpu-rasterization ",
    "--enable-zero-copy"
);

pub const MIN_FREE_BYTES: u64 = 500 * 1024 * 1024;
pub const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
pub const DOWNLOAD_CHUNK_SIZE: usize = 64 * 1024;
#[cfg_attr(windows, allow(dead_code))]
pub const LEGACY_MARKER: &str = "/usr/share/antigravity";
#[cfg_attr(windows, allow(dead_code))]
pub const NOTIFY_UNIT_NAME: &str = "antigravity-notify";
#[cfg_attr(windows, allow(dead_code))]
pub const NOTIFY_TIMEOUT_SECONDS: u64 = 300;

pub const HUB_RELEASES_URL: &str =
    "https://antigravity-hub-auto-updater-974169037036.us-central1.run.app/releases";
pub const HUB_DOWNLOAD_BASE: &str =
    "https://storage.googleapis.com/antigravity-public/antigravity-hub";
pub const IDE_RELEASES_URL: &str =
    "https://antigravity-ide-auto-updater-974169037036.us-central1.run.app/releases";
pub const IDE_UPDATE_API_TMPL: &str =
    "https://antigravity-ide-auto-updater-974169037036.us-central1.run.app/api/update/{api_arch}/stable/latest";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VariantKey {
    App,
    Ide,
}

impl VariantKey {
    pub const ALL: [VariantKey; 2] = [VariantKey::App, VariantKey::Ide];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Ide => "ide",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "app" | "agent" => Ok(Self::App),
            "ide" => Ok(Self::Ide),
            other => Err(UpdaterError::new(format!("Unknown variant: {other}"))),
        }
    }

    pub fn spec(self) -> VariantSpec {
        match self {
            Self::App => VariantSpec {
                key: Self::App,
                short_name: "antigravity-app",
                pretty_name: "Antigravity 2.0",
                binary_name: if cfg!(windows) {
                    "Antigravity.exe"
                } else {
                    "antigravity-app"
                },
                icon_name: "antigravity",
                wm_class: "antigravity-app",
                comment: "Experience liftoff",
                rpm_name: "antigravity2",
                legacy_dir_names: &["antigravity-Linux", "Antigravity-Linux", "Antigravity-x64"],
                legacy_binary_names: &["antigravity"],
                legacy_short_names: &["antigravity"],
                exec_arg: "%U",
                mime_type: "application/x-antigravity-workspace;x-scheme-handler/antigravity;",
            },
            Self::Ide => VariantSpec {
                key: Self::Ide,
                short_name: "antigravity-ide",
                pretty_name: "Antigravity IDE",
                binary_name: if cfg!(windows) {
                    "Antigravity IDE.exe"
                } else {
                    "antigravity-ide"
                },
                icon_name: "antigravity-ide",
                wm_class: "antigravity-ide",
                comment: "Experience liftoff (IDE)",
                rpm_name: "antigravity2-ide",
                legacy_dir_names: &["antigravity-ide-Linux"],
                legacy_binary_names: &[],
                legacy_short_names: &[],
                exec_arg: "%F",
                mime_type: "application/x-antigravity-workspace;",
            },
        }
    }
}

#[derive(Debug, Clone, Copy)]
#[cfg_attr(windows, allow(dead_code))]
pub struct VariantSpec {
    pub key: VariantKey,
    pub short_name: &'static str,
    pub pretty_name: &'static str,
    pub binary_name: &'static str,
    pub icon_name: &'static str,
    pub wm_class: &'static str,
    pub comment: &'static str,
    pub rpm_name: &'static str,
    pub legacy_dir_names: &'static [&'static str],
    pub legacy_binary_names: &'static [&'static str],
    pub legacy_short_names: &'static [&'static str],
    pub exec_arg: &'static str,
    pub mime_type: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseInfo {
    pub variant: VariantKey,
    pub version: String,
    pub url: String,
    pub sha256: Option<String>,
    pub execution_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default = "default_true")]
    pub timer_enabled: bool,
    #[serde(default)]
    pub auto_update: bool,
    #[serde(default = "default_true")]
    pub wayland_gpu_flags: bool,
}

fn default_true() -> bool {
    true
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            timer_enabled: true,
            auto_update: false,
            wayland_gpu_flags: true,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyState {
    #[serde(default)]
    pub last_notified: BTreeMap<String, String>,
    #[serde(default)]
    pub pending_cleanup: BTreeMap<String, PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckResult {
    pub variant: String,
    pub name: String,
    pub installed: Option<String>,
    pub latest: String,
    pub update_available: bool,
    pub path: Option<String>,
    pub url: String,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone)]
pub struct VariantStatus {
    pub key: VariantKey,
    pub installed_version: Option<String>,
    pub install_path: Option<PathBuf>,
    pub latest_version: Option<String>,
    pub running_pids: Vec<u32>,
    pub running_from_external: bool,
    pub external_shadow: Option<(String, PathBuf)>,
    pub icon_png: Option<Vec<u8>>,
    pub check_error: Option<String>,
}

#[derive(Debug, Clone)]
pub enum ProgressStage {
    Resolving,
    Downloading {
        downloaded: u64,
        total: Option<u64>,
    },
    Extracting,
    Done,
}

#[derive(Debug, Clone)]
pub struct ProgressEvent {
    pub stage: ProgressStage,
    pub message: String,
}

pub fn parse_version_key(version: &str) -> Result<(u64, u64, u64)> {
    let cleaned = version.trim().trim_start_matches('v');
    let mut parts = cleaned.split('.');
    let major = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| UpdaterError::new(format!("Invalid version string: {version:?}")))?;
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| UpdaterError::new(format!("Invalid version string: {version:?}")))?;
    let patch = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| UpdaterError::new(format!("Invalid version string: {version:?}")))?;
    if parts.next().is_some() {
        return Err(UpdaterError::new(format!(
            "Invalid version string: {version:?}"
        )));
    }
    Ok((major, minor, patch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_variants_and_aliases() {
        assert_eq!(VariantKey::parse("app").unwrap(), VariantKey::App);
        assert_eq!(VariantKey::parse("agent").unwrap(), VariantKey::App);
        assert_eq!(VariantKey::parse("ide").unwrap(), VariantKey::Ide);
        assert!(VariantKey::parse("unknown").is_err());
    }

    #[test]
    fn version_ordering() {
        assert!(parse_version_key("2.43.1").unwrap() > parse_version_key("2.43.0").unwrap());
        assert!(parse_version_key("v0.3.0").unwrap() > parse_version_key("0.2.0").unwrap());
        assert!(parse_version_key("2.10").is_err());
        assert!(parse_version_key("2.10.0.1").is_err());
    }
}
