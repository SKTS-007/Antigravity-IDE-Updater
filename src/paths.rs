use std::collections::BTreeMap;
use std::env;
use std::path::PathBuf;

use crate::models::VariantKey;

#[derive(Debug, Clone)]
#[cfg_attr(windows, allow(dead_code))]
pub struct Paths {
    pub home: PathBuf,
    pub xdg_data_home: PathBuf,
    pub xdg_state_home: PathBuf,
    pub xdg_config_home: PathBuf,
    pub bin_dir: PathBuf,
    pub proc_root: PathBuf,
    pub system_applications_dir: PathBuf,
    pub opt_dir: PathBuf,
    pub system_bin_dir: PathBuf,
    pub ostree_booted_path: PathBuf,
    pub nm_online_path: PathBuf,
    pub start_menu_dir: PathBuf,
}

#[cfg_attr(windows, allow(dead_code))]
impl Paths {
    pub fn from_system_env() -> Self {
        let map: BTreeMap<String, String> = env::vars().collect();
        Self::from_env_map(&map)
    }

    pub fn from_env_map(env_map: &BTreeMap<String, String>) -> Self {
        if cfg!(windows) {
            let home = env_map
                .get("USERPROFILE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("C:\\Users\\Public"));
            let local_app_data = env_map
                .get("LOCALAPPDATA")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join("AppData").join("Local"));
            let roaming_app_data = env_map
                .get("APPDATA")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join("AppData").join("Roaming"));

            Self {
                home: home.clone(),
                xdg_data_home: local_app_data.clone(),
                xdg_state_home: local_app_data.clone(),
                xdg_config_home: local_app_data.clone(),
                bin_dir: local_app_data.join("antigravity-update").join("bin"),
                proc_root: PathBuf::new(),
                system_applications_dir: PathBuf::new(),
                opt_dir: PathBuf::new(),
                system_bin_dir: PathBuf::new(),
                ostree_booted_path: PathBuf::new(),
                nm_online_path: PathBuf::new(),
                start_menu_dir: roaming_app_data
                    .join("Microsoft")
                    .join("Windows")
                    .join("Start Menu")
                    .join("Programs")
                    .join("Antigravity"),
            }
        } else {
            let home = env_map
                .get("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp"));
            let data_home = env_map
                .get("XDG_DATA_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".local").join("share"));
            let state_home = env_map
                .get("XDG_STATE_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".local").join("state"));
            let config_home = env_map
                .get("XDG_CONFIG_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"));

            Self {
                bin_dir: home.join(".local").join("bin"),
                home,
                xdg_data_home: data_home,
                xdg_state_home: state_home,
                xdg_config_home: config_home,
                proc_root: PathBuf::from("/proc"),
                system_applications_dir: PathBuf::from("/usr/share/applications"),
                opt_dir: PathBuf::from("/opt"),
                system_bin_dir: PathBuf::from("/usr/local/bin"),
                ostree_booted_path: PathBuf::from("/run/ostree-booted"),
                nm_online_path: PathBuf::from("/usr/bin/nm-online"),
                start_menu_dir: PathBuf::new(),
            }
        }
    }

    pub fn app_data_root(&self) -> PathBuf {
        self.xdg_data_home.join("antigravity-2")
    }

    pub fn variant_root(&self, key: VariantKey) -> PathBuf {
        self.app_data_root().join(key.as_str())
    }

    pub fn versions_dir(&self, key: VariantKey) -> PathBuf {
        self.variant_root(key).join("versions")
    }

    pub fn staging_dir(&self, key: VariantKey) -> PathBuf {
        self.variant_root(key).join("staging")
    }

    pub fn current_link(&self, key: VariantKey) -> PathBuf {
        self.variant_root(key).join("current")
    }

    pub fn legacy_user_dirs(&self, key: VariantKey) -> Vec<PathBuf> {
        key.spec()
            .legacy_dir_names
            .iter()
            .map(|name| self.xdg_data_home.join(name))
            .collect()
    }

    pub fn app_container_dirs(&self) -> Vec<PathBuf> {
        if cfg!(windows) {
            let local_programs = self.xdg_data_home.join("Programs");
            let prog_files = env::var_os("ProgramFiles")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("C:\\Program Files"));
            vec![local_programs, prog_files]
        } else {
            vec![
                self.home.join("Applications"),
                self.home.join("Apps"),
                self.xdg_data_home.clone(),
                self.opt_dir.clone(),
            ]
        }
    }

    pub fn legacy_opt_dirs(&self, key: VariantKey) -> Vec<PathBuf> {
        if cfg!(windows) {
            return Vec::new();
        }
        key.spec()
            .legacy_dir_names
            .iter()
            .map(|name| self.opt_dir.join(name))
            .collect()
    }

    pub fn cli_bin_path(&self) -> PathBuf {
        if cfg!(windows) {
            self.bin_dir.join("antigravity-update.exe")
        } else {
            self.bin_dir.join("antigravity-update")
        }
    }

    pub fn bin_link(&self, key: VariantKey) -> PathBuf {
        self.bin_dir.join(key.spec().binary_name)
    }

    pub fn pixmaps_dir(&self) -> PathBuf {
        self.xdg_data_home.join("pixmaps")
    }

    pub fn icons_dir(&self) -> PathBuf {
        if cfg!(windows) {
            self.app_data_root().join("icons")
        } else {
            self.xdg_data_home
                .join("icons")
                .join("hicolor")
                .join("512x512")
                .join("apps")
        }
    }

    pub fn icon_path(&self, key: VariantKey) -> PathBuf {
        self.icons_dir()
            .join(format!("{}.png", key.spec().icon_name))
    }

    pub fn applications_dir(&self) -> PathBuf {
        if cfg!(windows) {
            self.start_menu_dir.clone()
        } else {
            self.xdg_data_home.join("applications")
        }
    }

    pub fn desktop_path(&self, key: VariantKey) -> PathBuf {
        self.applications_dir()
            .join(format!("{}.desktop", key.spec().short_name))
    }

    pub fn updater_desktop_path(&self) -> PathBuf {
        self.applications_dir().join("antigravity-update.desktop")
    }

    pub fn updater_icon_path(&self) -> PathBuf {
        self.icons_dir().join("antigravity-update.png")
    }

    pub fn state_dir(&self) -> PathBuf {
        self.xdg_state_home.join("antigravity-update")
    }

    pub fn lock_path(&self) -> PathBuf {
        self.state_dir().join("update.lock")
    }

    pub fn notify_state_path(&self) -> PathBuf {
        self.state_dir().join("state.json")
    }

    pub fn config_dir(&self) -> PathBuf {
        self.xdg_config_home.join("antigravity-update")
    }

    pub fn config_path(&self) -> PathBuf {
        self.config_dir().join("config.json")
    }

    pub fn systemd_user_dir(&self) -> PathBuf {
        self.xdg_config_home.join("systemd").join("user")
    }

    pub fn service_unit_path(&self) -> PathBuf {
        self.systemd_user_dir().join("antigravity-update.service")
    }

    pub fn timer_unit_path(&self) -> PathBuf {
        self.systemd_user_dir().join("antigravity-update.timer")
    }

    pub fn timer_units_installed(&self) -> bool {
        self.service_unit_path().is_file() && self.timer_unit_path().is_file()
    }
}
