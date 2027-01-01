use serde::Deserialize;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use crate::error::{Result, UpdaterError};
use crate::http::{download_and_verify, http_get_json, http_get_text, probe_url_reachable};
use crate::models::{
    AppConfig, CheckResult, DEFAULT_REPO, NotifyState, ProgressEvent, ProgressStage, ReleaseInfo,
    VERSION, VariantKey, VariantStatus, parse_version_key,
};
use crate::paths::Paths;
use crate::platform::{
    self, FileLock, EMBEDDED_APP_ICON, atomic_write_bytes, check_disk_space,
    extra_discovered_dirs, find_external_installs, find_running_pids, find_running_pids_in_roots,
    get_installed_version, has_any_installed_variant, install_bundle_from_file, is_online,
    launch_variant, remove_external_install, self_replace_binary, terminate_pids_and_wait,
    uninstall_variant_platform,
};
use crate::upstream::{TargetOs, is_valid_sha256, resolve_custom_url, resolve_upstream};

#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub custom_url: Option<String>,
    pub custom_sha256: Option<String>,
    pub dry_run: bool,
    pub assume_yes: bool,
    pub force: bool,
    pub defer_if_running: bool,
    pub terminate_running: bool,
    pub relaunch_after: bool,
    pub arch_override: Option<String>,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            custom_url: None,
            custom_sha256: None,
            dry_run: false,
            assume_yes: false,
            force: false,
            defer_if_running: false,
            terminate_running: false,
            relaunch_after: false,
            arch_override: None,
        }
    }
}

pub fn load_config(paths: &Paths) -> AppConfig {
    let path = paths.config_path();
    if let Ok(raw) = fs::read_to_string(path)
        && let Ok(cfg) = serde_json::from_str::<AppConfig>(&raw)
    {
        return cfg;
    }
    AppConfig::default()
}

pub fn save_config(paths: &Paths, config: &AppConfig) -> Result<()> {
    let mut data = serde_json::to_string_pretty(config)?;
    data.push('\n');
    atomic_write_bytes(&paths.config_path(), data.as_bytes(), 0o600)
}

pub fn load_state(paths: &Paths) -> NotifyState {
    let path = paths.notify_state_path();
    if let Ok(raw) = fs::read_to_string(path)
        && let Ok(st) = serde_json::from_str::<NotifyState>(&raw)
    {
        return st;
    }
    NotifyState::default()
}

pub fn save_state(paths: &Paths, state: &NotifyState) -> Result<()> {
    let mut data = serde_json::to_string_pretty(state)?;
    data.push('\n');
    atomic_write_bytes(&paths.notify_state_path(), data.as_bytes(), 0o600)
}

pub fn clear_notified_variant(key: VariantKey, paths: &Paths) {
    let mut st = load_state(paths);
    if st.last_notified.remove(key.as_str()).is_some() {
        let _ = save_state(paths, &st);
    }
}

pub fn cleanup_state_dir(paths: &Paths) {
    let dir = paths.state_dir();
    if !dir.is_dir() {
        return;
    }
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() || p.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
                let _ = fs::remove_file(p);
            }
        }
    }
    let _ = fs::remove_dir(dir);
}

pub fn check_variants(
    targets: &[VariantKey],
    paths: &Paths,
    arch_override: Option<&str>,
) -> Result<Vec<CheckResult>> {
    let os = TargetOs::current();
    let mut out = Vec::with_capacity(targets.len());
    for &key in targets {
        let installed = get_installed_version(key, paths);
        let release = resolve_upstream(key, os, arch_override)?;
        let update_available = installed
            .as_ref()
            .is_none_or(|(ver, _)| ver != &release.version);
        out.push(CheckResult {
            variant: key.as_str().to_string(),
            name: key.spec().pretty_name.to_string(),
            installed: installed.as_ref().map(|(v, _)| v.clone()),
            latest: release.version,
            update_available,
            path: installed.map(|(_, p)| p.to_string_lossy().to_string()),
            url: release.url,
            sha256: release.sha256,
        });
    }
    Ok(out)
}

