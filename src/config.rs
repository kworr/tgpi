use stacked_errors::StackableErr;
use std::path::PathBuf;

use log::debug;
use serde::Deserialize;

use crate::error::{Result, fail};
use crate::paths;

// ─── Tool Verbosity ──────────────────────────────────────────────────────────

/// Tool output verbosity level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolVerbosity {
    All,
    #[default]
    Summary,
    ErrorsOnly,
    None,
}

impl ToolVerbosity {
    pub fn from_str_loose(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "all" => Self::All,
            "summary" => Self::Summary,
            "errors-only" | "errors_only" | "errorsonly" => Self::ErrorsOnly,
            "none" => Self::None,
            _ => Self::Summary,
        }
    }
}

impl std::fmt::Display for ToolVerbosity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::All => write!(f, "all"),
            Self::Summary => write!(f, "summary"),
            Self::ErrorsOnly => write!(f, "errors-only"),
            Self::None => write!(f, "none"),
        }
    }
}

// ─── TOML Config Structures ──────────────────────────────────────────────────

/// Top-level TOML config file structure.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct TomlConfig {
    pub telegram: TelegramSection,
    pub pi: PiSection,
    pub voice: VoiceSection,
    pub status: StatusSection,
    pub state: StateSection,
    pub proxy: Option<String>,
    pub log_level: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct TelegramSection {
    pub bot_token: Option<String>,
    pub allowed_user_ids: Vec<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PiSection {
    pub workspace: Option<PathBuf>,
    pub session_path: Option<PathBuf>,
    pub tool_verbosity: Option<ToolVerbosity>,
    pub timeout_secs: Option<u64>,
    /// Context tokens above which a finished turn compacts the session. 0 disables it.
    pub compact_threshold_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct VoiceSection {
    pub openai_api_key: Option<String>,
    pub sherpa_onnx_model_dir: Option<PathBuf>,
    pub sherpa_onnx_num_threads: Option<u32>,
}

/// Retention of the durable state.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct StateSection {
    /// Forget sessions unused for this many days, files included. 0 keeps them.
    pub retention_days: Option<u32>,
}

/// The pinned status message each chat keeps on top.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct StatusSection {
    pub enabled: Option<bool>,
    /// Deprecated compatibility setting; refreshes follow Pi LLM events.
    pub update_every: Option<u64>,
    /// Pin the status message on creation.
    pub pin: Option<bool>,
}

// ─── Resolved Config ─────────────────────────────────────────────────────────

/// Where the config file was found.
#[derive(Debug, Clone)]
pub enum ConfigSource {
    Toml(PathBuf),
    EnvOnly,
    Missing,
}

/// Fully resolved tgpi configuration.
#[derive(Debug, Clone)]
pub struct TgpiConfig {
    pub telegram_bot_token: String,
    pub telegram_allowed_user_ids: Vec<u64>,
    pub workspace: PathBuf,
    pub proxy: Option<String>,
    pub log_level: String,
    pub tool_verbosity: ToolVerbosity,
    pub openai_api_key: Option<String>,
    pub sherpa_onnx_model_dir: Option<PathBuf>,
    pub sherpa_onnx_num_threads: u32,
    pub pi_session_path: Option<PathBuf>,
    /// How long one pi turn may run before tgpi kills it.
    pub pi_timeout_secs: u64,
    /// Context tokens above which tgpi compacts the session after a turn. 0 disables it.
    pub pi_compact_threshold_tokens: u64,
    /// Keep a status message per chat, mirroring pi's status line.
    pub status_enabled: bool,
    /// Deprecated compatibility setting; refreshes follow Pi LLM events.
    pub status_update_every: u64,
    /// Pin the status message when it is created.
    pub status_pin: bool,
    /// Days after which an unused, unbound session is forgotten. 0 keeps it.
    pub session_retention_days: u32,
    pub config_source: ConfigSource,
}

