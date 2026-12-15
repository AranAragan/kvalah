#![forbid(unsafe_code)]

pub mod assets;
pub mod engine;
pub mod gguf;
pub mod hybrid;
pub mod inventory;
pub mod lan;
pub mod peer;
pub mod peer_proxy;
pub mod placement;
pub mod pool;
pub mod provider;
pub mod routing;

use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_RESPONSE_MINUTES: u32 = 10;
pub const MAX_RESPONSE_MINUTES: u32 = 1440;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Failure {
    InvalidSettings,
    ModelCancelled,
    ModelTimeout,
    ModelConnectionLost,
    ModelProviderError,
    ModelStreamInterrupted,
    ModelOutputLimit,
    InvalidModelRequest,
}

pub struct Invocation {
    end: Instant,
    cancel: CancellationToken,
}

impl Invocation {
    pub fn new(minutes: u32, cancel: CancellationToken) -> Result<Self, Failure> {
        if !(1..=MAX_RESPONSE_MINUTES).contains(&minutes) {
            return Err(Failure::InvalidSettings);
        }
        Ok(Self::with_window(
            Duration::from_secs(u64::from(minutes) * 60),
            cancel,
        ))
    }

    fn with_window(window: Duration, cancel: CancellationToken) -> Self {
        Self {
            end: Instant::now() + window,
            cancel,
        }
    }

    pub fn remaining(&self) -> Duration {
        self.end.saturating_duration_since(Instant::now())
    }

    pub async fn wait<T>(&self, work: impl Future<Output = T>) -> Result<T, Failure> {
        if self.cancel.is_cancelled() {
            return Err(Failure::ModelCancelled);
        }
        if self.remaining().is_zero() {
            return Err(Failure::ModelTimeout);
        }
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(Failure::ModelCancelled),
            () = tokio::time::sleep_until(self.end) => Err(Failure::ModelTimeout),
            result = work => Ok(result),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::{pending, ready};
    use tokio::time::advance;

    #[tokio::test(start_paused = true)]
    async fn frames_retries_and_independent_invocations_use_their_original_budgets() {
        let cancel = CancellationToken::new();
        assert!(Invocation::new(0, cancel.clone()).is_err());
        assert!(Invocation::new(MAX_RESPONSE_MINUTES + 1, cancel.clone()).is_err());
        let previous = Invocation::new(DEFAULT_RESPONSE_MINUTES, cancel.clone()).unwrap();
        let active = Invocation::new(30, cancel.clone()).unwrap();
        advance(Duration::from_secs(12 * 60)).await;
        assert_eq!(previous.wait(ready(())).await, Err(Failure::ModelTimeout));
        assert_eq!(active.wait(ready("first token")).await, Ok("first token"));
        let next = Invocation::new(10, cancel.clone()).unwrap();
        advance(Duration::from_secs(9 * 60)).await;
        assert_eq!(active.remaining(), Duration::from_secs(9 * 60));
        assert_eq!(next.remaining(), Duration::from_secs(60));
        assert_eq!(active.wait(ready("retry")).await, Ok("retry"));
        assert_eq!(
            active.wait(pending::<()>()).await,
            Err(Failure::ModelTimeout)
        );
        cancel.cancel();
        assert_eq!(active.wait(ready(())).await, Err(Failure::ModelCancelled));
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_interrupts_a_pending_frame_immediately() {
        let token = CancellationToken::new();
        let active = Invocation::new(30, token.clone()).unwrap();
        let start = Instant::now();
        let task = tokio::spawn(async move { active.wait(pending::<()>()).await });
        tokio::task::yield_now().await;
        token.cancel();
        assert_eq!(task.await.unwrap(), Err(Failure::ModelCancelled));
        assert_eq!(Instant::now(), start);
    }
}
