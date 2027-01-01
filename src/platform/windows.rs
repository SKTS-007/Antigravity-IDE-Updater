use std::env;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use windows_sys::Win32::Foundation::{GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, LockFile, UnlockFile};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};

use crate::archive::extract_zip;
use crate::asar::extract_hub_icon_from_asar;
use crate::error::{Result, UpdaterError};
use crate::models::{AppConfig, MIN_FREE_BYTES, PNG_MAGIC, VariantKey};
use crate::paths::Paths;
use crate::platform::{
    LegacyReport, atomic_write_bytes, get_installed_version, has_any_installed_variant,
    path_exists_or_symlink, read_version_from_bundle, remove_any_path,
};

pub const EMBEDDED_APP_ICON: &[u8] = include_bytes!("../../antigravity.png");
const TASK_NAME: &str = "AntigravityUpdateCheck";

fn to_wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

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
            .open(lock_path)?;

        let ok = unsafe { LockFile(file.as_raw_handle() as HANDLE, 0, 0, 1, 0) };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            if code == 33 {
                return Err(UpdaterError::lock(format!(
                    "Another antigravity-update process holds {}",
                    lock_path.display()
                )));
            }
            return Err(UpdaterError::new(format!(
                "Failed to acquire lock {} (Win32 error {code})",
                lock_path.display()
            )));
        }
        Ok(Self { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        unsafe {
            UnlockFile(self.file.as_raw_handle() as HANDLE, 0, 0, 1, 0);
        }
    }
}

pub fn is_graphical_session() -> bool {
    true
}

pub fn cleanup_pending_self_update() {
    if let Ok(exe) = env::current_exe() {
        let old = PathBuf::from(format!("{}.old", exe.display()));
        let _ = fs::remove_file(old);
    }
}

