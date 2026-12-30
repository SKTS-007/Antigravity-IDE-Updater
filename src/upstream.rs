use serde::Deserialize;
use std::env;

use crate::error::{Result, UpdaterError};
use crate::http::{http_get_json, quote_url_path, require_https};
use crate::models::{
    HUB_DOWNLOAD_BASE, HUB_RELEASES_URL, IDE_RELEASES_URL, IDE_UPDATE_API_TMPL, ReleaseInfo,
    VariantKey, parse_version_key,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetOs {
    Linux,
    Windows,
}

impl TargetOs {
    pub fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Linux
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ArchSpec {
    pub api_arch: &'static str,
    pub hub_dir: &'static str,
    pub hub_filename: &'static str,
}

pub fn resolve_arch(os: TargetOs, arch_override: Option<&str>) -> Result<ArchSpec> {
    let arch = arch_override.unwrap_or(env::consts::ARCH);
    match (os, arch) {
        (TargetOs::Linux, "x86_64" | "amd64") => Ok(ArchSpec {
            api_arch: "linux-x64",
            hub_dir: "linux-x64",
            hub_filename: "Antigravity.tar.gz",
        }),
        (TargetOs::Linux, "aarch64" | "arm64") => Ok(ArchSpec {
            api_arch: "linux-arm64",
            hub_dir: "linux-arm",
            hub_filename: "Antigravity.tar.gz",
        }),
        (TargetOs::Windows, "x86_64" | "amd64") => Ok(ArchSpec {
            api_arch: "win32-x64-user",
            hub_dir: "windows-x64",
            hub_filename: "Antigravity-x64.exe",
        }),
        (TargetOs::Windows, "aarch64" | "arm64") => Ok(ArchSpec {
            api_arch: "win32-arm64-user",
            hub_dir: "windows-arm",
            hub_filename: "Antigravity-arm64.exe",
        }),
        _ => Err(UpdaterError::new(format!(
            "Unsupported CPU architecture: {arch} (supported: x86_64, aarch64)"
        ))),
    }
}

#[derive(Debug, Deserialize)]
struct ReleaseEntry {
    version: Option<String>,
    execution_id: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct IdeUpdateResponse {
    sha256hash: Option<String>,
    url: Option<String>,
}

pub fn extract_release_record(payload: &serde_json::Value, source_url: &str) -> Result<(String, String)> {
    let entries: Vec<ReleaseEntry> = if payload.is_object() {
        vec![serde_json::from_value(payload.clone())?]
    } else if let Some(arr) = payload.as_array() {
        arr.iter()
            .filter(|v| v.is_object())
            .filter_map(|v| serde_json::from_value::<ReleaseEntry>(v.clone()).ok())
            .collect()
    } else {
        return Err(UpdaterError::new(format!(
            "Unexpected releases payload type from {source_url}"
        )));
    };

    if entries.is_empty() {
        return Err(UpdaterError::new(format!(
            "Empty or invalid releases list from {source_url}"
        )));
    }

    let best = entries
        .into_iter()
        .filter_map(|entry| {
            let ver = entry.version?.trim().to_string();
            let key = parse_version_key(&ver).ok()?;
            let exec_id = match entry.execution_id? {
                serde_json::Value::String(s) => s.trim().to_string(),
                serde_json::Value::Number(n) => n.to_string(),
                _ => return None,
            };
            if exec_id.is_empty() || !exec_id.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some((key, ver, exec_id))
        })
        .max_by_key(|(key, _, _)| *key)
        .ok_or_else(|| {
            UpdaterError::new(format!(
                "No valid version/execution_id found in releases payload from {source_url}"
            ))
        })?;

    Ok((best.1, best.2))
}

pub fn is_valid_sha256(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn resolve_upstream(variant: VariantKey, os: TargetOs, arch_override: Option<&str>) -> Result<ReleaseInfo> {
    let arch = resolve_arch(os, arch_override)?;
    match variant {
        VariantKey::App => {
            let payload: serde_json::Value = http_get_json(HUB_RELEASES_URL)?;
            let (ver, exec_id) = extract_release_record(&payload, HUB_RELEASES_URL)?;
            let url = format!(
                "{HUB_DOWNLOAD_BASE}/{ver}-{exec_id}/{}/{}",
                arch.hub_dir, arch.hub_filename
            );
            require_https(&url)?;
            Ok(ReleaseInfo {
                variant,
                version: ver,
                url,
                sha256: None,
                execution_id: Some(exec_id),
            })
        }
        VariantKey::Ide => {
            let releases_payload: serde_json::Value = http_get_json(IDE_RELEASES_URL)?;
            let (ver, exec_id) = extract_release_record(&releases_payload, IDE_RELEASES_URL)?;

            let update_url = IDE_UPDATE_API_TMPL.replace("{api_arch}", arch.api_arch);
            let update_payload: IdeUpdateResponse = http_get_json(&update_url)?;

            let raw_sha = update_payload
                .sha256hash
                .as_deref()
                .map(str::trim)
                .filter(|s| is_valid_sha256(s))
                .ok_or_else(|| {
                    UpdaterError::new(format!("Missing or invalid sha256hash from {update_url}"))
                })?;
            let raw_url = update_payload
                .url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    UpdaterError::new(format!("Missing download url from {update_url}"))
                })?;

            let quoted = quote_url_path(raw_url)?;
            require_https(&quoted)?;

            Ok(ReleaseInfo {
                variant,
                version: ver,
                url: quoted,
                sha256: Some(raw_sha.to_ascii_lowercase()),
                execution_id: Some(exec_id),
            })
        }
    }
}

pub fn resolve_custom_url(variant: VariantKey, raw_url: &str) -> Result<ReleaseInfo> {
    let quoted = quote_url_path(raw_url)?;
    require_https(&quoted)?;
    let ver = extract_semver_from_str(&quoted).unwrap_or_else(|| "custom".to_string());
    Ok(ReleaseInfo {
        variant,
        version: ver,
        url: quoted,
        sha256: None,
        execution_id: None,
    })
}

fn extract_semver_from_str(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    for i in 0..bytes.len() {
        if !bytes[i].is_ascii_digit() {
            continue;
        }
        let rest = &s[i..];
        let mut dots = 0;
        let mut end = 0;
        for (idx, ch) in rest.char_indices() {
            if ch.is_ascii_digit() {
                end = idx + 1;
            } else if ch == '.' && dots < 2 {
                dots += 1;
                end = idx + 1;
            } else {
                break;
            }
        }
        if dots == 2 {
            let candidate = &rest[..end];
            if parse_version_key(candidate).is_ok() {
                return Some(candidate.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_highest_version_record() {
        let payload = serde_json::json!([
            {"version": "2.40.0", "execution_id": "111"},
            {"version": "2.43.1", "execution_id": 4643048328658944u64},
            {"version": "bad", "execution_id": "222"}
        ]);
        let (ver, exec) = extract_release_record(&payload, "https://example.test").unwrap();
        assert_eq!(ver, "2.43.1");
        assert_eq!(exec, "4643048328658944");
    }

    #[test]
    fn resolves_windows_and_linux_arch() {
        let lin = resolve_arch(TargetOs::Linux, Some("aarch64")).unwrap();
        assert_eq!(lin.api_arch, "linux-arm64");
        assert_eq!(lin.hub_dir, "linux-arm");

        let win = resolve_arch(TargetOs::Windows, Some("x86_64")).unwrap();
        assert_eq!(win.api_arch, "win32-x64-user");
        assert_eq!(win.hub_filename, "Antigravity-x64.exe");
    }
}
