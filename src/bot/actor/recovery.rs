use std::future::Future;

use crate::bot::handler::HandlerState;
use crate::error::TgpiError;
use crate::pi::session::SessionContext;

pub const MAX_RPC_RESTARTS: u32 = 3;

#[derive(Debug)]
pub struct RestartFailure {
    pub attempts: u32,
    pub error: TgpiError,
}

impl std::fmt::Display for RestartFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "RPC restart failed after {} attempts: {}",
            self.attempts, self.error
        )
    }
}

pub async fn restart_with<F, Fut>(mut attempt: F) -> Result<(), RestartFailure>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<(), TgpiError>>,
{
    let mut last_error = None;
    for attempt_number in 1..=MAX_RPC_RESTARTS {
        match attempt(attempt_number).await {
            Ok(()) => return Ok(()),
            Err(error) => last_error = Some(error),
        }
    }
    Err(RestartFailure {
        attempts: MAX_RPC_RESTARTS,
        error: last_error.expect("at least one restart attempt"),
    })
}

/// Recreate the persistent RPC session, restoring its durable session path.
pub async fn restart(
    state: &HandlerState,
    ctx: &SessionContext,
) -> Result<(), RestartFailure> {
    restart_with(|_| {
        let state = state.clone();
        let ctx = ctx.clone();
        async move {
            state.sessions.remove(&ctx).await?;
            let session = state.sessions.get_or_create(&ctx).await?;
            session.is_running().await.map(drop)
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_stops_after_three_failures() {
        smol::block_on(async {
            let mut calls = 0;
            let result = restart_with(|_| {
                calls += 1;
                async { Err(TgpiError::PiProcess("boom".to_string())) }
            })
            .await;

            let failure = result.expect_err("restart must fail");
            assert_eq!(calls, 3);
            assert_eq!(failure.attempts, 3);
            assert_eq!(failure.error.to_string(), "pi process error: boom");
        });
    }

    #[test]
    fn restart_stops_immediately_after_success() {
        smol::block_on(async {
            let mut calls = 0;
            let result = restart_with(|attempt| {
                calls += 1;
                async move {
                    if attempt < 3 {
                        Err(TgpiError::PiProcess("boom".to_string()))
                    } else {
                        Ok(())
                    }
                }
            })
            .await;

            assert!(result.is_ok());
            assert_eq!(calls, 3);
        });
    }
}
