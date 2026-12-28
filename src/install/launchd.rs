use std::path::{Path, PathBuf};

use log::warn;
use stacked_errors::StackableErr;

use crate::error::{Result, fail};

/// launchd label for tgpi.
pub const LABEL: &str = "com.tgpi";

/// Build a launchd plist for tgpi.
pub fn build_plist(tgpi_bin: &str, config_path: &str, log_dir: &Path) -> String {
    let out_log = log_dir.join("tgpi.out.log").display().to_string();
    let err_log = log_dir.join("tgpi.err.log").display().to_string();

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{bin}</string>
        <string>start</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>TGPI_CONFIG</key>
        <string>{config}</string>
        <key>PATH</key>
        <string>{path}</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>StandardOutPath</key>
    <string>{out_log}</string>
    <key>StandardErrorPath</key>
    <string>{err_log}</string>
</dict>
</plist>
"#,
        label = LABEL,
        bin = tgpi_bin,
        config = config_path,
        path = std::env::var("PATH").unwrap_or_else(|error| {
            warn!("cannot read PATH for launchd plist: error={error}");
            String::new()
        }),
        out_log = out_log,
        err_log = err_log,
    )
}

/// Get the installed plist path.
pub fn installed_plist_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| {
            warn!("cannot determine home directory for launchd plist path");
            PathBuf::from(".")
        })
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

/// Install the launchd agent: write plist and load it.
pub fn install(tgpi_bin: &str, config_path: &str, log_dir: &Path) -> Result<()> {
    let plist_content = build_plist(tgpi_bin, config_path, log_dir);
    let plist_path = installed_plist_path();

    std::fs::create_dir_all(log_dir).stack_err("failed to create log dir")?;

    // Ensure parent directory exists
    if let Some(parent) = plist_path.parent() {
        std::fs::create_dir_all(parent).stack_err("failed to create LaunchAgents dir")?;
    }

    std::fs::write(&plist_path, plist_content).stack_err("failed to write plist")?;

    // Load the agent
    let status = std::process::Command::new("launchctl")
        .args(["load", "-w"])
        .arg(&plist_path)
        .status()
        .stack_err("failed to run launchctl")?;

    if !status.success() {
        return Err(fail("launchctl load failed"));
    }

    Ok(())
}

/// Uninstall the launchd agent: unload and remove plist.
pub fn uninstall() -> Result<()> {
    let plist_path = installed_plist_path();

    if plist_path.exists() {
        let status = std::process::Command::new("launchctl")
            .args(["unload", "-w"])
            .arg(&plist_path)
            .status()
            .stack_err("failed to run launchctl")?;
        if !status.success() {
            warn!(
                "launchctl unload failed while uninstalling: path={} status={status}",
                plist_path.display()
            );
        }

        std::fs::remove_file(&plist_path).stack_err("failed to remove plist")?;
    }

    Ok(())
}

/// Check if the agent is currently loaded.
pub fn is_running() -> bool {
    let output = std::process::Command::new("launchctl")
        .args(["list"])
        .arg(LABEL)
        .output();

    match output {
        Ok(out) => out.status.success(),
        Err(error) => {
            warn!("cannot query launchd service state: error={error}");
            false
        }
    }
}

/// Stop the agent (unload without removing the plist).
pub fn stop() -> Result<()> {
    let plist_path = installed_plist_path();
    if !plist_path.exists() {
        return Err(fail("service not installed"));
    }

    let status = std::process::Command::new("launchctl")
        .args(["unload", "-w"])
        .arg(&plist_path)
        .status()
        .stack_err("failed to run launchctl")?;

    if !status.success() {
        return Err(fail("launchctl unload failed"));
    }

    Ok(())
}

/// Start the agent (load without reinstalling).
pub fn start() -> Result<()> {
    let plist_path = installed_plist_path();
    if !plist_path.exists() {
        return Err(fail(
            "service not installed — run `tgpi gateway start` first",
        ));
    }

    let status = std::process::Command::new("launchctl")
        .args(["load", "-w"])
        .arg(&plist_path)
        .status()
        .stack_err("failed to run launchctl")?;

    if !status.success() {
        return Err(fail("launchctl load failed"));
    }

    Ok(())
}