impl TgpiConfig {
    /// Whether a given Telegram user ID is allowed.
    pub fn is_allowed_user(&self, user_id: u64) -> bool {
        self.telegram_allowed_user_ids.contains(&user_id)
    }
}

// ─── Config Loading ──────────────────────────────────────────────────────────

/// Load configuration from a TOML config file with optional env var overrides.
///
/// Resolution order for config file:
///   1. `TGPI_CONFIG` env var (explicit path to `.toml` file)
///   2. `./tgpi.toml` in current working directory
///   3. `~/.pi/tgpi/config.toml` (default)
///
/// After loading the TOML file, specific fields can be overridden by env vars.
pub fn load_config() -> Result<(TgpiConfig, Vec<String>)> {
    let mut warnings = Vec::new();
    let (toml_config, config_source) = load_toml_config(&mut warnings)?;

    // Build resolved config, with env vars overriding TOML values
    let raw_timeout = env_override("PI_TIMEOUT_SECS", &mut warnings);
    let pi_timeout_secs = parse_env("PI_TIMEOUT_SECS", raw_timeout, &mut warnings)
        .unwrap_or_else(|| resolve_pi_timeout(&toml_config));
    let raw_compact = env_override("PI_COMPACT_THRESHOLD_TOKENS", &mut warnings);
    let pi_compact_threshold_tokens = parse_env(
        "PI_COMPACT_THRESHOLD_TOKENS",
        raw_compact,
        &mut warnings,
    )
    .unwrap_or_else(|| resolve_pi_compact_threshold(&toml_config));
    let telegram_bot_token = env_override("TELEGRAM_BOT_TOKEN", &mut warnings)
        .or(toml_config.telegram.bot_token)
        .ok_or(fail("missing required field: telegram.bot_token"))
        .stack()?;

    let telegram_allowed_user_ids = {
        let raw = env_override("TELEGRAM_ALLOWED_USER_IDS", &mut warnings);
        if let Some(raw) = raw {
            parse_allowed_user_ids(&raw)?
        } else if !toml_config.telegram.allowed_user_ids.is_empty() {
            toml_config.telegram.allowed_user_ids
        } else {
            return Err(fail("missing required field: telegram.allowed_user_ids"));
        }
    };

    let workspace = env_override("TGPI_WORKSPACE", &mut warnings)
        .map(PathBuf::from)
        .or(toml_config.pi.workspace)
        .or_else(|| {
            let docker_ws = PathBuf::from(paths::DOCKER_WORKSPACE_PATH);
            if docker_ws.exists() {
                Some(docker_ws)
            } else {
                None
            }
        })
        .or_else(|| match std::env::current_dir() {
            Ok(dir) => Some(dir),
            Err(error) => {
                warnings.push(format!(
                    "cannot determine current directory for workspace: error={error}"
                ));
                None
            }
        })
        .unwrap_or_else(|| PathBuf::from("."));


    let tool_verbosity = env_override("TOOL_VERBOSITY", &mut warnings)
        .map(|s| ToolVerbosity::from_str_loose(&s))
        .or(toml_config.pi.tool_verbosity)
        .unwrap_or_default();

    let openai_api_key = env_override("OPENAI_API_KEY", &mut warnings)
        .or(toml_config.voice.openai_api_key);

    let sherpa_onnx_model_dir = env_override("SHERPA_ONNX_MODEL_DIR", &mut warnings)
        .map(PathBuf::from)
        .or(toml_config.voice.sherpa_onnx_model_dir);

    let raw_sherpa_threads = env_override("SHERPA_ONNX_NUM_THREADS", &mut warnings);
    let sherpa_onnx_num_threads = parse_env(
        "SHERPA_ONNX_NUM_THREADS",
        raw_sherpa_threads,
        &mut warnings,
    )
    .or(toml_config.voice.sherpa_onnx_num_threads)
    .unwrap_or(2);

    let pi_session_path = env_override("PI_SESSION_PATH", &mut warnings)
        .map(PathBuf::from)
        .or(toml_config.pi.session_path);

    let proxy = env_override("HTTP_PROXY", &mut warnings)
        .or(env_override("HTTPS_PROXY", &mut warnings))
        .or(env_override("ALL_PROXY", &mut warnings))
        .or(toml_config.proxy);

    let log_level = env_override("RUST_LOG", &mut warnings)
        .or(toml_config.log_level)
        .unwrap_or_else(|| "info".to_string());

    let status_enabled = env_bool("TGPI_STATUS_ENABLED", &mut warnings)
        .or(toml_config.status.enabled)
        .unwrap_or(true);

    let raw_status_every = env_override("TGPI_STATUS_EVERY", &mut warnings);
    let status_update_every = parse_env(
        "TGPI_STATUS_EVERY",
        raw_status_every,
        &mut warnings,
    )
    .or(toml_config.status.update_every)
    .unwrap_or(DEFAULT_STATUS_UPDATE_EVERY);

    let status_pin = env_bool("TGPI_STATUS_PIN", &mut warnings)
        .or(toml_config.status.pin)
        .unwrap_or(true);

    let raw_retention = env_override("TGPI_SESSION_RETENTION_DAYS", &mut warnings);
    let session_retention_days = parse_env(
        "TGPI_SESSION_RETENTION_DAYS",
        raw_retention,
        &mut warnings,
    )
    .or(toml_config.state.retention_days)
    .unwrap_or(DEFAULT_SESSION_RETENTION_DAYS);

    Ok((TgpiConfig {
        telegram_bot_token,
        telegram_allowed_user_ids,
        workspace,
        proxy,
        log_level,
        tool_verbosity,
        openai_api_key,
        sherpa_onnx_model_dir,
        sherpa_onnx_num_threads,
        pi_session_path,
        pi_timeout_secs,
        pi_compact_threshold_tokens,
        status_enabled,
        status_update_every,
        status_pin,
        session_retention_days,
        config_source,
    }, warnings))
}