pub fn process_pending_cleanups(paths: &Paths) -> Vec<String> {
    let mut state = load_state(paths);
    if state.pending_cleanup.is_empty() {
        return Vec::new();
    }
    let mut logs = Vec::new();
    let mut remaining = BTreeMap::new();

    for (key_str, ext_dir) in state.pending_cleanup {
        let Ok(key) = VariantKey::parse(&key_str) else {
            continue;
        };
        if !ext_dir.exists() {
            continue;
        }
        if find_running_pids_in_roots(std::slice::from_ref(&ext_dir), paths).is_empty() {
            if let Ok(mut removed_logs) = remove_external_install(key, &ext_dir, paths) {
                logs.append(&mut removed_logs);
            } else {
                remaining.insert(key_str, ext_dir);
            }
        } else {
            remaining.insert(key_str, ext_dir);
        }
    }

    state.pending_cleanup = remaining;
    let _ = save_state(paths, &state);
    logs
}

pub fn restart_and_clean_external(
    key: VariantKey,
    ext_dir: &Path,
    paths: &Paths,
) -> Result<Vec<String>> {
    let mut logs = Vec::new();
    terminate_pids_and_wait(&[ext_dir.to_path_buf()], paths)?;
    logs.push(format!("Closed running external {} processes.", key.spec().pretty_name));
    let mut removed = remove_external_install(key, ext_dir, paths)?;
    logs.append(&mut removed);
    let mut st = load_state(paths);
    if st.pending_cleanup.remove(key.as_str()).is_some() {
        let _ = save_state(paths, &st);
    }
    let cfg = load_config(paths);
    launch_variant(key, paths, &cfg)?;
    logs.push(format!("Launched updated {}.", key.spec().pretty_name));
    Ok(logs)
}

pub fn collect_variant_statuses(
    paths: &Paths,
    fetch_upstream: bool,
    arch_override: Option<&str>,
) -> Vec<VariantStatus> {
    let _ = process_pending_cleanups(paths);
    let os = TargetOs::current();
    VariantKey::ALL
        .into_iter()
        .map(|key| {
            let installed = get_installed_version(key, paths);
            let running_pids = find_running_pids(key, paths);
            let managed_root = paths.variant_root(key);
            let externals = find_external_installs(key, paths);
            let external_shadow = if installed
                .as_ref()
                .is_some_and(|(_, dir)| dir.starts_with(&managed_root))
            {
                externals.into_iter().next()
            } else {
                None
            };
            let running_from_external = if let Some((_, ext_dir)) = &external_shadow {
                !find_running_pids_in_roots(&[ext_dir.clone()], paths).is_empty()
            } else {
                installed
                    .as_ref()
                    .is_some_and(|(_, dir)| !dir.starts_with(&managed_root) && !running_pids.is_empty())
            };

            let icon_png = fs::read(paths.icon_path(key))
                .ok()
                .or_else(|| {
                    installed
                        .as_ref()
                        .and_then(|(_, dir)| platform::extract_icon_bytes(key, dir).ok())
                })
                .or_else(|| Some(EMBEDDED_APP_ICON.to_vec()));

            let (latest_version, check_error) = if fetch_upstream {
                match resolve_upstream(key, os, arch_override) {
                    Ok(rel) => (Some(rel.version), None),
                    Err(err) => (None, Some(err.to_string())),
                }
            } else {
                (None, None)
            };

            VariantStatus {
                key,
                installed_version: installed.as_ref().map(|(v, _)| v.clone()),
                install_path: installed.map(|(_, p)| p),
                latest_version,
                running_pids,
                running_from_external,
                external_shadow,
                icon_png,
                check_error,
            }
        })
        .collect()
}

