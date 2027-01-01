use eframe::egui::{self, Color32, Stroke};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use crate::core::{
    InstallOptions, check_self_update_available, collect_variant_statuses, format_bytes,
    install_or_update_variant, load_config, restart_and_clean_external, save_config, self_update,
    uninstall_variants,
};
use crate::error::Result;
use crate::models::{ProgressEvent, ProgressStage, VERSION, VariantKey, VariantStatus};
use crate::paths::Paths;
use crate::platform::{
    EMBEDDED_APP_ICON, FileLock, LegacyReport, detect_legacy_issues, free_disk_space_bytes,
    install_self_desktop_entry, install_timer, launch_variant, open_folder, platform_label,
    remove_external_install, timer_status, uninstall_timer,
};
use crate::starfield::Starfield;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Dashboard,
    Settings,
    Logs,
}

enum WorkerMsg {
    Statuses(Vec<VariantStatus>, LegacyReport, Vec<String>, Option<u64>),
    SelfUpdateAvailable(Option<String>),
    Progress(ProgressEvent),
    Log(String),
    NeedConfirmRunning {
        key: VariantKey,
        pids: Vec<u32>,
        opts: InstallOptions,
    },
    Finished {
        ok: bool,
        summary: String,
    },
}

struct PendingUninstall {
    key: VariantKey,
    user_only: bool,
    remove_self: bool,
}

struct PendingRunningConfirm {
    key: VariantKey,
    pids: Vec<u32>,
    opts: InstallOptions,
}

