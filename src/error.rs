use std::fmt;

use stacked_errors::{Error, StackedErrorDowncast};

/// Every fallible operation uses stacked_errors so error reports carry the
/// conversion call sites and keep underlying library errors intact.
pub type Result<T> = stacked_errors::Result<T>;

/// Build a location-bearing error for a tgpi-owned failure message.
#[track_caller]
pub fn fail(message: impl Into<String>) -> Error {
    Error::from_err(message.into())
}

/// A Pi process failure; kept as a real type so callers can downcast to it.
#[derive(Debug)]
pub struct PiProcessError(pub String);

impl fmt::Display for PiProcessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "pi process error: {}", self.0)
    }
}

/// Build a location-bearing Pi process error.
#[track_caller]
pub fn pi_process(message: impl Into<String>) -> Error {
    Error::from_err(PiProcessError(message.into()))
}

/// A Pi session failure.
#[derive(Debug)]
pub struct PiSessionError(pub String);

impl fmt::Display for PiSessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "pi session error: {}", self.0)
    }
}

/// Build a location-bearing Pi session error.
#[track_caller]
pub fn pi_session(message: impl Into<String>) -> Error {
    Error::from_err(PiSessionError(message.into()))
}

/// Format an error for Telegram and the log: stacked_errors Display includes
/// every stack entry and its source location.
pub fn to_friendly_error(err: &Error) -> String {
    err.to_string().trim().to_string()
}

/// Whether the stack contains a Pi process error.
pub fn is_pi_process(err: &Error) -> bool {
    err.iter()
        .any(|item| item.downcast_ref::<PiProcessError>().is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_text_keeps_stacked_errors_locations() {
        let err = pi_process("boom");
        let text = to_friendly_error(&err);
        assert!(text.contains("pi process error: boom"), "{text}");
        assert!(text.contains("at src/error.rs"), "{text}");
        assert!(is_pi_process(&err));
        assert!(!is_pi_process(&fail("plain")));
    }
}