pub fn install_or_update_variant<F, P>(
    key: VariantKey,
    paths: &Paths,
    opts: &InstallOptions,
    cancel: Option<&AtomicBool>,
    mut confirm_running: P,
    mut on_progress: F,
    logs: &mut Vec<String>,
) -> Result<()>
where
    F: FnMut(ProgressEvent),
    P: FnMut(&[u32]) -> bool,
{
    let spec = key.spec();
    let os = TargetOs::current();

    on_progress(ProgressEvent {
        stage: ProgressStage::Resolving,
        message: format!("Resolving upstream release for {}...", spec.pretty_name),
    });

    let mut release: ReleaseInfo = match opts.custom_url.as_deref() {
        Some(url) => resolve_custom_url(key, url)?,
        None => resolve_upstream(key, os, opts.arch_override.as_deref())?,
    };
    if let Some(sha) = opts
        .custom_sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !is_valid_sha256(sha) {
            return Err(UpdaterError::new(format!(
                "Invalid SHA-256 checksum format: {sha:?}"
            )));
        }
        release.sha256 = Some(sha.to_ascii_lowercase());
    }

    let installed_ver = get_installed_version(key, paths).map(|(v, _)| v);
    if !opts.force
        && opts.custom_url.is_none()
        && installed_ver.as_deref() == Some(release.version.as_str())
    {
        logs.push(format!(
            "{} is already up to date ({}).",
            spec.pretty_name, release.version
        ));
        on_progress(ProgressEvent {
            stage: ProgressStage::Done,
            message: format!("{} is up to date ({}).", spec.pretty_name, release.version),
        });
        return Ok(());
    }

    if opts.dry_run {
        let action = match installed_ver.as_deref() {
            None => "install".to_string(),
            Some(old) => format!("update ({old} -> {})", release.version),
        };
        logs.push(format!(
            "[dry-run] Would {action} {} from {}",
            spec.pretty_name, release.url
        ));
        let legacy = platform::detect_legacy_issues(&[key], paths);
        for w in legacy.rpm_warnings {
            logs.push(w);
        }
        for cmd in legacy.cleanup_commands {
            logs.push(format!("[dry-run] Legacy cleanup: {cmd}"));
        }
        on_progress(ProgressEvent {
            stage: ProgressStage::Done,
            message: format!("[dry-run] Preview complete for {}.", spec.pretty_name),
        });
        return Ok(());
    }

    let pids = find_running_pids(key, paths);
    if !pids.is_empty() {
        let pid_list: Vec<String> = pids.iter().map(ToString::to_string).collect();
        if opts.defer_if_running {
            logs.push(format!(
                "{} is currently running (PIDs: {}); deferring update.",
                spec.pretty_name,
                pid_list.join(", ")
            ));
            return Ok(());
        }
        if !opts.assume_yes && !confirm_running(&pids) {
            logs.push("Update cancelled.".to_string());
            return Ok(());
        }
        if opts.terminate_running {
            let mut roots = vec![paths.variant_root(key)];
            roots.extend(paths.legacy_user_dirs(key));
            roots.extend(extra_discovered_dirs(key, paths));
            terminate_pids_and_wait(&roots, paths)?;
            logs.push(format!(
                "Closed running {} processes (PIDs: {}).",
                spec.pretty_name,
                pid_list.join(", ")
            ));
        } else {
            logs.push(format!(
                "Warning: {} is running (PIDs: {}); continuing.",
                spec.pretty_name,
                pid_list.join(", ")
            ));
        }
    }

    check_disk_space(&paths.variant_root(key))?;

    let staging_root = paths.staging_dir(key);
    fs::create_dir_all(&staging_root)?;
    let staging_run = tempfile::Builder::new()
        .prefix("stage-")
        .tempdir_in(&staging_root)?;

    let ext = if release.url.to_ascii_lowercase().ends_with(".zip") {
        "package.zip"
    } else if release.url.to_ascii_lowercase().ends_with(".exe") {
        "installer.exe"
    } else {
        "package.tar.gz"
    };
    let archive_path = staging_run.path().join(ext);
    // Custom URLs often omit Content-Length (chunked CDN responses), so only enforce it for upstream App tarballs.
    let require_cl = opts.custom_url.is_none() && release.sha256.is_none();

    download_and_verify(
        &release.url,
        &archive_path,
        release.sha256.as_deref(),
        require_cl,
        cancel,
        |downloaded, total| {
            let pct = total
                .filter(|&t| t > 0)
                .map(|t| format!(" ({:.1}%)", (downloaded as f64 * 100.0) / t as f64))
                .unwrap_or_default();
            on_progress(ProgressEvent {
                stage: ProgressStage::Downloading { downloaded, total },
                message: format!(
                    "Downloading {} {}{pct}",
                    spec.pretty_name, release.version
                ),
            });
        },
    )?;

    on_progress(ProgressEvent {
        stage: ProgressStage::Extracting,
        message: format!("Extracting and installing {} {}...", spec.pretty_name, release.version),
    });

    let config = load_config(paths);
    let outcome = install_bundle_from_file(
        key,
        &release.version,
        &archive_path,
        staging_run.path(),
        paths,
        &config,
        opts.defer_if_running,
    )?;

    let Some(outcome) = outcome else {
        logs.push(format!(
            "{} started running during download; deferring swap.",
            spec.pretty_name
        ));
        return Ok(());
    };

    clear_notified_variant(key, paths);
    logs.push(format!("Installed {} {}.", spec.pretty_name, release.version));
    for old_link in outcome.migrated_bin_links {
        logs.push(format!(
            "Migrated CLI launcher: {} -> {}.",
            old_link.display(),
            paths.bin_link(key).display()
        ));
    }
    for dir in outcome.removed_legacy_dirs {
        logs.push(format!("Removed legacy user directory {}.", dir.display()));
    }
    for ext_log in outcome.removed_external_logs {
        logs.push(ext_log);
    }
    if let Some(ext_dir) = outcome.deferred_external_cleanup {
        let mut st = load_state(paths);
        st.pending_cleanup.insert(key.as_str().to_string(), ext_dir.clone());
        let _ = save_state(paths, &st);
        logs.push(format!(
            "Old copy {} is still running; queued for automatic removal when closed.",
            ext_dir.display()
        ));
    }
    if outcome.repositioned_legacy_desktop {
        logs.push(format!(
            "Preserved legacy v1.x launcher as {}-legacy.desktop.",
            spec.short_name
        ));
    }
    if outcome.not_in_path {
        logs.push(format!(
            "Note: {} is not in PATH. Add it to launch '{}' from your shell.",
            paths.bin_dir.display(),
            spec.binary_name
        ));
    }

    if opts.relaunch_after {
        match launch_variant(key, paths, &config) {
            Ok(()) => logs.push(format!("Relaunched {}.", spec.pretty_name)),
            Err(err) => logs.push(format!("Warning: relaunch failed: {err}")),
        }
    }

    let legacy = platform::detect_legacy_issues(&[key], paths);
    for w in legacy.rpm_warnings {
        logs.push(w);
    }
    for cmd in legacy.cleanup_commands {
        logs.push(format!("Legacy system files detected. Run: {cmd}"));
    }

    on_progress(ProgressEvent {
        stage: ProgressStage::Done,
        message: format!("{} {} installed.", spec.pretty_name, release.version),
    });

    Ok(())
}

