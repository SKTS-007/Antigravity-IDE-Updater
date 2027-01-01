use std::env;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::archive::{extract_tar_gz, extract_zip};
use crate::asar::extract_hub_icon_from_asar;
use crate::error::{Result, UpdaterError};
use crate::models::{
    AppConfig, LEGACY_MARKER, MIN_FREE_BYTES, NOTIFY_TIMEOUT_SECONDS, NOTIFY_UNIT_NAME, PNG_MAGIC,
    VariantKey, VariantSpec, WAYLAND_FLAGS,
};
use crate::paths::Paths;
use crate::platform::{
    LegacyReport, atomic_write_bytes, get_installed_version, has_any_installed_variant,
    path_exists_or_symlink, read_version_from_bundle, remove_any_path,
};

pub const EMBEDDED_APP_ICON: &[u8] = include_bytes!("../../antigravity.png");

const TERMINAL_FALLBACKS: &[(&str, &[&str])] = &[
    ("xdg-terminal-exec", &[]),
    ("ptyxis", &["--"]),
    ("konsole", &["-e"]),
    ("gnome-terminal", &["--"]),
    ("xfce4-terminal", &["-x"]),
    ("alacritty", &["-e"]),
    ("kitty", &[]),
    ("foot", &[]),
    ("wezterm", &["start", "--"]),
    ("xterm", &["-e"]),
];

pub struct FileLock {
    file: File,
}

impl FileLock {
    pub fn acquire(lock_path: &Path) -> Result<Self> {
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(lock_path)?;

        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error().unwrap_or(0);
            if raw == libc::EACCES || raw == libc::EAGAIN || raw == libc::EWOULDBLOCK {
                return Err(UpdaterError::lock(format!(
                    "Another antigravity-update process holds {}",
                    lock_path.display()
                )));
            }
            return Err(UpdaterError::new(format!(
                "Failed to acquire lock {}: {err}",
                lock_path.display()
            )));
        }