/// Tool steps between two status updates when the config does not say.
pub const DEFAULT_STATUS_UPDATE_EVERY: u64 = 8;

/// Unused, unbound sessions age out after a year unless the config says otherwise.
pub const DEFAULT_SESSION_RETENTION_DAYS: u32 = 365;

/// Timeout for one pi turn, from `[pi] timeout_secs`; thirty minutes otherwise.
fn resolve_pi_timeout(toml_config: &TomlConfig) -> u64 {
    toml_config.pi.timeout_secs.unwrap_or(1800)
}

/// Context tokens above which a finished turn compacts the session.
pub const DEFAULT_PI_COMPACT_THRESHOLD_TOKENS: u64 = 400_000;

/// Low compaction threshold, from `[pi] compact_threshold_tokens`; 400k otherwise.
fn resolve_pi_compact_threshold(toml_config: &TomlConfig) -> u64 {
    toml_config
        .pi
        .compact_threshold_tokens
        .unwrap_or(DEFAULT_PI_COMPACT_THRESHOLD_TOKENS)
}

// ─── TOML File Resolution ────────────────────────────────────────────────────

/// Find and parse the TOML config file.
fn load_toml_config(warnings: &mut Vec<String>) -> Result<(TomlConfig, ConfigSource)> {
    let config_path = resolve_toml_path(warnings);

    match config_path {
        Some(path) => {
            let content = std::fs::read_to_string(&path)
                .stack_err(format!("failed to read config file {}", path.display()))?;
            let config: TomlConfig = toml::from_str(&content)
                .stack_err(format!("failed to parse config file {}", path.display()))?;
            Ok((config, ConfigSource::Toml(path)))
        }
        None => {
            // No TOML file found — try .env as legacy fallback
            if let Err(error) = dotenvy::dotenv() {
                debug!("no .env fallback loaded: error={error}");
            }
            Ok((TomlConfig::default(), ConfigSource::Missing))
        }
    }
}

