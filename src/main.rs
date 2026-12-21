use clap::Parser;
use log::info;
use stacked_errors::StackableErr;

use tgpi::cli::{Cli, Commands, GatewayCommand};
use tgpi::config;
use tgpi::version;

/// Kill any existing tgpi processes to ensure a clean start.
fn kill_existing_processes() {
    use std::process::Command;

    let self_pid = std::process::id();
    let Ok(output) = Command::new("pgrep").arg("-f").arg("tgpi").output() else {
        return;
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        if let Ok(pid) = line.trim().parse::<u32>()
            && pid != self_pid
		{
			eprintln!("killing previous tgpi process (pid {pid})...");
			let _ = Command::new("kill").arg(pid.to_string()).status();
        }
    }

    // Also kill orphan pi CLI children from both protocol generations.
    let _ = Command::new("pkill").arg("-f").arg("pi --mode json").status();
    let _ = Command::new("pkill").arg("-f").arg("pi --mode rpc").status();

    // Wait for processes to die
    std::thread::sleep(std::time::Duration::from_secs(1));
}

fn main() -> stacked_errors::Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Some(Commands::Start) | None => {
            let cfg = config::load_config().stack()?;

            // Clean up any previous instances
            kill_existing_processes();

            // Proxy is now configured on reqwest::Client in bot/mod.rs
            // No need to set env vars

            // smol drives the executor; async-compat gives reqwest the tokio
            // reactor it needs underneath.
            smol::block_on(async_compat::Compat::new(async {
                // Initialize logging with config log level
                env_logger::Builder::new()
                    .parse_filters(&cfg.log_level)
                    .init();

                info!(
                    "starting tgpi {} commit={} dirty={}",
                    version::VERSION,
                    version::COMMIT,
                    version::DIRTY
                );
                info!("loading configuration...: proxy={:?} log_level={}", cfg.proxy, cfg.log_level);
                info!("configuration loaded: workspace={} allowed_users={}", cfg.workspace.display(), cfg.telegram_allowed_user_ids.len());
                tgpi::bot::run(cfg).await
            }))
            .stack()?;
        }
        Some(Commands::Setup {
            bot_token: _,
            user_ids: _,
            workspace: _,
        }) => {
            println!("⚠️  Interactive setup not yet implemented.");
            println!("Create a tgpi.toml file manually:");
            println!(r#"
proxy = "http://127.0.0.1:7890"
log_level = "info"

[telegram]
bot_token = "your-bot-token"
allowed_user_ids = [your-user-id]

[pi]
tool_verbosity = "summary"
"#);
        }
        Some(Commands::Gateway { command }) => {
            match command {
                GatewayCommand::Start => {
                    let tgpi_bin = std::env::current_exe()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|_| "tgpi".into());
                    let config_path = tgpi::paths::default_config_path()
                        .display().to_string();
                    let log_dir = tgpi::paths::default_log_dir();

                    if tgpi::install::gateway_is_running() {
                        println!("gateway is already running.");
                        return Ok(());
                    }

                    match tgpi::install::gateway_install(&tgpi_bin, &config_path, &log_dir) {
                        Ok(()) => println!("✅ gateway started."),
                        Err(e) => eprintln!("❌ failed to start gateway: {e}"),
                    }
                }
                GatewayCommand::Stop => {
                    if !tgpi::install::gateway_is_running() {
                        println!("gateway is not running.");
                        return Ok(());
                    }

                    match tgpi::install::gateway_stop() {
                        Ok(()) => println!("✅ gateway stopped."),
                        Err(e) => eprintln!("❌ failed to stop gateway: {e}"),
                    }
                }
                GatewayCommand::Restart => {
                    let _ = tgpi::install::gateway_stop();
                    std::thread::sleep(std::time::Duration::from_secs(1));

                    let tgpi_bin = std::env::current_exe()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|_| "tgpi".into());
                    let config_path = tgpi::paths::default_config_path()
                        .display().to_string();
                    let log_dir = tgpi::paths::default_log_dir();

                    match tgpi::install::gateway_install(&tgpi_bin, &config_path, &log_dir) {
                        Ok(()) => println!("✅ gateway restarted."),
                        Err(e) => eprintln!("❌ failed to restart gateway: {e}"),
                    }
                }
            }
        }
        Some(Commands::Status) => {
            smol::block_on(async_compat::Compat::new(async {
                let status = tgpi::install::get_status().await;
                println!("tgpi v{}", status.version);
                println!();
                match &status.config_path {
                    Some(p) => println!("Config: {}", p.display()),
                    None => println!("Config: not found"),
                }
                if let Some(svc) = &status.service {
                    println!("Platform: {}", svc.platform);
                    println!(
                        "Service: {}",
                        if svc.running {
                            "running"
                        } else if svc.installed {
                            "installed (stopped)"
                        } else {
                            "not installed"
                        }
                    );
                    if let Some(path) = &svc.unit_path {
                        println!("Unit: {}", path.display());
                    }
                }
                if let Some(ext) = &status.extension {
                    println!(
                        "Extension: {}",
                        if ext.installed { "installed" } else { "not installed" }
                    );
                    if let Some(path) = &ext.path {
                        println!("Extension path: {}", path.display());
                    }
                }
            }));
        }
    }

    Ok(())
}