pub fn uninstall_variants(
    targets: &[VariantKey],
    paths: &Paths,
    user_only: bool,
    remove_self: bool,
    dry_run: bool,
    logs: &mut Vec<String>,
) -> Result<()> {
    for &key in targets {
        let pids = find_running_pids(key, paths);
        if !pids.is_empty() {
            let pid_list: Vec<String> = pids.iter().map(ToString::to_string).collect();
            logs.push(format!(
                "Warning: {} is currently running (PIDs: {}).",
                key.spec().pretty_name,
                pid_list.join(", ")
            ));
        }
    }

    let removed_any =
        uninstall_variant_platform(targets, paths, user_only, remove_self, dry_run, logs)?;

    if !dry_run && !has_any_installed_variant(paths, &[]) {
        cleanup_state_dir(paths);
    }

    if !removed_any {
        logs.push("No installed Antigravity files found for the selected variant(s).".to_string());
    }

    Ok(())
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

pub fn parse_sha256sums(content: &str, filename: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let digest = parts.next()?.trim();
        let rest = parts
            .next()?
            .trim()
            .trim_start_matches('*')
            .trim()
            .trim_start_matches("./");
        if rest == filename && is_valid_sha256(digest) {
            return Some(digest.to_ascii_lowercase());
        }
    }
    None
}