pub fn run_gui(paths: Paths) -> Result<()> {
    // Register .desktop & icon upfront so KDE Plasma / Wayland taskbar shows the icon immediately.
    let _ = install_self_desktop_entry(&paths);

    let icon_data = load_window_icon();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(format!("Antigravity Updater v{VERSION}"))
        .with_app_id("antigravity-update")
        .with_inner_size([940.0, 680.0])
        .with_min_inner_size([720.0, 520.0]);
    if let Some(icon) = icon_data {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Antigravity Updater",
        options,
        Box::new(move |cc| {
            let app = UpdaterApp::new(cc, paths);
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| crate::error::UpdaterError::new(format!("GUI error: {e}")))
}

fn load_window_icon() -> Option<egui::IconData> {
    let img = image::load_from_memory(EMBEDDED_APP_ICON).ok()?.into_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

fn texture_from_png(
    ctx: &egui::Context,
    name: &str,
    png_bytes: &[u8],
) -> Option<egui::TextureHandle> {
    let img = image::load_from_memory(png_bytes).ok()?.into_rgba8();
    let size = [img.width() as usize, img.height() as usize];
    let color_image = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
    Some(ctx.load_texture(name, color_image, egui::TextureOptions::LINEAR))
}

fn format_gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

struct UpdaterApp {
    paths: Paths,
    config: AppConfig,
    tab: Tab,
    starry_sky: bool,
    dark_mode: bool,
    starfield: Starfield,
    statuses: Vec<VariantStatus>,
    legacy: LegacyReport,
    timer_lines: Vec<String>,
    free_space: Option<u64>,
    textures: HashMap<VariantKey, egui::TextureHandle>,
    self_update_version: Option<String>,
    custom_urls: HashMap<VariantKey, String>,
    custom_sha256s: HashMap<VariantKey, String>,
    dry_run: bool,
    force_reinstall: bool,
    logs: Vec<String>,
    banner: Option<(bool, String)>,
    busy_label: Option<String>,
    progress: Option<ProgressEvent>,
    task_started: Option<Instant>,
    cancel_flag: Arc<AtomicBool>,
    rx: Option<Receiver<WorkerMsg>>,
    pending_uninstall: Option<PendingUninstall>,
    pending_running: Option<PendingRunningConfirm>,
}

use crate::models::AppConfig;

impl UpdaterApp {
    fn new(cc: &eframe::CreationContext<'_>, paths: Paths) -> Self {
        let config = load_config(&paths);
        let initial_statuses = collect_variant_statuses(&paths, false, None);
        let legacy = detect_legacy_issues(&VariantKey::ALL, &paths);
        let timer_lines = timer_status(&paths);
        let free_space = free_disk_space_bytes(&paths.app_data_root());

        let mut textures = HashMap::new();
        for st in &initial_statuses {
            if let Some(bytes) = &st.icon_png
                && let Some(tex) = texture_from_png(&cc.egui_ctx, st.key.as_str(), bytes)
            {
                textures.insert(st.key, tex);
            }
        }

        let mut app = Self {
            paths,
            config,
            tab: Tab::Dashboard,
            starry_sky: true,
            dark_mode: true,
            starfield: Starfield::new(),
            statuses: initial_statuses,
            legacy,
            timer_lines,
            free_space,
            textures,
            self_update_version: None,
            custom_urls: HashMap::new(),
            custom_sha256s: HashMap::new(),
            dry_run: false,
            force_reinstall: false,
            logs: vec![format!(
                "Antigravity Updater v{VERSION} ready ({})",
                platform_label()
            )],
            banner: None,
            busy_label: None,
            progress: None,
            task_started: None,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            rx: None,
            pending_uninstall: None,
            pending_running: None,
        };
        app.refresh_all(&cc.egui_ctx);
        app
    }

    fn apply_theme(&self, ctx: &egui::Context) {
        let mut visuals = if self.dark_mode || self.starry_sky {
            let mut v = egui::Visuals::dark();
            v.panel_fill = Color32::TRANSPARENT;
            v.window_fill = Color32::from_rgba_unmultiplied(12, 17, 32, 240);
            v.extreme_bg_color = Color32::from_rgba_unmultiplied(8, 12, 24, 220);
            v.faint_bg_color = Color32::from_rgba_unmultiplied(24, 34, 60, 140);
            v.widgets.noninteractive.bg_fill = Color32::from_rgba_unmultiplied(14, 20, 38, 195);
            v.widgets.noninteractive.bg_stroke =
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(105, 140, 210, 55));
            v.widgets.inactive.bg_fill = Color32::from_rgba_unmultiplied(28, 40, 72, 200);
            v.widgets.inactive.bg_stroke =
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(120, 160, 235, 65));
            v.widgets.hovered.bg_fill = Color32::from_rgba_unmultiplied(44, 64, 112, 225);
            v.widgets.hovered.bg_stroke =
                Stroke::new(1.0, Color32::from_rgb(130, 185, 255));
            v.widgets.active.bg_fill = Color32::from_rgba_unmultiplied(60, 88, 150, 240);
            v
        } else {
            egui::Visuals::light()
        };
        visuals.window_corner_radius = egui::CornerRadius::same(12);
        visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(10);
        visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(8);
        visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(8);
        visuals.widgets.active.corner_radius = egui::CornerRadius::same(8);
        ctx.set_visuals(visuals);
    }

    fn card_frame(&self, ui: &egui::Ui) -> egui::Frame {
        if self.dark_mode || self.starry_sky {
            egui::Frame::new()
                .fill(Color32::from_rgba_unmultiplied(13, 19, 36, 196))
                .stroke(Stroke::new(
                    1.0,
                    Color32::from_rgba_unmultiplied(120, 160, 245, 62),
                ))
                .corner_radius(egui::CornerRadius::same(12))
                .inner_margin(egui::Margin::same(14))
        } else {
            egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(14))
        }
    }

    fn push_log(&mut self, msg: impl Into<String>) {
        self.logs.push(msg.into());
        if self.logs.len() > 500 {
            let drain = self.logs.len() - 500;
            self.logs.drain(0..drain);
        }
    }

    fn refresh_all(&mut self, ctx: &egui::Context) {
        if self.rx.is_some() {
            return;
        }
        self.busy_label = Some("Checking upstream releases...".to_string());
        self.progress = None;
        self.task_started = Some(Instant::now());
        let paths = self.paths.clone();
        let ctx_clone = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);

        thread::spawn(move || {
            let statuses = collect_variant_statuses(&paths, true, None);
            let legacy = detect_legacy_issues(&VariantKey::ALL, &paths);
            let timer = timer_status(&paths);
            let free = free_disk_space_bytes(&paths.app_data_root());
            let _ = tx.send(WorkerMsg::Statuses(statuses, legacy, timer, free));
            if let Ok(Some((ver, _, _))) = check_self_update_available() {
                let _ = tx.send(WorkerMsg::SelfUpdateAvailable(Some(ver)));
            }
            let _ = tx.send(WorkerMsg::Finished {
                ok: true,
                summary: "Status synced with upstream.".to_string(),
            });
            ctx_clone.request_repaint();
        });
    }

    fn start_install_with_opts(
        &mut self,
        ctx: &egui::Context,
        key: VariantKey,
        opts: InstallOptions,
    ) {
        if self.rx.is_some() {
            return;
        }
        if let Some(ref url) = opts.custom_url
            && !url.trim().starts_with("https://")
        {
            self.banner = Some((
                false,
                "Custom URL must start with https:// (non-HTTPS URLs are refused).".to_string(),
            ));
            return;
        }

        self.cancel_flag.store(false, Ordering::Relaxed);
        self.busy_label = Some(if opts.custom_url.is_some() {
            format!("Installing {} from custom URL...", key.spec().pretty_name)
        } else {
            format!("Installing / updating {}...", key.spec().pretty_name)
        });
        self.progress = None;
        self.task_started = Some(Instant::now());
        self.banner = None;

        let paths = self.paths.clone();
        let cancel = self.cancel_flag.clone();
        let ctx_clone = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);

        thread::spawn(move || {
            let res: Result<bool> = (|| {
                let _lock = if opts.dry_run {
                    None
                } else {
                    Some(FileLock::acquire(&paths.lock_path())?)
                };

                let mut confirm_abort = false;
                let mut logs = Vec::new();
                let res = install_or_update_variant(
                    key,
                    &paths,
                    &opts,
                    Some(&cancel),
                    |pids| {
                        confirm_abort = true;
                        let _ = tx.send(WorkerMsg::NeedConfirmRunning {
                            key,
                            pids: pids.to_vec(),
                            opts: opts.clone(),
                        });
                        false
                    },
                    |ev| {
                        let _ = tx.send(WorkerMsg::Progress(ev));
                        ctx_clone.request_repaint();
                    },
                    &mut logs,
                );
                for line in logs {
                    let _ = tx.send(WorkerMsg::Log(line));
                }
                res?;
                Ok(confirm_abort)
            })();

            let statuses = collect_variant_statuses(&paths, true, None);
            let legacy = detect_legacy_issues(&VariantKey::ALL, &paths);
            let timer = timer_status(&paths);
            let free = free_disk_space_bytes(&paths.app_data_root());
            let _ = tx.send(WorkerMsg::Statuses(statuses, legacy, timer, free));

            match res {
                Ok(true) => {
                    let _ = tx.send(WorkerMsg::Finished {
                        ok: true,
                        summary: "Waiting for running-process confirmation.".to_string(),
                    });
                }
                Ok(false) => {
                    let _ = tx.send(WorkerMsg::Finished {
                        ok: true,
                        summary: format!("{} operation complete.", key.spec().pretty_name),
                    });
                }
                Err(err) => {
                    let _ = tx.send(WorkerMsg::Log(format!("Error: {err}")));
                    let _ = tx.send(WorkerMsg::Finished {
                        ok: false,
                        summary: err.to_string(),
                    });
                }
            }
            ctx_clone.request_repaint();
        });
    }

    fn start_install(&mut self, ctx: &egui::Context, key: VariantKey, use_custom: bool, assume_yes: bool) {
        let custom_url = if use_custom {
            let raw = self
                .custom_urls
                .get(&key)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            if raw.is_empty() {
                self.banner = Some((false, "Enter a custom https:// URL first.".to_string()));
                return;
            }
            Some(raw)
        } else {
            self.custom_urls
                .get(&key)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let custom_sha256 = custom_url.as_ref().and_then(|_| {
            self.custom_sha256s
                .get(&key)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });

        let opts = InstallOptions {
            custom_url,
            custom_sha256,
            dry_run: self.dry_run,
            assume_yes,
            force: self.force_reinstall || use_custom,
            ..Default::default()
        };
        self.start_install_with_opts(ctx, key, opts);
    }

    fn start_uninstall(
        &mut self,
        ctx: &egui::Context,
        key: VariantKey,
        user_only: bool,
        remove_self: bool,
    ) {
        if self.rx.is_some() {
            return;
        }
        let dry_run = self.dry_run;
        self.busy_label = Some(format!("Uninstalling {}...", key.spec().pretty_name));
        self.task_started = Some(Instant::now());
        self.banner = None;
        let paths = self.paths.clone();
        let ctx_clone = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);

        thread::spawn(move || {
            let res: Result<()> = (|| {
                let _lock = if dry_run {
                    None
                } else {
                    Some(FileLock::acquire(&paths.lock_path())?)
                };
                let mut logs = Vec::new();
                uninstall_variants(&[key], &paths, user_only, remove_self, dry_run, &mut logs)?;
                for line in logs {
                    let _ = tx.send(WorkerMsg::Log(line));
                }
                Ok(())
            })();

            let statuses = collect_variant_statuses(&paths, true, None);
            let legacy = detect_legacy_issues(&VariantKey::ALL, &paths);
            let timer = timer_status(&paths);
            let free = free_disk_space_bytes(&paths.app_data_root());
            let _ = tx.send(WorkerMsg::Statuses(statuses, legacy, timer, free));

            match res {
                Ok(()) => {
                    let _ = tx.send(WorkerMsg::Finished {
                        ok: true,
                        summary: format!("Uninstalled {}.", key.spec().pretty_name),
                    });
                }
                Err(err) => {
                    let _ = tx.send(WorkerMsg::Log(format!("Error: {err}")));
                    let _ = tx.send(WorkerMsg::Finished {
                        ok: false,
                        summary: err.to_string(),
                    });
                }
            }
            ctx_clone.request_repaint();
        });
    }

    fn start_remove_external(
        &mut self,
        ctx: &egui::Context,
        key: VariantKey,
        ext_dir: std::path::PathBuf,
    ) {
        if self.rx.is_some() {
            return;
        }
        self.busy_label = Some(format!(
            "Removing old external {} copy...",
            key.spec().pretty_name
        ));
        self.task_started = Some(Instant::now());
        self.banner = None;
        let paths = self.paths.clone();
        let ctx_clone = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);

        thread::spawn(move || {
            let res: Result<()> = (|| {
                let _lock = FileLock::acquire(&paths.lock_path())?;
                let logs = remove_external_install(key, &ext_dir, &paths)?;
                for line in logs {
                    let _ = tx.send(WorkerMsg::Log(line));
                }
                Ok(())
            })();

            let statuses = collect_variant_statuses(&paths, true, None);
            let legacy = detect_legacy_issues(&VariantKey::ALL, &paths);
            let timer = timer_status(&paths);
            let free = free_disk_space_bytes(&paths.app_data_root());
            let _ = tx.send(WorkerMsg::Statuses(statuses, legacy, timer, free));

            match res {
                Ok(()) => {
                    let _ = tx.send(WorkerMsg::Finished {
                        ok: true,
                        summary: "Removed old external copy and stale shortcut.".to_string(),
                    });
                }
                Err(err) => {
                    let _ = tx.send(WorkerMsg::Log(format!("Cleanup error: {err}")));
                    let _ = tx.send(WorkerMsg::Finished {
                        ok: false,
                        summary: err.to_string(),
                    });
                }
            }
            ctx_clone.request_repaint();
        });
    }

    fn start_restart_and_clean_external(
        &mut self,
        ctx: &egui::Context,
        key: VariantKey,
        ext_dir: std::path::PathBuf,
    ) {
        if self.rx.is_some() {
            return;
        }
        self.busy_label = Some(format!(
            "Closing old {}, cleaning up, and launching new version...",
            key.spec().pretty_name
        ));
        self.task_started = Some(Instant::now());
        self.banner = None;
        let paths = self.paths.clone();
        let ctx_clone = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);

        thread::spawn(move || {
            let res: Result<()> = (|| {
                let _lock = FileLock::acquire(&paths.lock_path())?;
                let logs = restart_and_clean_external(key, &ext_dir, &paths)?;
                for line in logs {
                    let _ = tx.send(WorkerMsg::Log(line));
                }
                Ok(())
            })();

            let statuses = collect_variant_statuses(&paths, true, None);
            let legacy = detect_legacy_issues(&VariantKey::ALL, &paths);
            let timer = timer_status(&paths);
            let free = free_disk_space_bytes(&paths.app_data_root());
            let _ = tx.send(WorkerMsg::Statuses(statuses, legacy, timer, free));

            match res {
                Ok(()) => {
                    let _ = tx.send(WorkerMsg::Finished {
                        ok: true,
                        summary: format!(
                            "Old copy removed and updated {} launched.",
                            key.spec().pretty_name
                        ),
                    });
                }
                Err(err) => {
                    let _ = tx.send(WorkerMsg::Log(format!("Restart/cleanup error: {err}")));
                    let _ = tx.send(WorkerMsg::Finished {
                        ok: false,
                        summary: err.to_string(),
                    });
                }
            }
            ctx_clone.request_repaint();
        });
    }

    fn start_self_update(&mut self, ctx: &egui::Context) {
        if self.rx.is_some() {
            return;
        }
        let dry_run = self.dry_run;
        self.busy_label = Some("Updating antigravity-update...".to_string());
        self.task_started = Some(Instant::now());
        let paths = self.paths.clone();
        let ctx_clone = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);

        thread::spawn(move || {
            let res: Result<()> = (|| {
                let _lock = if dry_run {
                    None
                } else {
                    Some(FileLock::acquire(&paths.lock_path())?)
                };
                let mut logs = Vec::new();
                self_update(dry_run, false, &mut logs)?;
                for line in logs {
                    let _ = tx.send(WorkerMsg::Log(line));
                }
                Ok(())
            })();
            match res {
                Ok(()) => {
                    let _ = tx.send(WorkerMsg::SelfUpdateAvailable(None));
                    let _ = tx.send(WorkerMsg::Finished {
                        ok: true,
                        summary: "antigravity-update updated. Restart to use the new version."
                            .to_string(),
                    });
                }
                Err(err) => {
                    let _ = tx.send(WorkerMsg::Log(format!("Self-update error: {err}")));
                    let _ = tx.send(WorkerMsg::Finished {
                        ok: false,
                        summary: err.to_string(),
                    });
                }
            }
            ctx_clone.request_repaint();
        });
    }

    fn poll_worker(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.rx.take() else {
            return;
        };
        let mut done = false;
        while let Ok(msg) = rx.try_recv() {
            match msg {
                WorkerMsg::Statuses(statuses, legacy, timer, free) => {
                    for st in &statuses {
                        if let Some(bytes) = &st.icon_png
                            && let Some(tex) = texture_from_png(ctx, st.key.as_str(), bytes)
                        {
                            self.textures.insert(st.key, tex);
                        }
                        if let Some(err) = &st.check_error {
                            self.push_log(format!(
                                "Check error ({}): {err}",
                                st.key.spec().pretty_name
                            ));
                        }
                    }
                    self.statuses = statuses;
                    self.legacy = legacy;
                    self.timer_lines = timer;
                    self.free_space = free;
                }
                WorkerMsg::SelfUpdateAvailable(ver) => {
                    self.self_update_version = ver;
                }
                WorkerMsg::Progress(ev) => {
                    self.progress = Some(ev);
                }
                WorkerMsg::Log(line) => {
                    self.push_log(line);
                }
                WorkerMsg::NeedConfirmRunning { key, pids, opts } => {
                    self.pending_running = Some(PendingRunningConfirm { key, pids, opts });
                }
                WorkerMsg::Finished { ok, summary } => {
                    self.busy_label = None;
                    self.progress = None;
                    self.task_started = None;
                    self.banner = Some((ok, summary));
                    done = true;
                }
            }
        }
        if !done {
            self.rx = Some(rx);
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::R)) {
            self.refresh_all(ctx);
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::Num1)) {
            self.tab = Tab::Dashboard;
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::Num2)) {
            self.tab = Tab::Settings;
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::Num3)) {
            self.tab = Tab::Logs;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.pending_uninstall = None;
            self.pending_running = None;
        }
    }

    fn render_header(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            if let Some(tex) = self.textures.get(&VariantKey::App) {
                ui.image((tex.id(), egui::vec2(28.0, 28.0)));
            }
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.heading(egui::RichText::new("Antigravity").strong());
                    ui.label(
                        egui::RichText::new(format!("v{VERSION}"))
                            .small()
                            .color(Color32::from_rgb(150, 190, 255)),
                    );
                });
                let disk_txt = self
                    .free_space
                    .map(|b| format!(" · {} free", format_gb(b)))
                    .unwrap_or_default();
                ui.label(
                    egui::RichText::new(format!("{}{disk_txt}", platform_label()))
                        .small()
                        .color(ui.visuals().weak_text_color()),
                );
            });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let sky_lbl = if self.starry_sky { "Sky: On" } else { "Sky: Off" };
                if ui
                    .button(sky_lbl)
                    .on_hover_text("Toggle animated pixel starry sky")
                    .clicked()
                {
                    self.starry_sky = !self.starry_sky;
                }

                if !self.starry_sky {
                    let theme_lbl = if self.dark_mode { "Light" } else { "Dark" };
                    if ui.button(theme_lbl).clicked() {
                        self.dark_mode = !self.dark_mode;
                    }
                }

                let busy = self.rx.is_some();
                if ui
                    .add_enabled(!busy, egui::Button::new("Sync"))
                    .on_hover_text("Check upstream releases (Ctrl+R)")
                    .clicked()
                {
                    self.refresh_all(ctx);
                }

                if let Some(new_ver) = self.self_update_version.clone()
                    && ui
                        .add_enabled(
                            !busy,
                            egui::Button::new(
                                egui::RichText::new(format!("Update v{new_ver}"))
                                    .color(Color32::from_rgb(255, 215, 110)),
                            ),
                        )
                        .clicked()
                {
                    self.start_self_update(ctx);
                }
            });
        });

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, Tab::Dashboard, "Overview");
            ui.selectable_value(&mut self.tab, Tab::Settings, "Automation");
            ui.selectable_value(
                &mut self.tab,
                Tab::Logs,
                format!("Activity ({})", self.logs.len()),
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.checkbox(&mut self.dry_run, "Dry Run");
                ui.checkbox(&mut self.force_reinstall, "Force");
            });
        });
        ui.separator();
    }

    fn render_progress_and_banner(&mut self, ui: &mut egui::Ui) {
        if let Some(busy) = &self.busy_label {
            self.card_frame(ui).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    let label = self
                        .progress
                        .as_ref()
                        .map(|p| p.message.as_str())
                        .unwrap_or(busy.as_str());
                    ui.strong(label);

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Cancel").clicked() {
                            self.cancel_flag.store(true, Ordering::Relaxed);
                        }
                        if let Some(started) = self.task_started {
                            ui.label(
                                egui::RichText::new(format!("{:.0}s", started.elapsed().as_secs_f32()))
                                    .small()
                                    .color(ui.visuals().weak_text_color()),
                            );
                        }
                    });
                });

                if let Some(ProgressEvent {
                    stage: ProgressStage::Downloading { downloaded, total },
                    ..
                }) = &self.progress
                {
                    ui.add_space(5.0);
                    let elapsed = self
                        .task_started
                        .map(|s| s.elapsed().as_secs_f64().max(0.1))
                        .unwrap_or(1.0);
                    let speed_mb_s = (*downloaded as f64 / (1024.0 * 1024.0)) / elapsed;
                    let eta_txt = total
                        .filter(|&t| t > *downloaded && speed_mb_s > 0.05)
                        .map(|t| {
                            let rem_mb = (t - *downloaded) as f64 / (1024.0 * 1024.0);
                            format!(" · ETA {:.0}s", rem_mb / speed_mb_s)
                        })
                        .unwrap_or_default();

                    if let Some(tot) = total
                        && *tot > 0
                    {
                        let frac = (*downloaded as f32 / *tot as f32).clamp(0.0, 1.0);
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .text(format!(
                                    "{} / {} · {:.1} MB/s{eta_txt}",
                                    format_bytes(*downloaded),
                                    format_bytes(*tot),
                                    speed_mb_s
                                ))
                                .animate(true),
                        );
                    } else {
                        ui.label(format!(
                            "Downloaded {} · {:.1} MB/s",
                            format_bytes(*downloaded),
                            speed_mb_s
                        ));
                    }
                }
            });
            ui.add_space(6.0);
        } else if let Some((ok, msg)) = self.banner.clone() {
            let mut dismiss = false;
            let color = if ok {
                Color32::from_rgb(100, 220, 145)
            } else {
                Color32::from_rgb(245, 110, 110)
            };
            self.card_frame(ui)
                .stroke(Stroke::new(1.0, color))
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(&msg).color(color));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("Dismiss").clicked() {
                                dismiss = true;
                            }
                        });
                    });
                });
            if dismiss {
                self.banner = None;
            }
            ui.add_space(6.0);
        }
    }

    fn render_dashboard(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let statuses = self.statuses.clone();
        let busy = self.rx.is_some();

        ui.columns(2, |cols| {
            for (idx, st) in statuses.iter().enumerate() {
                let col = &mut cols[idx % 2];
                self.render_variant_card(col, ctx, st, busy);
            }
        });

        if !self.legacy.rpm_warnings.is_empty() || !self.legacy.cleanup_commands.is_empty() {
            ui.add_space(8.0);
            self.card_frame(ui).show(ui, |ui| {
                ui.strong("Legacy System Installation Detected");
                for w in &self.legacy.rpm_warnings {
                    ui.label(w);
                }
                for cmd in &self.legacy.cleanup_commands {
                    ui.horizontal(|ui| {
                        ui.monospace(cmd);
                        if ui.small_button("Copy").clicked() {
                            ctx.copy_text(cmd.clone());
                        }
                    });
                }
            });
        }
    }

    fn render_variant_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        st: &VariantStatus,
        busy: bool,
    ) {
        let spec = st.key.spec();
        let managed_root = self.paths.variant_root(st.key);
        let is_external = st
            .install_path
            .as_ref()
            .is_some_and(|p| !p.starts_with(&managed_root));

        self.card_frame(ui).show(ui, |ui| {
            ui.set_min_height(300.0);

            ui.horizontal(|ui| {
                if let Some(tex) = self.textures.get(&st.key) {
                    ui.image((tex.id(), egui::vec2(40.0, 40.0)));
                }
                ui.vertical(|ui| {
                    ui.heading(spec.pretty_name);
                    let origin = if st.installed_version.is_none() {
                        spec.comment
                    } else if is_external {
                        "External installation"
                    } else {
                        "Managed in user space"
                    };
                    ui.label(
                        egui::RichText::new(origin)
                            .small()
                            .color(ui.visuals().weak_text_color()),
                    );
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (badge, color) = match (&st.installed_version, &st.latest_version) {
                        (None, _) => ("Not installed", Color32::GRAY),
                        (Some(i), Some(l)) if i == l => {
                            ("Up to date", Color32::from_rgb(95, 220, 145))
                        }
                        (Some(_), Some(_)) => {
                            ("Update ready", Color32::from_rgb(255, 195, 85))
                        }
                        (Some(_), None) => ("Installed", Color32::from_rgb(130, 190, 255)),
                    };
                    ui.label(egui::RichText::new(badge).strong().color(color));
                });
            });

            ui.add_space(10.0);
            egui::Grid::new(format!("grid_{}", st.key.as_str()))
                .num_columns(2)
                .spacing([12.0, 6.0])
                .show(ui, |ui| {
                    ui.label("Installed:");
                    ui.monospace(st.installed_version.as_deref().unwrap_or("—"));
                    ui.end_row();

                    ui.label("Upstream:");
                    if let Some(l) = &st.latest_version {
                        ui.monospace(l);
                    } else if st.check_error.is_some() {
                        ui.label(
                            egui::RichText::new("Check failed (see log)")
                                .color(Color32::from_rgb(240, 110, 110)),
                        );
                    } else {
                        ui.monospace("—");
                    }
                    ui.end_row();

                    ui.label("Path:");
                    let path_txt = st
                        .install_path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| managed_root.display().to_string());
                    ui.add(egui::Label::new(egui::RichText::new(path_txt).small()).truncate());
                    ui.end_row();

                    ui.label("Processes:");
                    if st.running_pids.is_empty() {
                        ui.label("Idle");
                    } else if st.running_from_external && !is_external {
                        ui.label(
                            egui::RichText::new(format!(
                                "{} active (OLD copy, PID {}) — restart to use {}",
                                st.running_pids.len(),
                                st.running_pids[0],
                                st.installed_version.as_deref().unwrap_or("new")
                            ))
                            .color(Color32::from_rgb(255, 185, 80)),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new(format!(
                                "{} active (PID {})",
                                st.running_pids.len(),
                                st.running_pids[0]
                            ))
                            .color(Color32::from_rgb(130, 190, 255)),
                        );
                    }
                    ui.end_row();
                });

            if let Some((ext_ver, ext_dir)) = &st.external_shadow {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "Old copy {ext_ver} at {}",
                            ext_dir.display()
                        ))
                        .small()
                        .color(Color32::from_rgb(255, 195, 85)),
                    );
                    if st.running_from_external && !is_external {
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new("Restart & Remove Old Copy").small(),
                            )
                            .clicked()
                        {
                            self.start_restart_and_clean_external(ctx, st.key, ext_dir.clone());
                        }
                    } else if ui
                        .add_enabled(!busy, egui::Button::new("Remove Old Copy").small())
                        .clicked()
                    {
                        self.start_remove_external(ctx, st.key, ext_dir.clone());
                    }
                });
            }

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let primary_label = match (&st.installed_version, &st.latest_version) {
                    (None, Some(l)) => format!("Install {l}"),
                    (None, None) => "Install".to_string(),
                    (Some(i), Some(l)) if i != l => format!("Update to {l}"),
                    (Some(_), _) => "Reinstall".to_string(),
                };
                if ui
                    .add_enabled(!busy, egui::Button::new(primary_label))
                    .clicked()
                {
                    self.start_install(ctx, st.key, false, false);
                }

                if ui
                    .add_enabled(
                        st.installed_version.is_some() && !busy,
                        egui::Button::new("Launch"),
                    )
                    .clicked()
                    && let Err(err) = launch_variant(st.key, &self.paths, &self.config)
                {
                    self.banner = Some((false, err.to_string()));
                    self.push_log(format!("Launch error: {err}"));
                }

                if let Some(dir) = &st.install_path
                    && ui
                        .small_button("Folder")
                        .on_hover_text("Open install directory")
                        .clicked()
                {
                    let _ = open_folder(dir);
                }

                if ui
                    .add_enabled(
                        st.installed_version.is_some() && !busy,
                        egui::Button::new("Uninstall"),
                    )
                    .clicked()
                {
                    self.pending_uninstall = Some(PendingUninstall {
                        key: st.key,
                        user_only: false,
                        remove_self: false,
                    });
                }
            });

            ui.add_space(8.0);
            ui.collapsing("Advanced · Custom URL", |ui| {
                let url_entry = self.custom_urls.entry(st.key).or_default();
                ui.add(
                    egui::TextEdit::singleline(url_entry)
                        .hint_text("https://... (.tar.gz, .zip, or .exe)")
                        .desired_width(f32::INFINITY),
                );
                let sha_entry = self.custom_sha256s.entry(st.key).or_default();
                ui.add(
                    egui::TextEdit::singleline(sha_entry)
                        .hint_text("Optional SHA-256 (64 hex chars)")
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let has_url = !self
                        .custom_urls
                        .get(&st.key)
                        .map(|s| s.trim().is_empty())
                        .unwrap_or(true);
                    if ui
                        .add_enabled(!busy && has_url, egui::Button::new("Install from URL"))
                        .clicked()
                    {
                        self.start_install(ctx, st.key, true, false);
                    }
                    if has_url && ui.small_button("Clear").clicked() {
                        self.custom_urls.remove(&st.key);
                        self.custom_sha256s.remove(&st.key);
                    }
                });
            });
        });
    }

    fn render_settings(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.card_frame(ui).show(ui, |ui| {
            ui.heading("Automation & Preferences");
            ui.add_space(8.0);

            let mut changed = false;
            changed |= ui
                .checkbox(
                    &mut self.config.auto_update,
                    "Enable automatic background updates (defers if app is running)",
                )
                .changed();

            if cfg!(unix) {
                changed |= ui
                    .checkbox(
                        &mut self.config.wayland_gpu_flags,
                        "Inject Wayland & GPU rasterization flags in .desktop / launches",
                    )
                    .changed();
            }

            if changed {
                if let Err(err) = save_config(&self.paths, &self.config) {
                    self.banner = Some((false, format!("Failed saving config: {err}")));
                } else {
                    self.push_log("Saved updated preferences to config.json.");
                }
            }

            ui.add_space(12.0);
            ui.separator();
            ui.add_space(8.0);

            ui.heading(if cfg!(windows) {
                "Windows Scheduled Task (Every 6 Hours)"
            } else {
                "systemd User Timer (Every 6 Hours)"
            });
            ui.add_space(4.0);
            for line in &self.timer_lines {
                ui.monospace(line);
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button("Enable Timer").clicked() {
                    self.config.timer_enabled = true;
                    let _ = save_config(&self.paths, &self.config);
                    let mut logs = Vec::new();
                    let _ = install_timer(&self.paths, &mut logs);
                    for l in logs {
                        self.push_log(l);
                    }
                    self.timer_lines = timer_status(&self.paths);
                }
                if ui.button("Disable Timer").clicked() {
                    self.config.timer_enabled = false;
                    let _ = save_config(&self.paths, &self.config);
                    let mut logs = Vec::new();
                    let _ = uninstall_timer(&self.paths, true, false, &mut logs);
                    for l in logs {
                        self.push_log(l);
                    }
                    self.timer_lines = timer_status(&self.paths);
                }
                if ui.button("Refresh").clicked() {
                    self.timer_lines = timer_status(&self.paths);
                }
            });
        });

        ui.add_space(10.0);
        self.card_frame(ui).show(ui, |ui| {
            ui.heading("Storage Locations");
            ui.add_space(6.0);
            egui::Grid::new("paths_grid")
                .num_columns(3)
                .spacing([10.0, 6.0])
                .show(ui, |ui| {
                    for (label, path) in [
                        ("Apps root:", self.paths.app_data_root()),
                        ("Config file:", self.paths.config_path()),
                        ("State/lock dir:", self.paths.state_dir()),
                        ("CLI / GUI binary:", self.paths.cli_bin_path()),
                    ] {
                        let txt = path.display().to_string();
                        ui.label(label);
                        ui.monospace(&txt);
                        if ui.small_button("Copy").clicked() {
                            ctx.copy_text(txt);
                        }
                        ui.end_row();
                    }
                });
        });
    }

    fn render_logs(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.card_frame(ui).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Activity Log");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Clear").clicked() {
                        self.logs.clear();
                    }
                    if ui.button("Copy All").clicked() {
                        ctx.copy_text(self.logs.join("\n"));
                    }
                });
            });
            ui.add_space(6.0);

            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for line in &self.logs {
                        ui.monospace(line);
                    }
                });
        });
    }

    fn render_modals(&mut self, ctx: &egui::Context) {
        if let Some(mut uninst) = self.pending_uninstall.take() {
            let mut open = true;
            let mut confirmed = false;
            let mut cancelled = false;
            egui::Window::new(format!("Uninstall {}?", uninst.key.spec().pretty_name))
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label(format!(
                        "Remove installed files and desktop/menu shortcuts for {}?",
                        uninst.key.spec().pretty_name
                    ));
                    ui.add_space(6.0);
                    if cfg!(unix) {
                        ui.checkbox(&mut uninst.user_only, "User-only (skip system legacy check)");
                    }
                    ui.checkbox(
                        &mut uninst.remove_self,
                        "Also remove antigravity-update if no variants remain",
                    );
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("Uninstall").clicked() {
                            confirmed = true;
                        }
                        if ui.button("Cancel").clicked() {
                            cancelled = true;
                        }
                    });
                });
            if confirmed {
                self.start_uninstall(ctx, uninst.key, uninst.user_only, uninst.remove_self);
            } else if open && !cancelled {
                self.pending_uninstall = Some(uninst);
            }
        }

        if let Some(mut confirm) = self.pending_running.take() {
            let mut keep = true;
            let mut proceed_close = false;
            let mut proceed_keep = false;
            let pids: Vec<String> = confirm.pids.iter().map(ToString::to_string).collect();
            egui::Window::new("Application Currently Running")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(format!(
                        "{} is currently running (PIDs: {}).",
                        confirm.key.spec().pretty_name,
                        pids.join(", ")
                    ));
                    ui.label("Close it automatically to update cleanly, remove any old copy, and relaunch:");
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("Close App, Update & Clean Up").clicked() {
                            proceed_close = true;
                            keep = false;
                        }
                        if ui.button("Update Without Closing").clicked() {
                            proceed_keep = true;
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                });
            if proceed_close {
                confirm.opts.assume_yes = true;
                confirm.opts.terminate_running = true;
                confirm.opts.relaunch_after = true;
                self.start_install_with_opts(ctx, confirm.key, confirm.opts);
            } else if proceed_keep {
                confirm.opts.assume_yes = true;
                confirm.opts.terminate_running = false;
                confirm.opts.relaunch_after = false;
                self.start_install_with_opts(ctx, confirm.key, confirm.opts);
            } else if keep {
                self.pending_running = Some(confirm);
            }
        }
    }
}

impl eframe::App for UpdaterApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.apply_theme(&ctx);
        self.poll_worker(&ctx);
        self.handle_shortcuts(&ctx);

        if self.starry_sky {
            let rect = ctx.content_rect();
            let bg_painter = ctx.layer_painter(egui::LayerId::background());
            let time = ctx.input(|i| i.time);
            let pointer = ctx.pointer_hover_pos();
            self.starfield.paint(&bg_painter, rect, time, pointer);
            ctx.request_repaint_after(Duration::from_millis(33));
        }

        let panel_frame = if self.starry_sky {
            egui::Frame::new()
                .fill(Color32::TRANSPARENT)
                .inner_margin(egui::Margin::same(16))
        } else {
            egui::Frame::central_panel(&ctx.global_style()).inner_margin(egui::Margin::same(16))
        };

        egui::CentralPanel::default().frame(panel_frame).show(ui, |ui| {
            self.render_header(ui, &ctx);
            self.render_progress_and_banner(ui);

            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| match self.tab {
                    Tab::Dashboard => self.render_dashboard(ui, &ctx),
                    Tab::Settings => self.render_settings(ui, &ctx),
                    Tab::Logs => self.render_logs(ui, &ctx),
                });
        });

        self.render_modals(&ctx);
    }
}
