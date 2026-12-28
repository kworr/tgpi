pub mod launchd;
pub mod platform;

use crate::error::{Result, fail};
use crate::install::platform::{ExtensionStatus, ServiceStatus, TgpiStatus};

fn require_macos() -> Result<()> {
    if platform::detect_platform().is_some() {
        Ok(())
    } else {
        Err(fail("unsupported platform — only macOS is supported"))
    }
}

/// Install and start the gateway service.
pub fn gateway_install(tgpi_bin: &str, config_path: &str, log_dir: &std::path::Path) -> Result<()> {
    require_macos()?;
    launchd::install(tgpi_bin, config_path, log_dir)
}

/// Stop the gateway service.
pub fn gateway_stop() -> Result<()> {
    require_macos()?;
    launchd::stop()
}

/// Start the gateway service (without reinstalling).
pub fn gateway_start() -> Result<()> {
    require_macos()?;
    launchd::start()
}

/// Uninstall the gateway service.
pub fn gateway_uninstall() -> Result<()> {
    require_macos()?;
    launchd::uninstall()
}

/// Check if the gateway service is currently running.
pub fn gateway_is_running() -> bool {
    platform::detect_platform().is_some() && launchd::is_running()
}

/// Get the current tgpi installation status.
pub async fn get_status() -> TgpiStatus {
    let version = crate::version::VERSION.to_string();
    let config_path = crate::paths::default_config_path();
    let config_path = if config_path.exists() {
        Some(config_path)
    } else {
        None
    };

    let service = platform::detect_platform().map(|platform| {
        let path = launchd::installed_plist_path();
        let installed = path.exists();

        // TODO: Check if service is actually running
        ServiceStatus {
            installed,
            running: false,
            platform,
            unit_path: Some(path),
        }
    });

    // Check extension status
    let extension = check_extension_status();

    TgpiStatus {
        version,
        config_path,
        service,
        extension,
    }
}

/// Check if the Pi handoff extension is installed.
fn check_extension_status() -> Option<ExtensionStatus> {
    // Look for the extension in common locations
    let pi_ext_dir = crate::paths::home_dir()
        .join(".pi")
        .join("agent")
        .join("extensions");

    let ext_file = pi_ext_dir.join("tgpi-handoff.ts");

    if ext_file.exists() {
        Some(ExtensionStatus {
            installed: true,
            path: Some(ext_file),
            method: Some("file"),
        })
    } else {
        Some(ExtensionStatus {
            installed: false,
            path: None,
            method: None,
        })
    }
}
