use thiserror::Error;

/// Top-level error type for tgpi.
#[derive(Error, Debug)]
pub enum TgpiError {
    #[error("missing required environment variable: {0}")]
    MissingEnv(&'static str),

    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("invalid Telegram message text: {0}")]
    InvalidMessage(String),

    #[error("telegram error: {0}")]
    Telegram(String),

    #[error("pi session error: {0}")]
    PiSession(String),

    #[error("pi process error: {0}")]
    PiProcess(String),

    #[error("voice transcription error: {0}")]
    Voice(String),

    #[error("install error: {0}")]
    Install(String),

    #[error("state store error: {0}")]
    Store(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("reqwest error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("serde error: {0}")]
    Serde(#[from] serde_json::Error),
}

impl From<tgbot::api::ExecuteError> for TgpiError {
    fn from(err: tgbot::api::ExecuteError) -> Self {
        TgpiError::Telegram(format!("{err}"))
    }
}

pub type Result<T> = std::result::Result<T, TgpiError>;

/// Strip internal prefixes from error messages before showing to Telegram users.
pub fn to_friendly_error(err: &TgpiError) -> String {
    match err {
        TgpiError::MissingEnv(name) => {
            format!("Missing required setting: `{name}`. Check your `.env` file.")
        }
        TgpiError::InvalidConfig(msg) => format!("Configuration error: {msg}"),
        TgpiError::InvalidMessage(msg) => format!("Message validation error: {msg}"),
        TgpiError::Telegram(msg) => format!("Telegram error: {msg}"),
        TgpiError::PiSession(msg) => format!("Session error: {msg}"),
        TgpiError::PiProcess(msg) => format!("Pi process error: {msg}"),
        TgpiError::Voice(msg) => format!("Voice error: {msg}"),
        TgpiError::Install(msg) => format!("Install error: {msg}"),
        TgpiError::Store(msg) => format!("State storage error: {msg}"),
        TgpiError::Io(e) => format!("IO error: {e}"),
        TgpiError::Http(e) => format!("Network error: {e}"),
        TgpiError::Serde(e) => format!("Data format error: {e}"),
    }
}