        Ok(Self { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

pub fn is_graphical_session() -> bool {
    env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        || env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
}

pub fn cleanup_pending_self_update() {}

pub fn attach_parent_console() {}

pub fn free_disk_space_bytes(target_dir: &Path) -> Option<u64> {
    let mut check_path = target_dir.to_path_buf();
    while !check_path.exists() {
        let parent = check_path.parent()?;
        if parent == check_path {
            break;
        }
        check_path = parent.to_path_buf();
    }
    let c_path = CString::new(check_path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

pub fn check_disk_space(target_dir: &Path) -> Result<()> {
    let free_bytes = free_disk_space_bytes(target_dir).ok_or_else(|| {
        UpdaterError::new(format!(
            "Failed to inspect disk space at {}",
            target_dir.display()
        ))
    })?;
    if free_bytes < MIN_FREE_BYTES {
        return Err(UpdaterError::new(format!(
            "Insufficient disk space at {}: {} MB free, {} MB required",
            target_dir.display(),
            free_bytes / (1024 * 1024),
            MIN_FREE_BYTES / (1024 * 1024)
        )));
    }
    Ok(())
}

pub fn open_folder(path: &Path) -> Result<()> {
    let target = if path.exists() {
        path.to_path_buf()
    } else {
        path.parent().unwrap_or(path).to_path_buf()
    };
    Command::new("xdg-open")
        .arg(&target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

pub fn find_running_pids_in_roots(roots_input: &[PathBuf], paths: &Paths) -> Vec<u32> {
    if !paths.proc_root.is_dir() {
        return Vec::new();
    }

    let mut roots: Vec<String> = Vec::new();
    for cand in roots_input {
        let raw = cand.to_string_lossy().to_string();
        if !roots.contains(&raw) {
            roots.push(raw);
        }
        if let Ok(resolved) = fs::canonicalize(cand) {
            let res_str = resolved.to_string_lossy().to_string();
            if !roots.contains(&res_str) {
                roots.push(res_str);
            }
        }
    }

    let prefixes: Vec<String> = roots
        .iter()
        .map(|r| format!("{}/", r.trim_end_matches('/')))
        .collect();

    let mut matched = Vec::new();
    let Ok(entries) = fs::read_dir(&paths.proc_root) else {
        return matched;
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        let Ok(exe_path) = fs::read_link(entry.path().join("exe")) else {
            continue;
        };
        let exe_str = exe_path.to_string_lossy();
        let cleaned = exe_str.strip_suffix(" (deleted)").unwrap_or(&exe_str);
        if roots
            .iter()
            .zip(prefixes.iter())
            .any(|(r, p)| cleaned == r || cleaned.starts_with(p))
        {
            matched.push(pid);
        }
    }

    matched.sort_unstable();
    matched
}

pub fn find_running_pids(key: VariantKey, paths: &Paths) -> Vec<u32> {
    let mut candidates = vec![paths.variant_root(key)];
    candidates.extend(paths.legacy_user_dirs(key));
    candidates.extend(extra_discovered_dirs(key, paths));
    if let Some((_, detected_dir)) = get_installed_version(key, paths) {
        candidates.push(detected_dir);
    }
    find_running_pids_in_roots(&candidates, paths)
}

pub fn is_user_owned_dir(dir: &Path, paths: &Paths) -> bool {
    dir.starts_with(&paths.home)
}

pub fn terminate_pids_and_wait(roots: &[PathBuf], paths: &Paths) -> Result<()> {
    let initial = find_running_pids_in_roots(roots, paths);
    if initial.is_empty() {
        return Ok(());
    }
    for &pid in &initial {
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    for _ in 0..34 {
        std::thread::sleep(std::time::Duration::from_millis(150));
        if find_running_pids_in_roots(roots, paths).is_empty() {
            return Ok(());
        }
    }
    let remaining = find_running_pids_in_roots(roots, paths);
    for &pid in &remaining {
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
    for _ in 0..10 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if find_running_pids_in_roots(roots, paths).is_empty() {
            return Ok(());
        }
    }
    let stuck = find_running_pids_in_roots(roots, paths);
    if !stuck.is_empty() {
        return Err(UpdaterError::new(format!(
            "Failed to stop running processes (PIDs: {})",
            stuck.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
        )));
    }
    Ok(())
}

fn migrate_kde_shortcut_references(
    old_desktop_names: &[String],
    new_desktop_name: &str,
    paths: &Paths,
) -> Vec<String> {
    if old_desktop_names.is_empty() {
        return Vec::new();
    }
    let new_token = format!("applications:{new_desktop_name}");
    let old_tokens: Vec<String> = old_desktop_names
        .iter()
        .map(|n| format!("applications:{n}"))
        .collect();
    let mut updated_files = Vec::new();

    for cfg_name in [
        "plasma-org.kde.plasma.desktop-appletsrc",
        "kactivitymanagerd-statsrc",
    ] {
        let cfg_path = paths.xdg_config_home.join(cfg_name);
        let Ok(raw) = fs::read_to_string(&cfg_path) else {
            continue;
        };
        let mut changed = false;
        let mut out_lines = Vec::new();
        for line in raw.lines() {
            if let Some((prefix, rest)) = line
                .strip_prefix("launchers=")
                .map(|r| ("launchers=", r))
                .or_else(|| line.strip_prefix("ordering=").map(|r| ("ordering=", r)))
            {
                let mut items: Vec<String> = Vec::new();
                for part in rest.split(',') {
                    let mapped = if old_tokens.iter().any(|t| t == part) {
                        changed = true;
                        new_token.clone()
                    } else {
                        part.to_string()
                    };
                    if !mapped.is_empty() && !items.contains(&mapped) {
                        items.push(mapped);
                    }
                }
                out_lines.push(format!("{prefix}{}", items.join(",")));
            } else {
                out_lines.push(line.to_string());
            }
        }
        if changed {
            let mut text = out_lines.join("\n");
            if raw.ends_with('\n') {
                text.push('\n');
            }
            if atomic_write_bytes(&cfg_path, text.as_bytes(), 0o600).is_ok() {
                updated_files.push(cfg_name.to_string());
            }
        }
    }
    updated_files
}

fn user_desktop_dir(paths: &Paths) -> PathBuf {
    if let Some(dir) = env::var_os("XDG_DESKTOP_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    let user_dirs = paths.xdg_config_home.join("user-dirs.dirs");
    if let Ok(raw) = fs::read_to_string(user_dirs) {
        for line in raw.lines() {
            let trimmed = line.trim();
            if let Some(val) = trimmed.strip_prefix("XDG_DESKTOP_DIR=") {
                let unquoted = val.trim().trim_matches('"').trim_matches('\'');
                if let Some(rel) = unquoted.strip_prefix("$HOME/") {
                    return paths.home.join(rel);
                }
                if !unquoted.is_empty() {
                    return PathBuf::from(unquoted);
                }
            }
        }
    }
    paths.home.join("Desktop")
}

fn preferred_cli_exec(paths: &Paths) -> PathBuf {
    let installed = paths.cli_bin_path();
    if installed.is_file() {
        installed
    } else {
        env::current_exe().unwrap_or(installed)
    }
}

fn update_desktop_shortcuts_for_external(
    key: VariantKey,
    ext_dir: &Path,
    paths: &Paths,
) -> Vec<PathBuf> {
    let mut updated = Vec::new();
    let desktop_dir = user_desktop_dir(paths);
    let Ok(entries) = fs::read_dir(&desktop_dir) else {
        return updated;
    };
    let ext_canon = fs::canonicalize(ext_dir).unwrap_or_else(|_| ext_dir.to_path_buf());
    let spec = key.spec();
    let cli_exec = preferred_cli_exec(paths);
    let wayland_flags = crate::core::load_config(paths).wayland_gpu_flags;
    let new_content = render_desktop_entry(&spec, &paths.bin_link(key), &cli_exec, wayland_flags);

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        if text.contains(LEGACY_MARKER) {
            continue;
        }
        let matches_ext = text.lines().any(|line| {
            line.strip_prefix("Exec=")
                .and_then(|e| extract_bundle_dir_from_exec(e, key))
                .is_some_and(|dir| dir == ext_dir || dir == ext_canon)
        });
        if matches_ext && atomic_write_bytes(&path, new_content.as_bytes(), 0o755).is_ok() {
            updated.push(path);
        }
    }
    updated
}

pub fn remove_stale_external_desktops(key: VariantKey, ext_dir: &Path, paths: &Paths) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    let mut removed_names = Vec::new();
    if let Ok(entries) = fs::read_dir(paths.applications_dir()) {
        let ext_canon = fs::canonicalize(ext_dir).unwrap_or_else(|_| ext_dir.to_path_buf());
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop")
                || path == paths.desktop_path(key)
            {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            if text.contains(LEGACY_MARKER) {
                continue;
            }
            let matches_ext = text.lines().any(|line| {
                line.strip_prefix("Exec=")
                    .and_then(|e| extract_bundle_dir_from_exec(e, key))
                    .is_some_and(|dir| dir == ext_dir || dir == ext_canon)
            });
            if matches_ext && fs::remove_file(&path).is_ok() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    removed_names.push(name.to_string());
                }
                removed.push(path);
            }
        }
    }

    let new_desktop_name = format!("{}.desktop", key.spec().short_name);
    let _ = migrate_kde_shortcut_references(&removed_names, &new_desktop_name, paths);
    let _ = update_desktop_shortcuts_for_external(key, ext_dir, paths);
    removed
}

pub fn remove_external_install(key: VariantKey, ext_dir: &Path, paths: &Paths) -> Result<Vec<String>> {
    let pids = find_running_pids_in_roots(&[ext_dir.to_path_buf()], paths);
    if !pids.is_empty() {
        let pid_list: Vec<String> = pids.iter().map(ToString::to_string).collect();
        return Err(UpdaterError::new(format!(
            "Close the running external {} first (PIDs: {}) before removing {}",
            key.spec().pretty_name,
            pid_list.join(", "),
            ext_dir.display()
        )));
    }
    let mut logs = Vec::new();
    for desktop in remove_stale_external_desktops(key, ext_dir, paths) {
        logs.push(format!(
            "Replaced stale desktop launcher {} with {}.",
            desktop.display(),
            paths.desktop_path(key).display()
        ));
    }
    if paths.bin_link(key).exists() && !paths.desktop_path(key).is_file() {
        let spec = key.spec();
        let cli_exec = preferred_cli_exec(paths);
        let wayland_flags = crate::core::load_config(paths).wayland_gpu_flags;
        let content = render_desktop_entry(&spec, &paths.bin_link(key), &cli_exec, wayland_flags);
        let _ = atomic_write_bytes(&paths.desktop_path(key), content.as_bytes(), 0o644);
    }
    if remove_any_path(ext_dir)? {
        logs.push(format!("Removed old external install {}.", ext_dir.display()));
    }
    refresh_desktop_caches(paths);
    Ok(logs)
}

fn atomic_symlink(target: &Path, link_path: &Path) -> Result<()> {
    if let Some(parent) = link_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = link_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("link");
    let tmp = link_path.with_file_name(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_file(&tmp);
    symlink(target, &tmp)?;
    if let Err(e) = fs::rename(&tmp, link_path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

fn resolve_archive_binary(spec: &VariantSpec, extracted_dir: &Path) -> Result<PathBuf> {
    let mut candidates = vec![spec.binary_name];
    candidates.extend_from_slice(spec.legacy_binary_names);
    for name in &candidates {
        let candidate = extracted_dir.join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(UpdaterError::new(format!(
        "Expected binary ({}) not found in extracted archive",
        candidates.join(", ")
    )))
}

pub fn extract_icon_bytes(key: VariantKey, bundle_dir: &Path) -> Result<Vec<u8>> {
    match key {
        VariantKey::App => extract_hub_icon_from_asar(&bundle_dir.join("resources").join("app.asar")),
        VariantKey::Ide => {
            let icon_file = bundle_dir
                .join("resources")
                .join("app")
                .join("resources")
                .join("linux")
                .join("code.png");
            if !icon_file.is_file() {
                return Err(UpdaterError::new(format!(
                    "IDE icon not found at {}",
                    icon_file.display()
                )));
            }
            let data = fs::read(&icon_file)?;
            if !data.starts_with(PNG_MAGIC) {
                return Err(UpdaterError::new(format!(
                    "IDE icon at {} is not a valid PNG",
                    icon_file.display()
                )));
            }
            Ok(data)
        }
    }
}

fn file_contains_legacy_marker(path: &Path) -> bool {
    fs::read_to_string(path)
        .map(|s| s.contains(LEGACY_MARKER))
        .unwrap_or(false)
}

fn preserve_legacy_desktop(key: VariantKey, paths: &Paths) -> Result<bool> {
    let short = key.spec().short_name;
    let local_desktop = paths.desktop_path(key);
    let local_legacy = paths.applications_dir().join(format!("{short}-legacy.desktop"));
    let sys_desktop = paths.system_applications_dir.join(format!("{short}.desktop"));
    let mut repositioned = false;

    if local_desktop.is_file() && file_contains_legacy_marker(&local_desktop) {
        fs::create_dir_all(paths.applications_dir())?;
        fs::rename(&local_desktop, &local_legacy)?;
        repositioned = true;
    }

    if sys_desktop.is_file() && file_contains_legacy_marker(&sys_desktop) && !local_legacy.exists() {
        fs::create_dir_all(paths.applications_dir())?;
        fs::copy(&sys_desktop, &local_legacy)?;
        repositioned = true;
    }

    let _ = fs::remove_file(paths.applications_dir().join(format!("{short}-2.desktop")));
    Ok(repositioned)
}

fn find_legacy_user_desktops_to_remove(key: VariantKey, paths: &Paths) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for legacy_short in key.spec().legacy_short_names {
        let stale_two = paths
            .applications_dir()
            .join(format!("{legacy_short}-2.desktop"));
        if path_exists_or_symlink(&stale_two) && !stale_two.is_dir() {
            found.push(stale_two);
        }
        let old_desktop = paths.applications_dir().join(format!("{legacy_short}.desktop"));
        if path_exists_or_symlink(&old_desktop)
            && !old_desktop.is_dir()
            && !file_contains_legacy_marker(&old_desktop)
        {
            found.push(old_desktop);
        }
        let sys_legacy = paths
            .system_applications_dir
            .join(format!("{legacy_short}.desktop"));
        let user_legacy_copy = paths
            .applications_dir()
            .join(format!("{legacy_short}-legacy.desktop"));
        if sys_legacy.is_file()
            && user_legacy_copy.is_file()
            && file_contains_legacy_marker(&sys_legacy)
            && file_contains_legacy_marker(&user_legacy_copy)
        {
            found.push(user_legacy_copy);
        }
    }
    found
}

fn render_desktop_entry(
    spec: &VariantSpec,
    bin_path: &Path,
    cli_path: &Path,
    wayland_gpu_flags: bool,
) -> String {
    let flags = if wayland_gpu_flags {
        format!(" {WAYLAND_FLAGS}")
    } else {
        String::new()
    };
    format!(
        "[Desktop Entry]\n\
Version=1.0\n\
Type=Application\n\
Name={pretty}\n\
Comment={comment}\n\
GenericName=Text Editor\n\
Exec={bin}{flags} {exec_arg}\n\
Icon={icon}\n\
Terminal=false\n\
Categories=Development;IDE;TextEditor;\n\
MimeType={mime}\n\
StartupNotify=true\n\
StartupWMClass={wm_class}\n\
Actions=new-empty-window;check-updates;open-updater;\n\
Keywords=vscode;\n\
\n\
[Desktop Action new-empty-window]\n\
Name=New Empty Window\n\
Exec={bin}{flags} --new-window %F\n\
Icon={icon}\n\
\n\
[Desktop Action check-updates]\n\
Name=Check for Updates\n\
Exec={cli} launch-update --mode {key}\n\
Icon={icon}\n\
\n\
[Desktop Action open-updater]\n\
Name=Open Antigravity Updater\n\
Exec={cli} gui\n\
Icon=antigravity-update\n",
        pretty = spec.pretty_name,
        comment = spec.comment,
        bin = bin_path.display(),
        flags = flags,
        exec_arg = spec.exec_arg,
        icon = spec.icon_name,
        mime = spec.mime_type,
        wm_class = spec.wm_class,
        cli = cli_path.display(),
        key = spec.key.as_str(),
    )
}

pub fn install_self_desktop_entry(paths: &Paths) -> Result<()> {
    let exec_path = preferred_cli_exec(paths);
    let icon_path = paths.updater_icon_path();
    let desktop_path = paths.updater_desktop_path();
    let desktop = format!(
        "[Desktop Entry]\n\
Version=1.0\n\
Type=Application\n\
Name=Antigravity Updater\n\
Comment=Install, update, and manage Antigravity 2.0 and IDE\n\
Exec={} gui\n\
Icon=antigravity-update\n\
Terminal=false\n\
Categories=System;Utility;Development;\n\
StartupNotify=true\n\
StartupWMClass=antigravity-update\n",
        exec_path.display(),
    );

    let icon_changed = fs::read(&icon_path).ok().as_deref() != Some(EMBEDDED_APP_ICON);
    let desktop_changed = fs::read_to_string(&desktop_path).ok().as_deref() != Some(&desktop);
    if icon_changed {
        atomic_write_bytes(&icon_path, EMBEDDED_APP_ICON, 0o644)?;
    }
    if desktop_changed {
        atomic_write_bytes(&desktop_path, desktop.as_bytes(), 0o644)?;
    }
    if icon_changed || desktop_changed {
        refresh_desktop_caches(paths);
    }
    Ok(())
}

pub fn refresh_desktop_caches(paths: &Paths) {
    if which("update-desktop-database").is_some() {
        let _ = Command::new("update-desktop-database")
            .arg(paths.applications_dir())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let hicolor_root = paths.xdg_data_home.join("icons").join("hicolor");
    if which("gtk-update-icon-cache").is_some() && hicolor_root.is_dir() {
        let _ = Command::new("gtk-update-icon-cache")
            .args(["-f", "-t"])
            .arg(&hicolor_root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    // Refresh KDE Plasma application menu cache when running on Fedora KDE.
    for sycoca in ["kbuildsycoca6", "kbuildsycoca5"] {
        if which(sycoca).is_some() {
            let _ = Command::new(sycoca)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            break;
        }
    }
}

fn find_legacy_user_bin_links(key: VariantKey, paths: &Paths) -> Vec<PathBuf> {
    let mut managed_roots = vec![paths.variant_root(key)];
    managed_roots.extend(paths.legacy_user_dirs(key));
    let resolved_roots: Vec<PathBuf> = managed_roots
        .iter()
        .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();

    let mut found = Vec::new();
    for name in key.spec().legacy_binary_names {
        let link_path = paths.bin_dir.join(name);
        if link_path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
            && let Ok(target) = fs::read_link(&link_path)
        {
            let joined = link_path
                .parent()
                .map(|p| p.join(&target))
                .unwrap_or(target);
            let resolved = fs::canonicalize(&joined).unwrap_or(joined);
            if resolved_roots
                .iter()
                .any(|root| resolved != *root && resolved.starts_with(root))
            {
                found.push(link_path);
            }
        }
    }
    found
}

fn prune_old_versions(versions_dir: &Path, keep_name: &str) {
    let Ok(entries) = fs::read_dir(versions_dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy() == keep_name {
            continue;
        }
        let _ = remove_any_path(&entry.path());
    }
}

pub struct InstallBundleOutcome {
    pub repositioned_legacy_desktop: bool,
    pub migrated_bin_links: Vec<PathBuf>,
    pub removed_legacy_dirs: Vec<PathBuf>,
    pub removed_external_logs: Vec<String>,
    pub deferred_external_cleanup: Option<PathBuf>,
    pub not_in_path: bool,
}

pub fn install_bundle_from_file(
    key: VariantKey,
    version: &str,
    archive_path: &Path,
    staging_run: &Path,
    paths: &Paths,
    config: &AppConfig,
    defer_if_running: bool,
) -> Result<Option<InstallBundleOutcome>> {
    let spec = key.spec();
    let extract_dir = staging_run.join("extract");
    let extracted_dir = if archive_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
    {
        extract_zip(archive_path, &extract_dir)?
    } else {
        extract_tar_gz(archive_path, &extract_dir)?
    };

    // Delete archive immediately after extraction to reclaim ~150-200 MB staging disk space early.
    let _ = fs::remove_file(archive_path);

    let binary_path = resolve_archive_binary(&spec, &extracted_dir)?;
    let perms = fs::metadata(&binary_path)?.permissions();
    fs::set_permissions(&binary_path, PermissionsExt::from_mode(perms.mode() | 0o111))?;
    fs::write(extracted_dir.join("version.txt"), format!("{version}\n"))?;

    let icon_bytes = extract_icon_bytes(key, &extracted_dir)?;

    if defer_if_running && !find_running_pids(key, paths).is_empty() {
        return Ok(None);
    }

    let versions_dir = paths.versions_dir(key);
    fs::create_dir_all(&versions_dir)?;
    let target_dir = versions_dir.join(version);
    let mut backup_dir: Option<PathBuf> = None;

    if target_dir.exists() {
        let bak = versions_dir.join(format!(".{version}.bak-{}", std::process::id()));
        fs::rename(&target_dir, &bak)?;
        backup_dir = Some(bak);
    }

    let swap_res: Result<()> = (|| {
        fs::rename(&extracted_dir, &target_dir)?;
        atomic_symlink(&Path::new("versions").join(version), &paths.current_link(key))?;
        let bin_name = binary_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(spec.binary_name);
        atomic_symlink(&paths.current_link(key).join(bin_name), &paths.bin_link(key))?;
        Ok(())
    })();

    if let Err(err) = swap_res {
        if let Some(bak) = backup_dir
            && bak.exists()
            && !target_dir.exists()
        {
            let _ = fs::rename(&bak, &target_dir);
        }
        return Err(err);
    }

    atomic_write_bytes(&paths.icon_path(key), &icon_bytes, 0o644)?;
    let repositioned = preserve_legacy_desktop(key, paths)?;
    let cli_exec = preferred_cli_exec(paths);
    let content = render_desktop_entry(
        &spec,
        &paths.bin_link(key),
        &cli_exec,
        config.wayland_gpu_flags,
    );
    atomic_write_bytes(&paths.desktop_path(key), content.as_bytes(), 0o644)?;
    for stale in find_legacy_user_desktops_to_remove(key, paths) {
        let _ = fs::remove_file(stale);
    }
    let mut removed_external_logs = Vec::new();
    let mut deferred_external_cleanup = None;
    for ext_dir in extra_discovered_dirs(key, paths) {
        if ext_dir.starts_with(paths.variant_root(key)) {
            continue;
        }
        let _ = remove_stale_external_desktops(key, &ext_dir, paths);
        if is_user_owned_dir(&ext_dir, paths) {
            if find_running_pids_in_roots(&[ext_dir.clone()], paths).is_empty() {
                match remove_external_install(key, &ext_dir, paths) {
                    Ok(mut logs) => removed_external_logs.append(&mut logs),
                    Err(e) => removed_external_logs.push(format!("Note: {e}")),
                }
            } else {
                deferred_external_cleanup = Some(ext_dir);
            }
        }
    }
    let _ = install_self_desktop_entry(paths);
    refresh_desktop_caches(paths);

    let migrated_bin_links = find_legacy_user_bin_links(key, paths);
    for old_link in &migrated_bin_links {
        let _ = fs::remove_file(old_link);
    }
    prune_old_versions(&versions_dir, version);

    let mut removed_legacy_dirs = Vec::new();
    for legacy_dir in paths.legacy_user_dirs(key) {
        if remove_any_path(&legacy_dir).unwrap_or(false) {
            removed_legacy_dirs.push(legacy_dir);
        }
    }

    let path_env = env::var("PATH").unwrap_or_default();
    let bin_str = paths.bin_dir.to_string_lossy();
    let not_in_path = !path_env
        .split(':')
        .any(|p| p.trim_end_matches('/') == bin_str.as_ref());

    Ok(Some(InstallBundleOutcome {
        repositioned_legacy_desktop: repositioned,
        migrated_bin_links,
        removed_legacy_dirs,
        removed_external_logs,
        deferred_external_cleanup,
        not_in_path,
    }))
}

pub fn uninstall_variant_platform(
    targets: &[VariantKey],
    paths: &Paths,
    user_only: bool,
    remove_self: bool,
    dry_run: bool,
    logs: &mut Vec<String>,
) -> Result<bool> {
    let any_remaining = has_any_installed_variant(paths, targets);
    let mut removed_any = false;

    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !candidates.contains(&p) {
            candidates.push(p);
        }
    };

    for &key in targets {
        let spec = key.spec();
        push_unique(paths.variant_root(key));
        for d in paths.legacy_user_dirs(key) {
            push_unique(d);
        }
        push_unique(paths.bin_link(key));
        for l in find_legacy_user_bin_links(key, paths) {
            push_unique(l);
        }
        push_unique(paths.icon_path(key));
        let desktop = paths.desktop_path(key);
        if !file_contains_legacy_marker(&desktop) {
            push_unique(desktop);
        }
        push_unique(
            paths
                .applications_dir()
                .join(format!("{}-2.desktop", spec.short_name)),
        );
        for d in find_legacy_user_desktops_to_remove(key, paths) {
            push_unique(d);
        }
        if spec.icon_name != "antigravity" {
            push_unique(paths.pixmaps_dir().join(format!("{}.png", spec.icon_name)));
        }
    }

    if !any_remaining {
        push_unique(paths.pixmaps_dir().join("antigravity.png"));
    }

    for p in candidates {
        if !path_exists_or_symlink(&p) {
            continue;
        }
        removed_any = true;
        if dry_run {
            logs.push(format!("[dry-run] Would remove {}.", p.display()));
        } else if remove_any_path(&p)? {
            logs.push(format!("Removed {}.", p.display()));
        }
    }

    if !dry_run {
        let _ = fs::remove_dir(paths.pixmaps_dir());
        let _ = fs::remove_dir(paths.app_data_root());
        if removed_any {
            refresh_desktop_caches(paths);
        }
    }

    if !user_only {
        let legacy = detect_legacy_issues(targets, paths);
        for path in legacy.system_paths {
            logs.push(format!("Legacy system path present: {}", path.display()));
        }
        for cmd in legacy.cleanup_commands {
            logs.push(format!("Manual sudo cleanup: {cmd}"));
        }
    }

    if !any_remaining {
        if uninstall_timer(paths, false, dry_run, logs)? {
            removed_any = true;
        }
        if !dry_run {
            let _ = fs::remove_file(paths.updater_desktop_path());
            let _ = fs::remove_file(paths.updater_icon_path());
        }
    }

    if remove_self && path_exists_or_symlink(&paths.cli_bin_path()) {
        removed_any = true;
        if dry_run {
            logs.push(format!(
                "[dry-run] Would remove {}.",
                paths.cli_bin_path().display()
            ));
        } else {
            remove_any_path(&paths.cli_bin_path())?;
            logs.push(format!("Removed {}.", paths.cli_bin_path().display()));
        }
    }

    Ok(removed_any)
}

fn binary_matches_variant(file_name: &str, key: VariantKey) -> bool {
    match key {
        VariantKey::Ide => matches!(file_name, "antigravity-ide" | "antigravity2-ide"),
        VariantKey::App => matches!(file_name, "antigravity" | "antigravity-app" | "antigravity2"),
    }
}

pub fn extra_discovered_dirs(key: VariantKey, paths: &Paths) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |dir: PathBuf| {
        if dir.is_dir() && !dirs.contains(&dir) && read_version_from_bundle(key, &dir).is_some() {
            dirs.push(dir);
        }
    };

    // 1. Discover from .desktop Exec= entries (user and system).
    for desktop_dir in [paths.applications_dir(), paths.system_applications_dir.clone()] {
        let Ok(entries) = fs::read_dir(&desktop_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            for line in text.lines() {
                if let Some(exec_val) = line.strip_prefix("Exec=")
                    && let Some(bundle_dir) = extract_bundle_dir_from_exec(exec_val, key)
                {
                    push_unique(bundle_dir);
                }
            }
        }
    }

    // 2. Discover from executables on PATH.
    let bin_names: &[&str] = match key {
        VariantKey::Ide => &["antigravity-ide", "antigravity2-ide"],
        VariantKey::App => &["antigravity-app", "antigravity", "antigravity2"],
    };
    for name in bin_names {
        if let Some(found) = which(name) {
            let resolved = fs::canonicalize(&found).unwrap_or(found);
            if let Some(parent) = resolved.parent() {
                push_unique(parent.to_path_buf());
            }
        }
    }

    // 3. Discover from currently running processes in /proc.
    if paths.proc_root.is_dir()
        && let Ok(entries) = fs::read_dir(&paths.proc_root)
    {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name.to_str().is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit())) {
                continue;
            }
            if let Ok(exe_path) = fs::read_link(entry.path().join("exe")) {
                let exe_str = exe_path.to_string_lossy();
                let cleaned = Path::new(exe_str.strip_suffix(" (deleted)").unwrap_or(&exe_str));
                if let Some(fname) = cleaned.file_name().and_then(|s| s.to_str())
                    && binary_matches_variant(fname, key)
                    && let Some(parent) = cleaned.parent()
                {
                    push_unique(parent.to_path_buf());
                }
            }
        }
    }

    // 4. Shallow scan of generic application container folders (no hardcoded app folder names).
    for container in paths.app_container_dirs() {
        let Ok(entries) = fs::read_dir(&container) else {
            continue;
        };
        for entry in entries.flatten() {
            let candidate = entry.path();
            if candidate.is_dir() {
                push_unique(candidate);
            }
        }
    }

    dirs
}

fn extract_bundle_dir_from_exec(exec_val: &str, key: VariantKey) -> Option<PathBuf> {
    let trimmed = exec_val.trim();
    let candidate = if let Some(rest) = trimmed.strip_prefix('\'') {
        rest.split('\'').next()?
    } else if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split('"').next()?
    } else {
        trimmed.split_whitespace().next()?
    };
    let bin_path = Path::new(candidate);
    let file_name = bin_path.file_name()?.to_str()?;
    if !binary_matches_variant(file_name, key) || !bin_path.is_file() {
        return None;
    }
    let resolved = fs::canonicalize(bin_path).unwrap_or_else(|_| bin_path.to_path_buf());
    resolved.parent().map(Path::to_path_buf)
}

pub fn launch_variant(key: VariantKey, paths: &Paths, config: &AppConfig) -> Result<()> {
    let mut bin = paths.bin_link(key);
    if !path_exists_or_symlink(&bin)
        && let Some((_, install_dir)) = get_installed_version(key, paths)
        && let Ok(found) = resolve_archive_binary(&key.spec(), &install_dir)
    {
        bin = found;
    }
    if !path_exists_or_symlink(&bin) {
        return Err(UpdaterError::new(format!(
            "{} is not installed at {}",
            key.spec().pretty_name,
            bin.display()
        )));
    }
    let mut cmd = Command::new(&bin);
    if config.wayland_gpu_flags {
        for flag in WAYLAND_FLAGS.split_whitespace() {
            cmd.arg(flag);
        }
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

pub fn is_fedora_atomic(paths: &Paths) -> bool {
    paths.ostree_booted_path.exists()
}

pub fn detect_legacy_issues(targets: &[VariantKey], paths: &Paths) -> LegacyReport {
    let mut rpm_warnings = Vec::new();
    let mut system_paths = Vec::new();

    for &key in targets {
        let rpm_name = key.spec().rpm_name;
        if let Ok(out) = Command::new("rpm").args(["-q", rpm_name]).output()
            && out.status.success()
        {
            let rm_cmd = if is_fedora_atomic(paths) {
                format!("rpm-ostree uninstall {rpm_name}")
            } else {
                format!("sudo dnf remove {rpm_name}")
            };
            rpm_warnings.push(format!(
                "Legacy RPM '{rpm_name}' is installed. Remove with: {rm_cmd}"
            ));
        }

        for opt in paths.legacy_opt_dirs(key) {
            if path_exists_or_symlink(&opt) && !system_paths.contains(&opt) {
                system_paths.push(opt);
            }
        }
        let spec = key.spec();
        for b in std::iter::once(&spec.binary_name).chain(spec.legacy_binary_names.iter()) {
            let p = paths.system_bin_dir.join(b);
            if path_exists_or_symlink(&p) && !system_paths.contains(&p) {
                system_paths.push(p);
            }
        }
        for s in std::iter::once(&spec.short_name).chain(spec.legacy_short_names.iter()) {
            let sys_d = paths.system_applications_dir.join(format!("{s}.desktop"));
            if path_exists_or_symlink(&sys_d)
                && !file_contains_legacy_marker(&sys_d)
                && !system_paths.contains(&sys_d)
            {
                system_paths.push(sys_d);
            }
            let sys_d2 = paths.system_applications_dir.join(format!("{s}-2.desktop"));
            if path_exists_or_symlink(&sys_d2) && !system_paths.contains(&sys_d2) {
                system_paths.push(sys_d2);
            }
        }
    }

    let mut cleanup_commands = Vec::new();
    if !system_paths.is_empty() {
        let joined: Vec<String> = system_paths
            .iter()
            .map(|p| format!("'{}'", p.display()))
            .collect();
        cleanup_commands.push(format!("sudo rm -rf -- {}", joined.join(" ")));
    }

    LegacyReport {
        rpm_warnings,
        system_paths,
        cleanup_commands,
    }
}

pub fn install_timer(paths: &Paths, logs: &mut Vec<String>) -> Result<bool> {
    let service = format!(
        "[Unit]\n\
Description=Check for Antigravity updates\n\
\n\
[Service]\n\
Type=oneshot\n\
ExecStart={cli} background-check\n",
        cli = paths.cli_bin_path().display()
    );
    let timer = "[Unit]\n\
Description=Periodic Antigravity update check\n\
\n\
[Timer]\n\
OnBootSec=10m\n\
OnUnitActiveSec=6h\n\
RandomizedDelaySec=15m\n\
Persistent=true\n\
\n\
[Install]\n\
WantedBy=timers.target\n";

    atomic_write_bytes(&paths.service_unit_path(), service.as_bytes(), 0o644)?;
    atomic_write_bytes(&paths.timer_unit_path(), timer.as_bytes(), 0o644)?;

    for args in [
        &["--user", "daemon-reload"][..],
        &["--user", "enable", "--now", "antigravity-update.timer"][..],
    ] {
        match Command::new("systemctl").args(args).output() {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                logs.push(format!(
                    "Warning: 'systemctl {}' failed ({err}); timer units were written.",
                    args.join(" ")
                ));
                return Ok(false);
            }
            Err(_) => {
                logs.push("Warning: 'systemctl' not found; wrote timer units only.".to_string());
                return Ok(false);
            }
        }
    }

    logs.push("Installed and enabled systemd user timer (antigravity-update.timer).".to_string());
    Ok(true)
}

pub fn uninstall_timer(
    paths: &Paths,
    force: bool,
    dry_run: bool,
    logs: &mut Vec<String>,
) -> Result<bool> {
    let has_units = path_exists_or_symlink(&paths.service_unit_path())
        || path_exists_or_symlink(&paths.timer_unit_path());
    if !has_units && !force {
        return Ok(false);
    }
    if dry_run {
        logs.push("[dry-run] Would disable and remove systemd user timer.".to_string());
        return Ok(true);
    }
    let _ = Command::new("systemctl")
        .args(["--user", "disable", "--now", "antigravity-update.timer"])
        .output();
    let _ = fs::remove_file(paths.timer_unit_path());
    let _ = fs::remove_file(paths.service_unit_path());
    let _ = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .output();
    logs.push("Disabled and removed systemd user timer.".to_string());
    Ok(true)
}

pub fn timer_status(paths: &Paths) -> Vec<String> {
    let unit_state = if paths.timer_units_installed() {
        "installed"
    } else {
        "not installed"
    };
    let mut lines = vec![format!(
        "Unit files: {unit_state} ({})",
        paths.systemd_user_dir().display()
    )];
    let enabled = Command::new("systemctl")
        .args(["--user", "is-enabled", "antigravity-update.timer"])
        .output();
    let Ok(en_out) = enabled else {
        lines.push("systemctl: unavailable".to_string());
        return lines;
    };
    let active = Command::new("systemctl")
        .args(["--user", "is-active", "antigravity-update.timer"])
        .output();
    let en_txt = String::from_utf8_lossy(&en_out.stdout).trim().to_string();
    let en_err = String::from_utf8_lossy(&en_out.stderr).trim().to_string();
    let en = if !en_txt.is_empty() { en_txt } else { en_err };
    let ac = match active {
        Ok(a) => {
            let t = String::from_utf8_lossy(&a.stdout).trim().to_string();
            if !t.is_empty() {
                t
            } else {
                String::from_utf8_lossy(&a.stderr).trim().to_string()
            }
        }
        Err(_) => "unknown".to_string(),
    };
    lines.push(format!("Enabled: {en}"));
    lines.push(format!("Active: {ac}"));
    lines
}

pub fn is_online(paths: &Paths) -> bool {
    if !paths.nm_online_path.is_file() {
        return true;
    }
    Command::new(&paths.nm_online_path)
        .args(["-q", "-t", "5"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(true)
}

pub fn which(bin: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file()
            && fs::metadata(&candidate)
                .map(|m| m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        {
            return Some(candidate);
        }
    }
    None
}

pub fn launch_update_in_terminal(mode: &str, paths: &Paths) -> Result<()> {
    let cli = paths.cli_bin_path();
    let shell_script = format!(
        "'{}' update --mode '{mode}'; status=$?; echo; read -r -p 'Press Enter to close...'; exit $status",
        cli.display()
    );

    let mut term_cmd: Option<Vec<String>> = None;
    for (term, extra) in TERMINAL_FALLBACKS {
        if let Some(resolved) = which(term) {
            let mut cmd = vec![resolved.to_string_lossy().to_string()];
            cmd.extend(extra.iter().map(|s| (*s).to_string()));
            cmd.push("bash".to_string());
            cmd.push("-c".to_string());
            cmd.push(shell_script.clone());
            term_cmd = Some(cmd);
            break;
        }
    }

    let Some(cmd) = term_cmd else {
        return Err(UpdaterError::new("No supported terminal emulator found in PATH"));
    };

    if which("systemd-run").is_some()
        && let Ok(st) = Command::new("systemd-run")
            .args(["--user", "--collect", "--"])
            .args(&cmd)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        && st.success()
    {
        return Ok(());
    }

    Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

pub fn dispatch_update_notification(
    updates: &[(VariantKey, String)],
    paths: &Paths,
) -> bool {
    if updates.is_empty() || which("notify-send").is_none() {
        return false;
    }

    let (summary, body, fallback, icon, mode) = if updates.len() == 1 {
        let (key, ver) = &updates[0];
        let spec = key.spec();
        (
            format!("{} {} available", spec.pretty_name, ver),
            format!(
                "Click 'Update Now' to update {} to {}.",
                spec.pretty_name, ver
            ),
            format!(
                "Run 'antigravity-update update --mode {}' to update.",
                key.as_str()
            ),
            spec.icon_name.to_string(),
            key.as_str().to_string(),
        )
    } else {
        let parts: Vec<String> = updates
            .iter()
            .map(|(k, v)| format!("{} {}", k.spec().pretty_name, v))
            .collect();
        (
            "Antigravity updates available".to_string(),
            format!("Updates available: {}. Click 'Update Now'.", parts.join(", ")),
            format!(
                "Updates available: {}. Run 'antigravity-update update'.",
                parts.join(", ")
            ),
            VariantKey::App.spec().icon_name.to_string(),
            "all".to_string(),
        )
    };

    if which("systemd-run").is_some() {
        if which("systemctl").is_some() {
            let _ = Command::new("systemctl")
                .args(["--user", "stop", &format!("{NOTIFY_UNIT_NAME}.service")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        if let Ok(st) = Command::new("systemd-run")
            .args([
                "--user",
                &format!("--unit={NOTIFY_UNIT_NAME}"),
                "--collect",
                &format!("--property=RuntimeMaxSec={NOTIFY_TIMEOUT_SECONDS}"),
                "--",
            ])
            .arg(paths.cli_bin_path())
            .args([
                "notify-wait",
                "--mode",
                &mode,
                "--summary",
                &summary,
                "--body",
                &body,
                "--icon",
                &icon,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            && st.success()
        {
            return true;
        }
    }

    Command::new("notify-send")
        .args(["-a", "Antigravity Updater", "-i", &icon, &summary, &fallback])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn notify_wait(mode: &str, summary: &str, body: &str, icon: &str, paths: &Paths) -> Result<()> {
    let out = Command::new("notify-send")
        .args([
            "-a",
            "Antigravity Updater",
            "-i",
            icon,
            "-A",
            "update=Update Now",
            summary,
            body,
        ])
        .output();

    if let Ok(res) = out
        && res.status.success()
        && String::from_utf8_lossy(&res.stdout).trim() == "update"
    {
        let _ = launch_update_in_terminal(mode, paths);
    }
    Ok(())
}

pub fn self_replace_binary(staged_file: &Path, target_exe: &Path) -> Result<()> {
    let perms = fs::Permissions::from_mode(0o755);
    fs::set_permissions(staged_file, perms)?;
    fs::rename(staged_file, target_exe)?;
    Ok(())
}

pub fn platform_label() -> String {
    let kde = env::var("XDG_CURRENT_DESKTOP")
        .map(|d| d.contains("KDE"))
        .unwrap_or(false);
    let session = env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "linux".to_string());
    if kde {
        format!("Fedora KDE ({session}) · {}", env::consts::ARCH)
    } else {
        format!("Linux ({session}) · {}", env::consts::ARCH)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    fn make_test_paths(root: &Path) -> Paths {
        let mut map = BTreeMap::new();
        map.insert("HOME".into(), root.to_string_lossy().into());
        map.insert("XDG_DATA_HOME".into(), root.join("share").to_string_lossy().into());
        map.insert("XDG_STATE_HOME".into(), root.join("state").to_string_lossy().into());
        map.insert("XDG_CONFIG_HOME".into(), root.join("config").to_string_lossy().into());
        Paths::from_env_map(&map)
    }

    #[test]
    fn file_lock_blocks_second_acquire() {
        let dir = tempdir().unwrap();
        let lock_path = dir.path().join("update.lock");
        let _first = FileLock::acquire(&lock_path).unwrap();
        let second = FileLock::acquire(&lock_path);
        assert!(second.is_err());
        assert!(second.err().unwrap().is_lock());
    }

    #[test]
    fn install_and_uninstall_ide_bundle_roundtrip() {
        let dir = tempdir().unwrap();
        let paths = make_test_paths(dir.path());
        let tar_path = dir.path().join("ide.tar.gz");
        {
            let f = File::create(&tar_path).unwrap();
            let enc = GzEncoder::new(f, Compression::fast());
            let mut builder = tar::Builder::new(enc);

            for (rel, bytes) in [
                ("Antigravity IDE/antigravity-ide", b"#!/bin/sh\n".as_slice()),
                (
                    "Antigravity IDE/resources/app/resources/linux/code.png",
                    b"\x89PNG\r\n\x1a\nICON".as_slice(),
                ),
            ] {
                let mut hdr = tar::Header::new_gnu();
                hdr.set_size(bytes.len() as u64);
                hdr.set_mode(0o755);
                hdr.set_cksum();
                builder.append_data(&mut hdr, rel, bytes).unwrap();
            }
            builder.into_inner().unwrap().finish().unwrap();
        }

        let staging_run = dir.path().join("stage");
        fs::create_dir_all(&staging_run).unwrap();
        let cfg = AppConfig::default();

        let outcome = install_bundle_from_file(
            VariantKey::Ide,
            "2.10.0",
            &tar_path,
            &staging_run,
            &paths,
            &cfg,
            false,
        )
        .unwrap()
        .unwrap();
        assert!(!outcome.repositioned_legacy_desktop);
        assert!(paths.current_link(VariantKey::Ide).join("version.txt").is_file());
        assert!(paths.bin_link(VariantKey::Ide).is_symlink());
        assert!(paths.desktop_path(VariantKey::Ide).is_file());
        assert!(paths.updater_desktop_path().is_file());

        let desktop_txt = fs::read_to_string(paths.desktop_path(VariantKey::Ide)).unwrap();
        assert!(desktop_txt.contains("--ozone-platform-hint=wayland"));

        let mut logs = Vec::new();
        let removed = uninstall_variant_platform(
            &[VariantKey::Ide],
            &paths,
            true,
            false,
            false,
            &mut logs,
        )
        .unwrap();
        assert!(removed);
        assert!(!paths.variant_root(VariantKey::Ide).exists());
        assert!(!paths.desktop_path(VariantKey::Ide).exists());
    }

    #[test]
    fn migrates_kde_favorites_and_desktop_shortcut_from_external_install() {
        let dir = tempdir().unwrap();
        let paths = make_test_paths(dir.path());
        let ext_dir = dir.path().join("Applications").join("OldIDE");
        fs::create_dir_all(&ext_dir).unwrap();
        let ext_bin = ext_dir.join("antigravity-ide");
        fs::write(&ext_bin, b"#!/bin/sh\n").unwrap();

        fs::create_dir_all(paths.applications_dir()).unwrap();
        let old_desktop = paths.applications_dir().join("antigravity.desktop");
        fs::write(
            &old_desktop,
            format!("[Desktop Entry]\nExec='{}' --no-sandbox\n", ext_bin.display()),
        )
        .unwrap();

        let desktop_dir = dir.path().join("Desktop");
        fs::create_dir_all(&desktop_dir).unwrap();
        let desktop_shortcut = desktop_dir.join("Antigravity.desktop");
        fs::write(
            &desktop_shortcut,
            format!("[Desktop Entry]\nExec='{}' %F\n", ext_bin.display()),
        )
        .unwrap();

        fs::create_dir_all(&paths.xdg_config_home).unwrap();
        let stats_rc = paths.xdg_config_home.join("kactivitymanagerd-statsrc");
        fs::write(
            &stats_rc,
            "ordering=applications:konsole.desktop,applications:antigravity.desktop\n",
        )
        .unwrap();
        let applets_rc = paths
            .xdg_config_home
            .join("plasma-org.kde.plasma.desktop-appletsrc");
        fs::write(
            &applets_rc,
            "launchers=applications:antigravity.desktop,applications:dolphin.desktop\n",
        )
        .unwrap();

        let removed = remove_stale_external_desktops(VariantKey::Ide, &ext_dir, &paths);
        assert_eq!(removed, vec![old_desktop.clone()]);
        assert!(!old_desktop.exists());

        let stats_after = fs::read_to_string(&stats_rc).unwrap();
        assert!(stats_after.contains("applications:antigravity-ide.desktop"));
        assert!(!stats_after.contains("applications:antigravity.desktop"));

        let applets_after = fs::read_to_string(&applets_rc).unwrap();
        assert!(applets_after.contains("applications:antigravity-ide.desktop"));
        assert!(!applets_after.contains("applications:antigravity.desktop"));

        let shortcut_after = fs::read_to_string(&desktop_shortcut).unwrap();
        assert!(shortcut_after.contains(&paths.bin_link(VariantKey::Ide).display().to_string()));
    }
}