/// Resolve which TOML config file to use.
fn resolve_toml_path(warnings: &mut Vec<String>) -> Option<PathBuf> {
    // 1. Explicit env var
    match std::env::var("TGPI_CONFIG") {
        Ok(explicit) if !explicit.trim().is_empty() => {
            let p = paths::resolve_from_cwd(&explicit);
            if p.exists() {
                return Some(p);
            }
        }
        Ok(_) => {}
        Err(std::env::VarError::NotPresent) => {}
        Err(error) => warnings.push(invalid_env_warning("TGPI_CONFIG", error)),
    }

    // 2. ./tgpi.toml in cwd
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            warnings.push(format!(
                "cannot determine current directory for tgpi.toml: error={error}"
            ));
            PathBuf::new()
        }
    };
    let cwd_toml = cwd.join("tgpi.toml");
    if cwd_toml.exists() {
        return Some(cwd_toml);
    }

    // 3. ~/.pi/tgpi/config.toml
    let default = paths::default_config_path();
    if default.exists() {
        return Some(default);
    }

    None
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

/// Read an optional environment variable, returning None for empty/whitespace.
fn env_override(name: &str, warnings: &mut Vec<String>) -> Option<String> {
    match std::env::var(name) {
        Ok(value) => {
            let value = value.trim().to_string();
            (!value.is_empty()).then_some(value)
        }
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => {
            warnings.push(invalid_env_warning(name, error));
            None
        }
    }
}

fn invalid_env_warning(name: &str, error: std::env::VarError) -> String {
    match error {
        std::env::VarError::NotUnicode(_) => format!(
            "ignoring invalid environment variable {name}: value is not valid UTF-8"
        ),
        error => format!("ignoring invalid environment variable {name}: error={error}"),
    }
}

fn parse_env<T: std::str::FromStr>(
    name: &str,
    raw: Option<String>,
    warnings: &mut Vec<String>,
) -> Option<T> {
    let raw = raw?;
    match raw.parse() {
        Ok(value) => Some(value),
        Err(_) => {
            warnings.push(format!("ignoring invalid {name} value: {raw}"));
            None
        }
    }
}

/// Read an optional boolean environment variable.
fn env_bool(name: &str, warnings: &mut Vec<String>) -> Option<bool> {
    let raw = env_override(name, warnings)?;
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => {
            warnings.push(format!("ignoring invalid {name} boolean value: {raw}"));
            None
        }
    }
}