fn release_asset_name() -> String {
    let os = if cfg!(windows) { "windows" } else { "linux" };
    let arch = match env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        other => other,
    };
    let ext = if cfg!(windows) { ".exe" } else { "" };
    format!("antigravity-update-{os}-{arch}{ext}")
}

pub fn check_self_update_available() -> Result<Option<(String, String, String)>> {
    let api_url = env::var("ANTIGRAVITY_RELEASE_API_URL").unwrap_or_else(|_| {
        let repo = env::var("ANTIGRAVITY_RELEASE_REPO").unwrap_or_else(|_| DEFAULT_REPO.to_string());
        format!("https://api.github.com/repos/{repo}/releases/latest")
    });

    let release: GithubRelease = http_get_json(&api_url)?;
    let latest_ver = release.tag_name.trim().trim_start_matches('v').to_string();
    let latest_key = parse_version_key(&latest_ver)?;
    let current_key = parse_version_key(VERSION)?;
    if latest_key <= current_key {
        return Ok(None);
    }

    let preferred = release_asset_name();
    let fallback = if cfg!(windows) {
        "antigravity-update.exe"
    } else {
        "antigravity-update"
    };

    let assets: BTreeMap<&str, &str> = release
        .assets
        .iter()
        .map(|a| (a.name.as_str(), a.browser_download_url.as_str()))
        .collect();

    let sums_url = assets
        .get("SHA256SUMS")
        .copied()
        .ok_or_else(|| UpdaterError::new("Release is missing SHA256SUMS asset"))?;

    let (asset_name, asset_url) = if let Some(&u) = assets.get(preferred.as_str()) {
        (preferred, u.to_string())
    } else if let Some(&u) = assets.get(fallback) {
        (fallback.to_string(), u.to_string())
    } else {
        return Err(UpdaterError::new(format!(
            "Release is missing {preferred} (or {fallback}) asset"
        )));
    };

    Ok(Some((latest_ver, asset_name, format!("{sums_url}|{asset_url}"))))
}

pub fn self_update(dry_run: bool, force: bool, logs: &mut Vec<String>) -> Result<()> {
    let api_url = env::var("ANTIGRAVITY_RELEASE_API_URL").unwrap_or_else(|_| {
        let repo = env::var("ANTIGRAVITY_RELEASE_REPO").unwrap_or_else(|_| DEFAULT_REPO.to_string());
        format!("https://api.github.com/repos/{repo}/releases/latest")
    });

    let release: GithubRelease = http_get_json(&api_url)?;
    let latest_ver = release.tag_name.trim().trim_start_matches('v').to_string();
    let latest_key = parse_version_key(&latest_ver)?;
    let current_key = parse_version_key(VERSION)?;

    if !force && latest_key <= current_key {
        logs.push(format!("antigravity-update is already up to date ({VERSION})."));
        return Ok(());
    }

    if dry_run {
        logs.push(format!(
            "[dry-run] Would update antigravity-update {VERSION} -> {latest_ver}."
        ));
        return Ok(());
    }

    let preferred = release_asset_name();
    let fallback = if cfg!(windows) {
        "antigravity-update.exe"
    } else {
        "antigravity-update"
    };
    let assets: BTreeMap<&str, &str> = release
        .assets
        .iter()
        .map(|a| (a.name.as_str(), a.browser_download_url.as_str()))
        .collect();

    let sums_url = assets
        .get("SHA256SUMS")
        .copied()
        .ok_or_else(|| UpdaterError::new("Release is missing SHA256SUMS asset"))?;
    let (asset_name, asset_url) = if let Some(&u) = assets.get(preferred.as_str()) {
        (preferred, u)
    } else if let Some(&u) = assets.get(fallback) {
        (fallback.to_string(), u)
    } else {
        return Err(UpdaterError::new(format!(
            "Release is missing {preferred} (or {fallback}) asset"
        )));
    };

    let sums_text = http_get_text(sums_url, 30, None)?;
    let expected_sha = parse_sha256sums(&sums_text, &asset_name).ok_or_else(|| {
        UpdaterError::new(format!(
            "SHA256SUMS does not contain an entry for {asset_name}"
        ))
    })?;

    let target_exe = env::current_exe()?;
    let parent = target_exe
        .parent()
        .ok_or_else(|| UpdaterError::new("Cannot resolve executable parent directory"))?;
    let tmp_path = parent.join(format!(
        ".antigravity-update.{}.tmp",
        std::process::id()
    ));

    let dl_res = download_and_verify(
        asset_url,
        &tmp_path,
        Some(&expected_sha),
        false,
        None,
        |_, _| {},
    );
    if let Err(err) = dl_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = validate_executable_header(&tmp_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = self_replace_binary(&tmp_path, &target_exe) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    logs.push(format!("Updated antigravity-update {VERSION} -> {latest_ver}."));
    Ok(())
}

fn validate_executable_header(path: &Path) -> Result<()> {
    use std::io::Read;
    let mut f = fs::File::open(path)?;
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic)?;
    #[cfg(unix)]
    if &magic != b"\x7fELF" && &magic[..2] != b"#!" {
        return Err(UpdaterError::new(
            "Downloaded binary failed ELF/script header check",
        ));
    }
    #[cfg(windows)]
    if &magic[..2] != b"MZ" {
        return Err(UpdaterError::new("Downloaded binary failed PE (MZ) check"));
    }
    Ok(())
}