pub fn attach_parent_console() {
    if env::args_os().len() > 1 {
        unsafe {
            let _ = windows_sys::Win32::System::Console::AttachConsole(
                windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
    }
}

pub fn free_disk_space_bytes(target_dir: &Path) -> Option<u64> {
    let mut check_path = target_dir.to_path_buf();
    while !check_path.exists() {
        let parent = check_path.parent()?;
        if parent == check_path {
            break;
        }
        check_path = parent.to_path_buf();
    }

    let wide = to_wide(check_path.as_os_str());
    let mut avail: u64 = 0;
    let mut total: u64 = 0;
    let mut free: u64 = 0;
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
    if ok == 0 {
        return None;
    }
    Some(avail)
}

pub fn check_disk_space(target_dir: &Path) -> Result<()> {
    let avail = free_disk_space_bytes(target_dir).ok_or_else(|| {
        UpdaterError::new(format!(
            "Failed to inspect disk space at {}",
            target_dir.display()
        ))
    })?;
    if avail < MIN_FREE_BYTES {
        return Err(UpdaterError::new(format!(
            "Insufficient disk space at {}: {} MB free, {} MB required",
            target_dir.display(),
            avail / (1024 * 1024),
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
    Command::new("explorer")
        .arg(&target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

pub fn install_self_desktop_entry(_paths: &Paths) -> Result<()> {
    Ok(())
}

pub fn extra_discovered_dirs(key: VariantKey, paths: &Paths) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |dir: PathBuf| {
        if dir.is_dir() && !dirs.contains(&dir) && read_version_from_bundle(key, &dir).is_some() {
            dirs.push(dir);
        }
    };

    // 1. Discover from running Windows processes matching the variant executable name.
    let target_exe = key.spec().binary_name;
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap != INVALID_HANDLE_VALUE {
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut has_next = unsafe { Process32FirstW(snap, &mut entry) };
        while has_next != 0 {
            let pid = entry.th32ProcessID;
            if pid > 0 {
                let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
                if !handle.is_null() {
                    let mut buf = [0u16; 1024];
                    let mut len = buf.len() as u32;
                    let ok = unsafe {
                        QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len)
                    };
                    unsafe { windows_sys::Win32::Foundation::CloseHandle(handle) };
                    if ok != 0 {
                        let p = PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
                        if p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.eq_ignore_ascii_case(target_exe))
                            && let Some(parent) = p.parent()
                        {
                            push_unique(parent.to_path_buf());
                        }
                    }
                }
            }
            has_next = unsafe { Process32NextW(snap, &mut entry) };
        }
        unsafe { windows_sys::Win32::Foundation::CloseHandle(snap) };
    }

    // 2. Discover from executables on PATH.
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            if dir.join(target_exe).is_file() {
                push_unique(dir);
            }
        }
    }

    // 3. Shallow scan of generic application container folders (no hardcoded app folder names).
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

pub fn find_running_pids_in_roots(roots_input: &[PathBuf], _paths: &Paths) -> Vec<u32> {
    let roots_lower: Vec<String> = roots_input
        .iter()
        .map(|p| p.to_string_lossy().to_ascii_lowercase())
        .collect();
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE {
        return Vec::new();
    }

    let mut pids = Vec::new();
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

    let mut has_next = unsafe { Process32FirstW(snap, &mut entry) };
    while has_next != 0 {
        let pid = entry.th32ProcessID;
        if pid > 0 {
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if !handle.is_null() {
                let mut buf = [0u16; 1024];
                let mut len = buf.len() as u32;
                let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
                unsafe { windows_sys::Win32::Foundation::CloseHandle(handle) };
                if ok != 0 {
                    let path_str = String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase();
                    if roots_lower.iter().any(|r| path_str.starts_with(r)) {
                        pids.push(pid);
                    }
                }
            }
        }
        has_next = unsafe { Process32NextW(snap, &mut entry) };
    }

    unsafe { windows_sys::Win32::Foundation::CloseHandle(snap) };
    pids.sort_unstable();
    pids
}

pub fn find_running_pids(key: VariantKey, paths: &Paths) -> Vec<u32> {
    let mut roots = vec![paths.variant_root(key)];
    if let Some((_, detected_dir)) = get_installed_version(key, paths) {
        roots.push(detected_dir);
    }
    find_running_pids_in_roots(&roots, paths)
}

pub fn is_user_owned_dir(dir: &Path, paths: &Paths) -> bool {
    dir.starts_with(&paths.xdg_data_home)
}

pub fn terminate_pids_and_wait(roots: &[PathBuf], paths: &Paths) -> Result<()> {
    let initial = find_running_pids_in_roots(roots, paths);
    if initial.is_empty() {
        return Ok(());
    }
    for &pid in &initial {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    for _ in 0..25 {
        std::thread::sleep(std::time::Duration::from_millis(150));
        if find_running_pids_in_roots(roots, paths).is_empty() {
            return Ok(());
        }
    }
    let remaining = find_running_pids_in_roots(roots, paths);
    for &pid in &remaining {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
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

fn retarget_external_shortcuts(key: VariantKey, ext_dir: &Path, paths: &Paths) {
    let Some(new_exe) = find_installed_exe(&paths.current_link(key), key.spec().binary_name) else {
        return;
    };
    let desktop_dir = paths.home.join("Desktop");
    let roots = [paths.start_menu_dir.as_path(), desktop_dir.as_path()];
    let ext_prefix = ext_dir.to_string_lossy().replace('\'', "''");
    let new_target = new_exe.to_string_lossy().replace('\'', "''");
    let search_roots = roots
        .iter()
        .filter(|d| d.is_dir())
        .map(|d| format!("'{}'", d.to_string_lossy().replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(",");
    if search_roots.is_empty() {
        return;
    }
    let ps = format!(
        "$w=New-Object -COM WScript.Shell; \
         foreach($r in @({search_roots})){{ \
           Get-ChildItem -Path $r -Filter *.lnk -Recurse -ErrorAction SilentlyContinue | ForEach-Object {{ \
             $s=$w.CreateShortcut($_.FullName); \
             if($s.TargetPath -like '{ext_prefix}*'){{ $s.TargetPath='{new_target}'; $s.Save() }} \
           }} \
         }}"
    );
    let _ = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &ps])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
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
    retarget_external_shortcuts(key, ext_dir, paths);
    let mut logs = Vec::new();
    if remove_any_path(ext_dir)? {
        logs.push(format!("Removed old external install {}.", ext_dir.display()));
    }
    Ok(logs)
}

fn update_junction(link_path: &Path, target: &Path) -> Result<()> {
    if path_exists_or_symlink(link_path) {
        let _ = fs::remove_dir(link_path);
        if path_exists_or_symlink(link_path) {
            fs::remove_dir_all(link_path)?;
        }
    }
    if let Some(parent) = link_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let st = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link_path)
        .arg(target)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()?;
    if !st.status.success() {
        let err = String::from_utf8_lossy(&st.stderr).trim().to_string();
        return Err(UpdaterError::new(format!(
            "Failed creating junction {}: {err}",
            link_path.display()
        )));
    }
    Ok(())
}

fn create_shortcut(lnk_path: &Path, target_exe: &Path, args: &str, desc: &str) -> Result<()> {
    if let Some(parent) = lnk_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let ps = format!(
        "$s=(New-Object -COM WScript.Shell).CreateShortcut('{}');$s.TargetPath='{}';$s.Arguments='{}';$s.Description='{}';$s.Save()",
        lnk_path.display().to_string().replace('\'', "''"),
        target_exe.display().to_string().replace('\'', "''"),
        args.replace('\'', "''"),
        desc.replace('\'', "''"),
    );
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &ps])
        .output()?;
    if !out.status.success() {
        return Err(UpdaterError::new(format!(
            "Failed creating shortcut {}",
            lnk_path.display()
        )));
    }
    Ok(())
}

pub fn install_self_shortcut(paths: &Paths) -> Result<()> {
    let lnk = paths.start_menu_dir.join("Antigravity Updater.lnk");
    let _ = create_shortcut(
        &lnk,
        &paths.cli_bin_path(),
        "gui",
        "Install, update, and manage Antigravity 2.0 and IDE",
    );
    Ok(())
}

pub fn extract_icon_bytes(key: VariantKey, bundle_dir: &Path) -> Result<Vec<u8>> {
    match key {
        VariantKey::App => extract_hub_icon_from_asar(&bundle_dir.join("resources").join("app.asar")),
        VariantKey::Ide => {
            for rel in [
                "resources\\app\\resources\\win32\\code_150x150.png",
                "resources\\app\\resources\\linux\\code.png",
            ] {
                let p = bundle_dir.join(rel);
                if p.is_file() {
                    let data = fs::read(&p)?;
                    if data.starts_with(PNG_MAGIC) {
                        return Ok(data);
                    }
                }
            }
            Ok(EMBEDDED_APP_ICON.to_vec())
        }
    }
}

fn find_installed_exe(dir: &Path, spec_bin: &str) -> Option<PathBuf> {
    let direct = dir.join(spec_bin);
    if direct.is_file() {
        return Some(direct);
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
                && !p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.to_ascii_lowercase().starts_with("unins"))
            {
                return Some(p);
            }
        }
    }
    None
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
    _config: &AppConfig,
    defer_if_running: bool,
) -> Result<Option<InstallBundleOutcome>> {
    if defer_if_running && !find_running_pids(key, paths).is_empty() {
        return Ok(None);
    }

    let versions_dir = paths.versions_dir(key);
    fs::create_dir_all(&versions_dir)?;
    let target_dir = versions_dir.join(version);
    if target_dir.exists() {
        fs::remove_dir_all(&target_dir)?;
    }

    let is_zip = archive_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"));

    if is_zip {
        let extracted = extract_zip(archive_path, &staging_run.join("extract"))?;
        let _ = fs::remove_file(archive_path);
        fs::rename(&extracted, &target_dir)?;
    } else {
        fs::create_dir_all(&target_dir)?;
        let out = match key {
            VariantKey::App => {
                // NSIS silent install: /D= MUST be last argument with no inner quotes.
                Command::new(archive_path)
                    .arg("/S")
                    .arg(format!("/D={}", target_dir.display()))
                    .output()?
            }
            VariantKey::Ide => {
                // Inno Setup silent user-mode install.
                Command::new(archive_path)
                    .args([
                        "/VERYSILENT",
                        "/SUPPRESSMSGBOXES",
                        "/NORESTART",
                        "/SP-",
                        "/CURRENTUSER",
                        &format!("/DIR={}", target_dir.display()),
                    ])
                    .output()?
            }
        };
        let _ = fs::remove_file(archive_path);
        if !out.status.success() {
            return Err(UpdaterError::new(format!(
                "Installer exited with code {:?}: {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
    }

    fs::write(target_dir.join("version.txt"), format!("{version}\n"))?;
    update_junction(&paths.current_link(key), &target_dir)?;

    if let Ok(icon_bytes) = extract_icon_bytes(key, &target_dir) {
        let _ = atomic_write_bytes(&paths.icon_path(key), &icon_bytes, 0o644);
    }

    let spec = key.spec();
    if let Some(exe) = find_installed_exe(&paths.current_link(key), spec.binary_name) {
        let lnk = paths.start_menu_dir.join(format!("{}.lnk", spec.pretty_name));
        let _ = create_shortcut(&lnk, &exe, "", spec.comment);
    }
    let _ = install_self_shortcut(paths);
    prune_old_versions(&versions_dir, version);

    let mut removed_external_logs = Vec::new();
    let mut deferred_external_cleanup = None;
    for ext_dir in extra_discovered_dirs(key, paths) {
        if ext_dir.starts_with(paths.variant_root(key)) {
            continue;
        }
        retarget_external_shortcuts(key, &ext_dir, paths);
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

    let path_env = env::var("PATH").unwrap_or_default();
    let bin_lower = paths.bin_dir.to_string_lossy().to_ascii_lowercase();
    let not_in_path = !path_env
        .split(';')
        .any(|p| p.trim_end_matches('\\').to_ascii_lowercase() == bin_lower);

    Ok(Some(InstallBundleOutcome {
        repositioned_legacy_desktop: false,
        migrated_bin_links: Vec::new(),
        removed_legacy_dirs: Vec::new(),
        removed_external_logs,
        deferred_external_cleanup,
        not_in_path,
    }))
}

pub fn uninstall_variant_platform(
    targets: &[VariantKey],
    paths: &Paths,
    _user_only: bool,
    remove_self: bool,
    dry_run: bool,
    logs: &mut Vec<String>,
) -> Result<bool> {
    let any_remaining = has_any_installed_variant(paths, targets);
    let mut removed_any = false;

    for &key in targets {
        let root = paths.variant_root(key);
        let lnk = paths
            .start_menu_dir
            .join(format!("{}.lnk", key.spec().pretty_name));
        for p in [root.clone(), lnk] {
            if path_exists_or_symlink(&p) {
                removed_any = true;
                if dry_run {
                    logs.push(format!("[dry-run] Would remove {}.", p.display()));
                } else {
                    if p == root {
                        let unins = paths.current_link(key).join("unins000.exe");
                        if unins.is_file() {
                            let _ = Command::new(&unins)
                                .args(["/VERYSILENT", "/NORESTART"])
                                .status();
                        }
                    }
                    let _ = remove_any_path(&p);
                    logs.push(format!("Removed {}.", p.display()));
                }
            }
        }
    }

    if !any_remaining && uninstall_timer(paths, false, dry_run, logs)? {
        removed_any = true;
    }

    if remove_self && path_exists_or_symlink(&paths.cli_bin_path()) {
        removed_any = true;
        if dry_run {
            logs.push(format!(
                "[dry-run] Would remove {}.",
                paths.cli_bin_path().display()
            ));
        } else {
            let old = PathBuf::from(format!("{}.old", paths.cli_bin_path().display()));
            let _ = fs::rename(paths.cli_bin_path(), old);
            logs.push(format!(
                "Scheduled removal of {} on exit.",
                paths.cli_bin_path().display()
            ));
        }
    }

    Ok(removed_any)
}

pub fn launch_variant(key: VariantKey, paths: &Paths, _config: &AppConfig) -> Result<()> {
    let current = paths.current_link(key);
    let exe = find_installed_exe(&current, key.spec().binary_name).or_else(|| {
        get_installed_version(key, paths)
            .and_then(|(_, dir)| find_installed_exe(&dir, key.spec().binary_name))
    }).ok_or_else(|| {
        UpdaterError::new(format!(
            "{} is not installed in {}",
            key.spec().pretty_name,
            current.display()
        ))
    })?;
    Command::new(&exe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

pub fn detect_legacy_issues(_targets: &[VariantKey], _paths: &Paths) -> LegacyReport {
    LegacyReport {
        rpm_warnings: Vec::new(),
        system_paths: Vec::new(),
        cleanup_commands: Vec::new(),
    }
}

pub fn install_timer(paths: &Paths, logs: &mut Vec<String>) -> Result<bool> {
    let tr = format!("\"{}\" background-check", paths.cli_bin_path().display());
    let out = Command::new("schtasks")
        .args([
            "/Create",
            "/TN",
            TASK_NAME,
            "/TR",
            &tr,
            "/SC",
            "HOURLY",
            "/MO",
            "6",
            "/F",
        ])
        .output()?;
    if out.status.success() {
        logs.push(format!("Installed Windows Scheduled Task '{TASK_NAME}' (every 6 hours)."));
        Ok(true)
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        logs.push(format!("Warning: schtasks failed ({err})."));
        Ok(false)
    }
}

pub fn uninstall_timer(
    _paths: &Paths,
    _force: bool,
    dry_run: bool,
    logs: &mut Vec<String>,
) -> Result<bool> {
    if dry_run {
        logs.push(format!("[dry-run] Would delete Windows Scheduled Task '{TASK_NAME}'."));
        return Ok(true);
    }
    let out = Command::new("schtasks")
        .args(["/Delete", "/TN", TASK_NAME, "/F"])
        .output();
    if let Ok(res) = out
        && res.status.success()
    {
        logs.push(format!("Removed Windows Scheduled Task '{TASK_NAME}'."));
        return Ok(true);
    }
    Ok(false)
}

pub fn timer_status(_paths: &Paths) -> Vec<String> {
    match Command::new("schtasks")
        .args(["/Query", "/TN", TASK_NAME, "/FO", "LIST"])
        .output()
    {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .take(6)
            .map(ToString::to_string)
            .collect(),
        _ => vec![format!("Scheduled Task '{TASK_NAME}': not installed")],
    }
}

pub fn is_online(_paths: &Paths) -> bool {
    true
}

pub fn dispatch_update_notification(
    updates: &[(VariantKey, String)],
    _paths: &Paths,
) -> bool {
    if updates.is_empty() {
        return false;
    }
    let parts: Vec<String> = updates
        .iter()
        .map(|(k, v)| format!("{} {}", k.spec().pretty_name, v))
        .collect();
    let title = "Antigravity Updates Available";
    let body = format!("Updates ready: {}. Open Antigravity Updater to update.", parts.join(", "));
    let ps = format!(
        "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null;\
         $t=[Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02);\
         $n=$t.GetElementsByTagName('text');$n.Item(0).AppendChild($t.CreateTextNode('{}'))>$null;\
         $n.Item(1).AppendChild($t.CreateTextNode('{}'))>$null;\
         [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('Antigravity.Updater').Show([Windows.UI.Notifications.ToastNotification]::new($t))",
        title.replace('\'', "''"),
        body.replace('\'', "''"),
    );
    Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &ps])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn notify_wait(_mode: &str, _summary: &str, _body: &str, _icon: &str, _paths: &Paths) -> Result<()> {
    Ok(())
}

pub fn launch_update_in_terminal(mode: &str, paths: &Paths) -> Result<()> {
    let cli = paths.cli_bin_path();
    Command::new("cmd")
        .args([
            "/C",
            "start",
            "Antigravity Update",
            "cmd",
            "/K",
            &format!("\"{}\" update --mode {mode}", cli.display()),
        ])
        .spawn()?;
    Ok(())
}

pub fn self_replace_binary(staged_file: &Path, target_exe: &Path) -> Result<()> {
    let old = PathBuf::from(format!("{}.old", target_exe.display()));
    let _ = fs::remove_file(&old);
    if target_exe.exists() {
        fs::rename(target_exe, &old)?;
    }
    if let Err(err) = fs::rename(staged_file, target_exe) {
        let _ = fs::rename(&old, target_exe);
        return Err(err.into());
    }
    Ok(())
}

pub fn platform_label() -> String {
    format!("Windows · {}", env::consts::ARCH)
}