/// Parse comma-separated Telegram user IDs.
fn parse_allowed_user_ids(raw: &str) -> Result<Vec<u64>> {
    raw.split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse::<u64>()
                .stack_err(format!("invalid Telegram user id: {s}"))
        })
        .collect()
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_unicode_env_warning_does_not_include_the_value() {
        let warning = invalid_env_warning(
            "OPENAI_API_KEY",
            std::env::VarError::NotUnicode(std::ffi::OsString::from("sk-secret")),
        );
        assert!(warning.contains("OPENAI_API_KEY"), "{warning}");
        assert!(warning.contains("not valid UTF-8"), "{warning}");
        assert!(!warning.contains("sk-secret"), "{warning}");
    }

    #[test]
    fn invalid_env_value_is_collected_as_warning() {
        let mut warnings = Vec::new();
        let parsed: Option<u64> = parse_env(
            "PI_TIMEOUT_SECS",
            Some("invalid".to_string()),
            &mut warnings,
        );
        assert_eq!(parsed, None);
        assert_eq!(
            warnings,
            vec!["ignoring invalid PI_TIMEOUT_SECS value: invalid"]
        );
    }

    #[test]
    fn test_parse_allowed_user_ids() {
        let ids = parse_allowed_user_ids("123, 456,789").unwrap();
        assert_eq!(ids, vec![123, 456, 789]);
    }

    #[test]
    fn test_parse_allowed_user_ids_empty() {
        let ids = parse_allowed_user_ids("").unwrap();
        assert!(ids.is_empty());
    }

    #[test]
    fn test_parse_allowed_user_ids_invalid() {
        assert!(parse_allowed_user_ids("abc").is_err());
    }

    #[test]
    fn test_tool_verbosity_from_str() {
        assert_eq!(ToolVerbosity::from_str_loose("all"), ToolVerbosity::All);
        assert_eq!(ToolVerbosity::from_str_loose("SUMMARY"), ToolVerbosity::Summary);
        assert_eq!(ToolVerbosity::from_str_loose("errors-only"), ToolVerbosity::ErrorsOnly);
        assert_eq!(ToolVerbosity::from_str_loose("none"), ToolVerbosity::None);
        assert_eq!(ToolVerbosity::from_str_loose("garbage"), ToolVerbosity::Summary);
    }

    #[test]
    fn test_toml_parse_timeout() {
        let toml_str = r#"
[pi]
timeout_secs = 900
"#;
        let config: TomlConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.pi.timeout_secs, Some(900));
    }

    #[test]
    fn test_toml_parse_compact_threshold() {
        let toml_str = r#"
[pi]
compact_threshold_tokens = 250000
"#;
        let config: TomlConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.pi.compact_threshold_tokens, Some(250_000));
        assert_eq!(resolve_pi_compact_threshold(&config), 250_000);
    }

    #[test]
    fn test_compact_threshold_defaults_to_400k() {
        let config: TomlConfig = toml::from_str("").unwrap();
        assert_eq!(config.pi.compact_threshold_tokens, None);
        assert_eq!(
            resolve_pi_compact_threshold(&config),
            DEFAULT_PI_COMPACT_THRESHOLD_TOKENS
        );
        assert_eq!(DEFAULT_PI_COMPACT_THRESHOLD_TOKENS, 400_000);
    }

    #[test]
    fn test_timeout_defaults_to_thirty_minutes() {
        let config: TomlConfig = toml::from_str("").unwrap();
        assert_eq!(config.pi.timeout_secs, None);
        let resolved = resolve_pi_timeout(&config);
        assert_eq!(resolved, 1800);
    }

    #[test]
    fn test_toml_parse() {
        let toml_str = r#"
[telegram]
bot_token = "test-token"
allowed_user_ids = [123, 456]

[pi]
model = "test-model"
tool_verbosity = "all"
"#;
        let config: TomlConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.telegram.bot_token.as_deref(), Some("test-token"));
        assert_eq!(config.telegram.allowed_user_ids, vec![123, 456]);
        // Legacy pi.model is ignored; Pi global settings own the default model.
        assert_eq!(config.pi.tool_verbosity, Some(ToolVerbosity::All));
    }

    #[test]
    fn test_toml_parse_defaults() {
        let toml_str = r#"
[telegram]
bot_token = "test-token"
"#;
        let config: TomlConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.telegram.bot_token.as_deref(), Some("test-token"));
        assert!(config.telegram.allowed_user_ids.is_empty());
        assert!(config.pi.tool_verbosity.is_none());
    }

    #[test]
    fn test_toml_parse_empty() {
        let config: TomlConfig = toml::from_str("").unwrap();
        assert!(config.telegram.bot_token.is_none());
        assert!(config.telegram.allowed_user_ids.is_empty());
    }

    #[test]
    fn test_toml_parse_status_section() {
        let config: TomlConfig = toml::from_str(
            r#"
[status]
enabled = false
update_every = 3
pin = false
"#,
        )
        .unwrap();
        assert_eq!(config.status.enabled, Some(false));
        assert_eq!(config.status.update_every, Some(3));
        assert_eq!(config.status.pin, Some(false));
    }

    #[test]
    fn test_status_defaults() {
        let config: TomlConfig = toml::from_str("").unwrap();
        assert_eq!(config.status.enabled, None);
        assert_eq!(config.status.update_every, None);
        assert_eq!(config.status.pin, None);
        assert_eq!(DEFAULT_STATUS_UPDATE_EVERY, 8);
    }
}
