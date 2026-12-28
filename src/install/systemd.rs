use std::path::{Path, PathBuf};

use stacked_errors::StackableErr;

use crate::error::{Result, fail};

/// systemd service name for tgpi.
pub const SERVICE_NAME: &str = "tgpi";

/// Build a systemd user unit file for tgpi.
pub fn build_unit(tgpi_bin: &str, config_path: &str, log_dir: &Path) -> String {
    let out_log = log_dir.join("tgpi.out.log").display().to_string();
    let err_log = log_dir.join("tgpi.err.log").display().to_string();

    format!(
        r#"[Unit]
Description=tgpi — Telegram bridge for the Pi coding agent
After=network.target

[Service]
Type=simple
ExecStart={bin} start
Environment=TGPI_CONFIG={config}
Restart=on-failure
RestartSec=5
StandardOutput=append:{out_log}
StandardError=append:{err_log}

[Install]
WantedBy=default.target
"#,
        bin = tgpi_bin,
        config = config_path,
        out_log = out_log,
        err_log = err_log,
    )
}

/// Get the installed unit file path.
pub fn installed_unit_path() -> PathBuf {
    crate::paths::default_systemd_user_dir().join(format!("{SERVICE_NAME}.service"))
}

/// Install the systemd user service: write unit file, enable and start it.
pub fn install(tgpi_bin: &str, config_path: &str, log_dir: &Path) -> Result<()> {
    let unit_content = build_unit(tgpi_bin, config_path, log_dir);
    let unit_path = installed_unit_path();

    if let Some(parent) = unit_path.parent() {
        std::fs::create_dir_all(parent).stack_err("failed to create systemd user dir")?;
    }

    std::fs::write(&unit_path, unit_content).stack_err("failed to write unit file")?;

    // Reload, enable, and start
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();

    let status = std::process::Command::new("systemctl")
        .args([
            "--user",
            "enable",
            "--now",
            &format!("{SERVICE_NAME}.service"),
        ])
        .status()
        .stack_err("failed to run systemctl")?;

    if !status.success() {
        return Err(fail("systemctl enable --now failed"));
    }

    Ok(())
}

/// Uninstall the systemd user service: stop, disable, and remove unit file.
pub fn uninstall() -> Result<()> {
    let unit_path = installed_unit_path();

    if unit_path.exists() {
        let _ = std::process::Command::new("systemctl")
            .args([
                "--user",
                "disable",
                "--now",
                &format!("{SERVICE_NAME}.service"),
            ])
            .status();

        std::fs::remove_file(&unit_path).stack_err("failed to remove unit file")?;

        let _ = std::process::Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status();
    }

    Ok(())
}

/// Check if the service is currently active.
pub fn is_running() -> bool {
    let output = std::process::Command::new("systemctl")
        .args(["--user", "is-active", &format!("{SERVICE_NAME}.service")])
        .output();

    match output {
        Ok(out) => {
            let status = String::from_utf8_lossy(&out.stdout);
            status.trim() == "active"
        }
        Err(_) => false,
    }
}

/// Stop the service without removing the unit file.
pub fn stop() -> Result<()> {
    let unit_path = installed_unit_path();
    if !unit_path.exists() {
        return Err(fail("service not installed"));
    }

    let status = std::process::Command::new("systemctl")
        .args(["--user", "stop", &format!("{SERVICE_NAME}.service")])
        .status()
        .stack_err("failed to run systemctl")?;

    if !status.success() {
        return Err(fail("systemctl stop failed"));
    }

    Ok(())
}

/// Start the service without reinstalling.
pub fn start() -> Result<()> {
    let unit_path = installed_unit_path();
    if !unit_path.exists() {
        return Err(fail(
            "service not installed — run `tgpi gateway start` first",
        ));
    }

    let status = std::process::Command::new("systemctl")
        .args(["--user", "start", &format!("{SERVICE_NAME}.service")])
        .status()
        .stack_err("failed to run systemctl")?;

    if !status.success() {
        return Err(fail("systemctl start failed"));
    }

    Ok(())
}
