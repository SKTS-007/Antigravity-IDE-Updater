#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod archive;
mod asar;
mod core;
mod error;
mod gui;
mod http;
mod models;
mod paths;
mod platform;
mod starfield;
mod upstream;

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;

use crate::core::{
    InstallOptions, background_check, check_variants, install_or_update_variant, load_config,
    run_smoke_test, save_config, self_update, uninstall_variants,
};
use crate::error::{Result, UpdaterError};
use crate::models::{ProgressStage, VERSION, VariantKey};
use crate::paths::Paths;
use crate::platform::{
    FileLock, attach_parent_console, cleanup_pending_self_update, find_running_pids,
    get_installed_version, install_timer, is_graphical_session, launch_update_in_terminal,
    notify_wait, timer_status, uninstall_timer,
};

#[derive(Parser)]
#[command(
    name = "antigravity-update",
    version = VERSION,
    about = "Lightweight cross-platform installer, updater, and GUI for Antigravity 2.0 and IDE"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Launch the graphical interface
    Gui,
    /// Install Antigravity 2.0 or Antigravity IDE
    Install {
        #[arg(long, value_parser = ["app", "ide", "agent"])]
        mode: Option<String>,
        #[arg(long)]
        user: bool,
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(short = 'y', long)]
        yes: bool,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        defer_if_running: bool,
        #[arg(long)]
        no_timer: bool,
    },
    /// Update installed apps
    Update {
        #[arg(long, default_value = "all", value_parser = ["app", "ide", "agent", "all"])]
        mode: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(short = 'y', long)]
        yes: bool,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        defer_if_running: bool,
    },
    /// Check for upstream updates
    Check {
        #[arg(long, default_value = "all", value_parser = ["app", "ide", "agent", "all"])]
        mode: String,
        #[arg(long)]
        json: bool,
    },
    /// Show installed versions, paths, and running PIDs
    Status,
    /// Update antigravity-update from GitHub Releases
    SelfUpdate {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        force: bool,
    },
    /// Uninstall Antigravity 2.0 or Antigravity IDE
    Uninstall {
        #[arg(long, alias = "agent")]
        app: bool,
        #[arg(long)]
        ide: bool,
        #[arg(long)]
        both: bool,
        #[arg(long)]
        user: bool,
        #[arg(long = "self", alias = "purge")]
        remove_self: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(short = 'y', long)]
        yes: bool,
    },
    #[command(hide = true)]
    BackgroundCheck,
    #[command(hide = true)]
    NotifyWait {
        #[arg(long, value_parser = ["app", "ide", "all"])]
        mode: String,
        #[arg(long)]
        summary: String,
        #[arg(long)]
        body: String,
        #[arg(long)]
        icon: String,
    },
    #[command(hide = true)]
    LaunchUpdate {
        #[arg(long, default_value = "all", value_parser = ["app", "ide", "agent", "all"])]
        mode: String,
    },
    /// Manage the background update timer
    Timer {
        #[arg(value_enum)]
        action: TimerAction,
    },
    /// View or change configuration
    Config {
        #[arg(long, value_parser = ["on", "off"])]
        auto_update: Option<String>,
        #[arg(long)]
        show: bool,
    },
    #[command(hide = true)]
    SmokeTest {
        #[arg(long, default_value = "all", value_parser = ["app", "ide", "all"])]
        variant: String,
        #[arg(long)]
        resolve_only: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum TimerAction {
    Enable,
    Disable,
    Status,
}

fn prompt_line(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

fn prompt_install_mode() -> Result<VariantKey> {
    println!("Select what to install:");
    println!("  1) Antigravity 2.0");
    println!("  2) Antigravity IDE");
    match prompt_line("Enter choice [1-2]: ")?.as_str() {
        "1" => Ok(VariantKey::App),
        "2" => Ok(VariantKey::Ide),
        other => Err(UpdaterError::new(format!("Invalid selection: {other:?}"))),
    }
}

fn prompt_uninstall_targets() -> Result<Vec<VariantKey>> {
    println!("Select what to uninstall:");
    println!("  1) Antigravity 2.0");
    println!("  2) Antigravity IDE");
    println!("  3) Both");
    match prompt_line("Enter choice [1-3]: ")?.as_str() {
        "1" => Ok(vec![VariantKey::App]),
        "2" => Ok(vec![VariantKey::Ide]),
        "3" => Ok(vec![VariantKey::App, VariantKey::Ide]),
        other => Err(UpdaterError::new(format!("Invalid selection: {other:?}"))),
    }
}

fn print_progress(ev: crate::models::ProgressEvent, is_tty: bool) {
    match ev.stage {
        ProgressStage::Downloading { downloaded, total } => {
            if is_tty {
                if let Some(tot) = total
                    && tot > 0
                {
                    let pct = (downloaded as f64 * 100.0) / tot as f64;
                    print!(
                        "\r{} ({:.1}% - {} / {})   ",
                        ev.message.split(" (").next().unwrap_or(&ev.message),
                        pct,
                        crate::core::format_bytes(downloaded),
                        crate::core::format_bytes(tot)
                    );
                } else {
                    print!("\r{} ({})   ", ev.message, crate::core::format_bytes(downloaded));
                }
                let _ = io::stdout().flush();
            }
        }
        ProgressStage::Extracting => {
            if is_tty {
                println!();
            }
            println!("{}", ev.message);
        }
        ProgressStage::Resolving => {
            println!("{}", ev.message);
        }
        _ => {}
    }
}

fn run_cli(cli: Cli, paths: &Paths) -> Result<()> {
    let is_tty = io::stdin().is_terminal();

    let Some(cmd) = cli.command else {
        if is_graphical_session() && !is_tty {
            return gui::run_gui(paths.clone());
        }
        if is_graphical_session() {
            return gui::run_gui(paths.clone());
        }
        Cli::command().print_help()?;
        println!();
        return Ok(());
    };

    match cmd {
        Commands::Gui => gui::run_gui(paths.clone()),
        Commands::Status => {
            println!("antigravity-update {VERSION}");
            for key in VariantKey::ALL {
                let spec = key.spec();
                let pids = find_running_pids(key, paths);
                let pid_txt = if pids.is_empty() {
                    "none".to_string()
                } else {
                    pids.iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                if let Some((ver, p)) = get_installed_version(key, paths) {
                    println!(
                        "{} ({}): {} at {} (running PIDs: {})",
                        spec.pretty_name,
                        key.as_str(),
                        ver,
                        p.display(),
                        pid_txt
                    );
                } else {
                    println!(
                        "{} ({}): not installed (running PIDs: {})",
                        spec.pretty_name,
                        key.as_str(),
                        pid_txt
                    );
                }
            }
            let cfg = load_config(paths);
            println!(
                "Auto-update: {}",
                if cfg.auto_update { "enabled" } else { "disabled" }
            );
            for line in timer_status(paths) {
                println!("{line}");
            }
            Ok(())
        }
        Commands::Check { mode, json } => {
            let targets = if mode == "all" {
                VariantKey::ALL.to_vec()
            } else {
                vec![VariantKey::parse(&mode)?]
            };
            let results = check_variants(&targets, paths, None)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&results)?);
            } else {
                for r in results {
                    let inst = r.installed.as_deref().unwrap_or("not installed");
                    let st = if r.update_available {
                        "update available"
                    } else {
                        "up to date"
                    };
                    println!("{}: installed={}, latest={} ({})", r.name, inst, r.latest, st);
                }
            }
            Ok(())
        }
        Commands::Install {
            mode,
            user: _,
            url,
            dry_run,
            yes,
            force,
            defer_if_running,
            no_timer,
        } => {
            let key = match mode {
                Some(m) => VariantKey::parse(&m)?,
                None => {
                    if !is_tty {
                        return Err(UpdaterError::new(
                            "--mode is required in non-interactive mode (app, ide, or agent)",
                        ));
                    }
                    prompt_install_mode()?
                }
            };
            let _lock = if dry_run {
                None
            } else {
                Some(FileLock::acquire(&paths.lock_path())?)
            };
            let opts = InstallOptions {
                custom_url: url,
                custom_sha256: None,
                dry_run,
                assume_yes: yes,
                force,
                defer_if_running,
                arch_override: None,
            };
            let mut logs = Vec::new();
            install_or_update_variant(
                key,
                paths,
                &opts,
                None,
                |pids| {
                    if !is_tty {
                        return false;
                    }
                    let pid_txt = pids
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    println!(
                        "Warning: {} is currently running (PIDs: {pid_txt}).",
                        key.spec().pretty_name
                    );
                    prompt_line("Proceed with swapping installation while running? [y/N]: ")
                        .is_ok_and(|a| matches!(a.to_ascii_lowercase().as_str(), "y" | "yes"))
                },
                |ev| print_progress(ev, is_tty),
                &mut logs,
            )?;
            for line in logs {
                println!("{line}");
            }
            if !no_timer && load_config(paths).timer_enabled {
                if dry_run {
                    println!("[dry-run] Would install and enable background update timer.");
                } else {
                    let mut tlogs = Vec::new();
                    let _ = install_timer(paths, &mut tlogs);
                    for line in tlogs {
                        println!("{line}");
                    }
                }
            }
            Ok(())
        }
        Commands::Update {
            mode,
            dry_run,
            yes,
            force,
            defer_if_running,
        } => {
            let targets = if mode == "all" {
                let installed: Vec<VariantKey> = VariantKey::ALL
                    .into_iter()
                    .filter(|&k| get_installed_version(k, paths).is_some())
                    .collect();
                if installed.is_empty() {
                    println!("No Antigravity variants are currently installed.");
                    return Ok(());
                }
                installed
            } else {
                vec![VariantKey::parse(&mode)?]
            };

            let _lock = if dry_run {
                None
            } else {
                Some(FileLock::acquire(&paths.lock_path())?)
            };
            let opts = InstallOptions {
                custom_url: None,
                custom_sha256: None,
                dry_run,
                assume_yes: yes,
                force,
                defer_if_running,
                arch_override: None,
            };
            for key in targets {
                let mut logs = Vec::new();
                install_or_update_variant(
                    key,
                    paths,
                    &opts,
                    None,
                    |pids| {
                        if !is_tty {
                            return false;
                        }
                        let pid_txt = pids
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ");
                        println!(
                            "Warning: {} is currently running (PIDs: {pid_txt}).",
                            key.spec().pretty_name
                        );
                        prompt_line("Proceed with updating while running? [y/N]: ")
                            .is_ok_and(|a| matches!(a.to_ascii_lowercase().as_str(), "y" | "yes"))
                    },
                    |ev| print_progress(ev, is_tty),
                    &mut logs,
                )?;
                for line in logs {
                    println!("{line}");
                }
            }
            Ok(())
        }
        Commands::SelfUpdate { dry_run, force } => {
            let _lock = if dry_run {
                None
            } else {
                Some(FileLock::acquire(&paths.lock_path())?)
            };
            let mut logs = Vec::new();
            self_update(dry_run, force, &mut logs)?;
            for line in logs {
                println!("{line}");
            }
            Ok(())
        }
        Commands::Uninstall {
            app,
            ide,
            both,
            user,
            remove_self,
            dry_run,
            yes: _,
        } => {
            let targets = if both {
                vec![VariantKey::App, VariantKey::Ide]
            } else {
                let mut t = Vec::new();
                if app {
                    t.push(VariantKey::App);
                }
                if ide {
                    t.push(VariantKey::Ide);
                }
                if t.is_empty() {
                    if !is_tty {
                        return Err(UpdaterError::new(
                            "Specify --app/--agent, --ide, or --both in non-interactive mode",
                        ));
                    }
                    prompt_uninstall_targets()?
                } else {
                    t
                }
            };
            let _lock = if dry_run {
                None
            } else {
                Some(FileLock::acquire(&paths.lock_path())?)
            };
            let mut logs = Vec::new();
            uninstall_variants(&targets, paths, user, remove_self, dry_run, &mut logs)?;
            for line in logs {
                println!("{line}");
            }
            Ok(())
        }
        Commands::BackgroundCheck => {
            let mut logs = Vec::new();
            background_check(paths, None, &mut logs)?;
            for line in logs {
                println!("{line}");
            }
            Ok(())
        }
        Commands::NotifyWait {
            mode,
            summary,
            body,
            icon,
        } => notify_wait(&mode, &summary, &body, &icon, paths),
        Commands::LaunchUpdate { mode } => {
            let resolved = if mode == "all" {
                "all".to_string()
            } else {
                VariantKey::parse(&mode)?.as_str().to_string()
            };
            launch_update_in_terminal(&resolved, paths)
        }
        Commands::Timer { action } => {
            let mut logs = Vec::new();
            match action {
                TimerAction::Status => {
                    for line in timer_status(paths) {
                        println!("{line}");
                    }
                }
                TimerAction::Enable => {
                    let mut cfg = load_config(paths);
                    cfg.timer_enabled = true;
                    save_config(paths, &cfg)?;
                    install_timer(paths, &mut logs)?;
                }
                TimerAction::Disable => {
                    let mut cfg = load_config(paths);
                    cfg.timer_enabled = false;
                    save_config(paths, &cfg)?;
                    uninstall_timer(paths, true, false, &mut logs)?;
                }
            }
            for line in logs {
                println!("{line}");
            }
            Ok(())
        }
        Commands::Config { auto_update, show } => {
            let mut cfg = load_config(paths);
            if let Some(val) = auto_update {
                cfg.auto_update = val == "on";
                save_config(paths, &cfg)?;
                println!(
                    "Auto-update {}.",
                    if cfg.auto_update { "enabled" } else { "disabled" }
                );
            } else if show || true {
                println!("{}", serde_json::to_string_pretty(&cfg)?);
            }
            Ok(())
        }
        Commands::SmokeTest {
            variant,
            resolve_only,
        } => {
            let targets = if variant == "all" {
                VariantKey::ALL.to_vec()
            } else {
                vec![VariantKey::parse(&variant)?]
            };
            run_smoke_test(&targets, resolve_only)
        }
    }
}

fn main() -> ExitCode {
    attach_parent_console();
    cleanup_pending_self_update();
    let cli = Cli::parse();
    let paths = Paths::from_system_env();
    match run_cli(cli, &paths) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {err}");
            ExitCode::FAILURE
        }
    }
}