pub fn background_check(paths: &Paths, arch_override: Option<&str>, logs: &mut Vec<String>) -> Result<()> {
    logs.extend(process_pending_cleanups(paths));
    let mut installed: Vec<(VariantKey, String)> = Vec::new();
    for key in VariantKey::ALL {
        if let Some((ver, _)) = get_installed_version(key, paths) {
            installed.push((key, ver));
        }
    }
    if installed.is_empty() || !is_online(paths) {
        return Ok(());
    }

    let _lock = match FileLock::acquire(&paths.lock_path()) {
        Ok(l) => l,
        Err(e) if e.is_lock() => return Ok(()),
        Err(e) => return Err(e),
    };

    let config = load_config(paths);
    let os = TargetOs::current();
    let mut outdated: Vec<(VariantKey, String)> = Vec::new();

    for (key, inst_ver) in installed {
        match resolve_upstream(key, os, arch_override) {
            Ok(rel) => {
                if rel.version != inst_ver {
                    outdated.push((key, rel.version));
                }
            }
            Err(err) => {
                logs.push(format!("Background check skipped {}: {err}", key.as_str()));
            }
        }
    }

    if outdated.is_empty() {
        return Ok(());
    }

    if config.auto_update {
        let opts = InstallOptions {
            defer_if_running: true,
            arch_override: arch_override.map(ToString::to_string),
            ..Default::default()
        };
        for (key, _) in outdated {
            if let Err(err) = install_or_update_variant(
                key,
                paths,
                &opts,
                None,
                |_| false,
                |_| {},
                logs,
            ) {
                logs.push(format!(
                    "Background auto-update failed for {}: {err}",
                    key.as_str()
                ));
            }
        }
        return Ok(());
    }

    let mut state = load_state(paths);
    let to_notify: Vec<(VariantKey, String)> = outdated
        .into_iter()
        .filter(|(k, v)| state.last_notified.get(k.as_str()) != Some(v))
        .collect();
    if to_notify.is_empty() {
        return Ok(());
    }

    if platform::dispatch_update_notification(&to_notify, paths) {
        for (k, v) in to_notify {
            state.last_notified.insert(k.as_str().to_string(), v);
        }
        let _ = save_state(paths, &state);
    }

    Ok(())
}

