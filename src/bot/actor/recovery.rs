use std::future::Future;

use crate::bot::handler::HandlerState;
use crate::error::Result;
use crate::pi::session::SessionContext;

pub const MAX_RPC_RESTARTS: u32 = 3;

pub async fn restart_with<F, Fut>(mut attempt: F) -> Result<()>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let mut last_error = None;
    for attempt_number in 1..=MAX_RPC_RESTARTS {
        match attempt(attempt_number).await {
            Ok(()) => return Ok(()),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error
        .expect("at least one restart attempt")
        .add_err(format!(
            "RPC restart failed after {MAX_RPC_RESTARTS} attempts"
        )))
}

/// Recreate the persistent RPC session, restoring its durable session path.
pub async fn restart(state: &HandlerState, ctx: &SessionContext) -> Result<()> {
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
    use crate::error::pi_process;

    #[test]
    fn restart_stops_after_three_failures() {
        smol::block_on(async {
            let mut calls = 0;
            let result = restart_with(|_| {
                calls += 1;
                async { Err(pi_process("boom")) }
            })
            .await;

            let failure = result.expect_err("restart must fail");
            assert_eq!(calls, 3);
            let message = failure.to_string();
            assert!(message.contains("RPC restart failed after 3 attempts"));
            assert!(message.contains("pi process error: boom"));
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
                        Err(pi_process("boom"))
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
