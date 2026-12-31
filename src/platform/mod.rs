#[cfg(unix)]
pub mod linux;
#[cfg(windows)]
pub mod windows;

#[cfg(unix)]
pub use linux::*;
#[cfg(windows)]
pub use windows::*;

use std::path::Path;

use crate::asar::extract_hub_version_from_asar;
use crate::error::Result;
use crate::models::VariantKey;
use crate::paths::Paths;

#[derive(Debug, Clone)]
#[cfg_attr(windows, allow(dead_code))]
pub struct LegacyReport {
    pub rpm_warnings: Vec<String>,
    pub system_paths: Vec<std::path::PathBuf>,
    pub cleanup_commands: Vec<String>,
}

pub fn atomic_write_bytes(dest_path: &Path, data: &[u8], _mode: u32) -> Result<()> {
    if let Some(parent) = dest_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = dest_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let tmp_name = format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let tmp_path = dest_path.with_file_name(tmp_name);

    let write_res = (|| -> Result<()> {
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp_path)?;
            f.write_all(data)?;
            f.sync_all()?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(_mode))?;
        }
        std::fs::rename(&tmp_path, dest_path)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_res
}

pub fn path_exists_or_symlink(path: &Path) -> bool {
    path.exists() || path.symlink_metadata().is_ok()
}

pub fn remove_any_path(path: &Path) -> Result<bool> {
    let meta = match path.symlink_metadata() {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if meta.file_type().is_symlink() || meta.is_file() {
        std::fs::remove_file(path)?;
        return Ok(true);
    }
    if meta.is_dir() {
        // On Windows, a directory junction appears as a symlink/reparse dir; remove_dir first if symlink/junction.
        #[cfg(windows)]
        if std::fs::remove_dir(path).is_ok() {
            return Ok(true);
        }
        std::fs::remove_dir_all(path)?;
        return Ok(true);
    }
    Ok(false)
}

pub fn read_version_from_bundle(key: VariantKey, dir: &Path) -> Option<String> {
    if !dir.is_dir() {
        return None;
    }
    let version_file = dir.join("version.txt");
    if version_file.is_file()
        && let Ok(text) = std::fs::read_to_string(&version_file)
    {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }

    match key {
        VariantKey::Ide => {
            let product_json = dir.join("resources").join("app").join("product.json");
            if product_json.is_file()
                && let Ok(raw) = std::fs::read_to_string(&product_json)
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
            {
                let app_name = val
                    .get("applicationName")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if !app_name.is_empty() && app_name != "antigravity-ide" {
                    return None;
                }
                if let Some(ver) = val
                    .get("ideVersion")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(ver.to_string());
                }
            }
            None
        }
        VariantKey::App => {
            let asar = dir.join("resources").join("app.asar");
            if asar.is_file() && !dir.join("resources").join("app").join("product.json").is_file() {
                if let Ok(ver) = extract_hub_version_from_asar(&asar) {
                    return Some(ver);
                }
            }
            None
        }
    }
}

pub fn get_installed_version(key: VariantKey, paths: &Paths) -> Option<(String, std::path::PathBuf)> {
    let mut candidates = vec![paths.current_link(key)];
    candidates.extend(paths.legacy_user_dirs(key));
    candidates.extend(extra_discovered_dirs(key, paths));

    for candidate in candidates {
        if let Some(ver) = read_version_from_bundle(key, &candidate) {
            return Some((ver, candidate));
        }
    }
    None
}

pub fn find_external_installs(key: VariantKey, paths: &Paths) -> Vec<(String, std::path::PathBuf)> {
    let managed_root = paths.variant_root(key);
    let mut out = Vec::new();
    for dir in extra_discovered_dirs(key, paths) {
        if dir.starts_with(&managed_root) {
            continue;
        }
        if let Some(ver) = read_version_from_bundle(key, &dir) {
            out.push((ver, dir));
        }
    }
    out
}

pub fn has_any_installed_variant(paths: &Paths, exclude: &[crate::models::VariantKey]) -> bool {
    for key in crate::models::VariantKey::ALL {
        if exclude.contains(&key) {
            continue;
        }
        if path_exists_or_symlink(&paths.variant_root(key)) {
            return true;
        }
        if paths
            .legacy_user_dirs(key)
            .iter()
            .any(|d| path_exists_or_symlink(d))
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn reads_ide_version_from_product_json() {
        let dir = tempdir().unwrap();
        let app_dir = dir.path().join("resources").join("app");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(
            app_dir.join("product.json"),
            r#"{"ideVersion":"2.8.0","applicationName":"antigravity-ide"}"#,
        )
        .unwrap();
        assert_eq!(
            read_version_from_bundle(VariantKey::Ide, dir.path()),
            Some("2.8.0".to_string())
        );
        assert_eq!(read_version_from_bundle(VariantKey::App, dir.path()), None);
    }
}
