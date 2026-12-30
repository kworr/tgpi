use stacked_errors::StackableErr;
use std::path::{Path, PathBuf};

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

/// Load configuration from a TOML config file.
///
/// Resolution order for the config file:
///   1. Explicit `--config` path
///   2. `./tgpi.toml` in the current working directory
///   3. `~/.pi/tgpi/config.toml` (default)
///
/// All settings come from the TOML file; environment variables are not consulted.
pub fn load_config(config_path: Option<&Path>) -> Result<(TgpiConfig, Vec<String>)> {
    let mut warnings = Vec::new();
    let (toml_config, config_source) = load_toml_config(config_path, &mut warnings)?;

    let pi_timeout_secs = resolve_pi_timeout(&toml_config);
    let pi_compact_threshold_tokens = resolve_pi_compact_threshold(&toml_config);
    let telegram_bot_token = toml_config
        .telegram
        .bot_token
        .ok_or(fail("missing required field: telegram.bot_token"))
        .stack()?;

    let telegram_allowed_user_ids = if !toml_config.telegram.allowed_user_ids.is_empty() {
        toml_config.telegram.allowed_user_ids
    } else {
        return Err(fail("missing required field: telegram.allowed_user_ids"));
    };

    let workspace = toml_config
        .pi
        .workspace
        .or_else(|| {
            let docker_ws = PathBuf::from(paths::DOCKER_WORKSPACE_PATH);
            docker_ws.exists().then_some(docker_ws)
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

    let tool_verbosity = toml_config.pi.tool_verbosity.unwrap_or_default();
    let openai_api_key = toml_config.voice.openai_api_key;
    let sherpa_onnx_model_dir = toml_config.voice.sherpa_onnx_model_dir;
    let sherpa_onnx_num_threads = toml_config.voice.sherpa_onnx_num_threads.unwrap_or(2);
    let pi_session_path = toml_config.pi.session_path;
    let proxy = toml_config.proxy;
    let log_level = toml_config
        .log_level
        .unwrap_or_else(|| "info".to_string());
    let status_enabled = toml_config.status.enabled.unwrap_or(true);
    let status_update_every = toml_config
        .status
        .update_every
        .unwrap_or(DEFAULT_STATUS_UPDATE_EVERY);
    let status_pin = toml_config.status.pin.unwrap_or(true);
    let session_retention_days = toml_config
        .state
        .retention_days
        .unwrap_or(DEFAULT_SESSION_RETENTION_DAYS);

    Ok((
        TgpiConfig {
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
        },
        warnings,
    ))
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
fn load_toml_config(
    config_path: Option<&Path>,
    warnings: &mut Vec<String>,
) -> Result<(TomlConfig, ConfigSource)> {
    let config_path = resolve_toml_path(config_path, warnings);

    match config_path {
        Some(path) => {
            let content = std::fs::read_to_string(&path)
                .stack_err(format!("failed to read config file {}", path.display()))?;
            let config: TomlConfig = toml::from_str(&content)
                .stack_err(format!("failed to parse config file {}", path.display()))?;
            Ok((config, ConfigSource::Toml(path)))
        }
        None => Ok((TomlConfig::default(), ConfigSource::Missing)),
    }
}

/// Resolve which TOML config file to use.
fn resolve_toml_path(
    config_path: Option<&Path>,
    warnings: &mut Vec<String>,
) -> Option<PathBuf> {
    // 1. Explicit `--config` path.
    if let Some(path) = config_path {
        return Some(path.to_path_buf());
    }

    // 2. ./tgpi.toml in cwd.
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

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_config_path_is_loaded() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let path = dir.path().join("custom.toml");
        let workspace = dir.path().join("workspace");
        std::fs::write(
            &path,
            format!(
                r#"
proxy = "http://127.0.0.1:7890"
log_level = "debug"

[telegram]
bot_token = "test-token"
allowed_user_ids = [123, 456]

[pi]
workspace = "{}"
session_path = "{}"
tool_verbosity = "all"
timeout_secs = 900
compact_threshold_tokens = 250000

[voice]
openai_api_key = "key"
sherpa_onnx_model_dir = "{}"
sherpa_onnx_num_threads = 4

[status]
enabled = false
update_every = 3
pin = false

[state]
retention_days = 30
"#,
                workspace.display(),
                dir.path().join("bootstrap.jsonl").display(),
                dir.path().join("sherpa").display()
            ),
        )
        .expect("write config");

        let (config, warnings) = load_config(Some(&path)).expect("config");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(config.telegram_bot_token, "test-token");
        assert_eq!(config.telegram_allowed_user_ids, vec![123, 456]);
        assert_eq!(config.workspace, workspace);
        assert_eq!(config.pi_session_path, Some(dir.path().join("bootstrap.jsonl")));
        assert_eq!(config.tool_verbosity, ToolVerbosity::All);
        assert_eq!(config.pi_timeout_secs, 900);
        assert_eq!(config.pi_compact_threshold_tokens, 250_000);
        assert_eq!(config.openai_api_key.as_deref(), Some("key"));
        assert_eq!(config.sherpa_onnx_model_dir, Some(dir.path().join("sherpa")));
        assert_eq!(config.sherpa_onnx_num_threads, 4);
        assert_eq!(config.proxy.as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(config.log_level, "debug");
        assert!(!config.status_enabled);
        assert_eq!(config.status_update_every, 3);
        assert!(!config.status_pin);
        assert_eq!(config.session_retention_days, 30);
        assert!(matches!(config.config_source, ConfigSource::Toml(ref p) if p == &path));
    }

    #[test]
    fn missing_explicit_config_path_is_an_error() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let path = dir.path().join("missing.toml");
        let error = load_config(Some(&path)).expect_err("missing config");
        assert!(error.to_string().contains("failed to read config file"), "{error}");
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