pub fn run_smoke_test(targets: &[VariantKey], resolve_only: bool) -> Result<()> {
    let mut failures = 0usize;
    for &key in targets {
        let res: Result<String> = (|| {
            let linux_x64 = resolve_upstream(key, TargetOs::Linux, Some("x86_64"))?;
            let linux_arm = resolve_upstream(key, TargetOs::Linux, Some("aarch64"))?;
            let win_x64 = resolve_upstream(key, TargetOs::Windows, Some("x86_64"))?;
            let win_arm = resolve_upstream(key, TargetOs::Windows, Some("aarch64"))?;

            let s_lx = probe_url_reachable(&linux_x64.url, 30)?;
            let s_la = probe_url_reachable(&linux_arm.url, 30)?;
            let s_wx = probe_url_reachable(&win_x64.url, 30)?;
            let s_wa = probe_url_reachable(&win_arm.url, 30)?;

            let mut msg = format!(
                "version={} linux-x64=HTTP {s_lx} linux-arm64=HTTP {s_la} win-x64=HTTP {s_wx} win-arm64=HTTP {s_wa}",
                linux_x64.version
            );

            if !resolve_only && key == VariantKey::Ide {
                let tmp = tempfile::tempdir()?;
                let dst = tmp.path().join("ide.tar.gz");
                let digest = download_and_verify(
                    &linux_x64.url,
                    &dst,
                    linux_x64.sha256.as_deref(),
                    false,
                    None,
                    |_, _| {},
                )?;
                msg.push_str(&format!(" sha256={}...", &digest[..12]));
            }
            Ok(msg)
        })();

        match res {
            Ok(detail) => println!("[PASS] {}: {detail}", key.as_str()),
            Err(err) => {
                failures += 1;
                eprintln!("[FAIL] {}: {err}", key.as_str());
            }
        }
    }
    if failures > 0 {
        return Err(UpdaterError::new(format!("{failures} smoke test(s) failed")));
    }
    Ok(())
}

pub fn format_bytes(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    const KB: f64 = 1024.0;
    if bytes as f64 >= MB {
        format!("{:.1} MB", bytes as f64 / MB)
    } else if bytes as f64 >= KB {
        format!("{:.0} KB", bytes as f64 / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn parses_sha256sums_correctly() {
        let digest = "a".repeat(64);
        let text = format!("# comment\n{digest}  *antigravity-update-linux-x86_64\n");
        assert_eq!(
            parse_sha256sums(&text, "antigravity-update-linux-x86_64"),
            Some(digest)
        );
        assert_eq!(parse_sha256sums(&text, "missing"), None);
    }

    #[test]
    fn config_roundtrip() {
        let dir = tempdir().unwrap();
        let mut env_map = BTreeMap::new();
        env_map.insert("HOME".into(), dir.path().to_string_lossy().into());
        env_map.insert("XDG_CONFIG_HOME".into(), dir.path().join("cfg").to_string_lossy().into());
        env_map.insert("XDG_DATA_HOME".into(), dir.path().join("data").to_string_lossy().into());
        env_map.insert("XDG_STATE_HOME".into(), dir.path().join("state").to_string_lossy().into());
        let paths = Paths::from_env_map(&env_map);

        let cfg = AppConfig {
            timer_enabled: false,
            auto_update: true,
            wayland_gpu_flags: false,
        };
        save_config(&paths, &cfg).unwrap();
        assert_eq!(load_config(&paths), cfg);
    }

    #[test]
    fn processes_pending_external_cleanup() {
        let dir = tempdir().unwrap();
        let mut env_map = BTreeMap::new();
        env_map.insert("HOME".into(), dir.path().to_string_lossy().into());
        env_map.insert("XDG_CONFIG_HOME".into(), dir.path().join("cfg").to_string_lossy().into());
        env_map.insert("XDG_DATA_HOME".into(), dir.path().join("data").to_string_lossy().into());
        env_map.insert("XDG_STATE_HOME".into(), dir.path().join("state").to_string_lossy().into());
        let paths = Paths::from_env_map(&env_map);

        let old_ext = dir.path().join("OldIDE");
        fs::create_dir_all(&old_ext).unwrap();
        fs::write(old_ext.join("dummy"), b"x").unwrap();

        let mut st = NotifyState::default();
        st.pending_cleanup.insert("ide".into(), old_ext.clone());
        save_state(&paths, &st).unwrap();

        let logs = process_pending_cleanups(&paths);
        assert!(!old_ext.exists());
        assert!(logs.iter().any(|l| l.contains("Removed old external install")));
        assert!(load_state(&paths).pending_cleanup.is_empty());
    }
}
