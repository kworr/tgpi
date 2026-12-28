use std::path::PathBuf;

/// Docker workspace mount path.
pub const DOCKER_WORKSPACE_PATH: &str = "/workspace";

/// Get the user's home directory.
pub fn home_dir() -> PathBuf {
    dirs::home_dir().expect("could not determine home directory")
}

/// Expand `~` at the start of a path.
pub fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        home_dir().join(rest)
    } else if path == "~" {
        home_dir()
    } else {
        PathBuf::from(path)
    }
}

/// Resolve a path relative to cwd.
pub fn resolve_from_cwd(path: &str) -> PathBuf {
    let p = PathBuf::from(path);
    if p.is_absolute() {
        p
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(p),
            Err(error) => {
                log::warn!("cannot determine current directory for path: path={path} error={error}");
                PathBuf::from(".").join(p)
            }
        }
    }
}

/// Default tgpi config directory: `~/.pi/tgpi/`
pub fn default_config_dir() -> PathBuf {
    home_dir().join(".pi").join("tgpi")
}

/// Default config file path: `~/.pi/tgpi/config.toml`
pub fn default_config_path() -> PathBuf {
    default_config_dir().join("config.toml")
}

/// Default log directory: `~/Library/Logs/tgpi/`.
pub fn default_log_dir() -> PathBuf {
    home_dir().join("Library").join("Logs").join("tgpi")
}
