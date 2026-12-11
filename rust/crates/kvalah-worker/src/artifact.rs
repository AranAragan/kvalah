use crate::{Result, Worker, WorkerError, failure, wall_ms};
use kvalah_core::{ErrorCode, Timestamp};
use kvalah_protocol::hash::sha256;
use kvalah_storage::{Artifact, StreamLayout};
use kvalah_transport::{CancellationToken, Diagnostic, TransportError};
use std::{fs::File, future::Future, io::Read, sync::Arc, time::Duration};
use tokio::time::{Instant, sleep_until};

#[cfg(test)]
mod http_tests;

pub(super) fn wire_error(error: WorkerError) -> TransportError {
    match error {
        WorkerError::Transport(error) => error,
        other => TransportError::new(Diagnostic::Unknown, other.code()),
    }
}

pub(super) async fn with_live_authority<T>(
    authority: &impl Fn() -> Result<Duration>,
    transfer: impl Future<Output = std::result::Result<T, TransportError>>,
) -> Result<T> {
    let expiry = async {
        loop {
            let now = Instant::now();
            let remaining = authority()?;
            if remaining.is_zero() {
                return Err(failure(ErrorCode::LeaseExpired, "artifact access expired"));
            }
            // Check the latest lease when the previous expiry is reached.
            sleep_until(now + remaining).await;
        }
    };
    tokio::select! {
        biased;
        revoked = expiry => revoked,
        result = transfer => {
            let value = result?;
            authority()?;
            Ok(value)
        }
    }
}

impl Worker {
    pub(super) async fn retire_artifact(&self, layout: &StreamLayout, slot: &str, limit: u64) {
        let layout = layout.clone();
        let result = self.store.artifact_staging(slot, limit);
        if let Ok(store) = result {
            let _ = tokio::task::spawn_blocking(move || store.retire(&layout)).await;
        }
    }

    pub(super) async fn receive_artifact(
        &self,
        layout: StreamLayout,
        staging_slot: &'static str,
        limit: u64,
        stop: &CancellationToken,
        authority: impl Fn() -> Result<Duration>,
        path: impl Fn(Artifact) -> String,
    ) -> Result<File> {
        layout.validate()?;
        if layout.bytes > limit {
            return Err(failure(
                ErrorCode::TooLarge,
                "artifact exceeds the configured staging cap",
            ));
        }
        authority()?;
        self.allow_transfer(0)?;
        let store = Arc::new(self.store.artifact_staging(staging_slot, limit)?);
        let adaptive = self.remote.data.clone();
        let (receipt, file) = store
            .receive_async(
                layout,
                move || adaptive.commit_group(),
                |_, part| self.fetch_part(part, path(part), stop, &authority),
            )
            .await?;
        authority()?;
        let mut state = self.state.lock().unwrap();
        state.snapshot.staged_received_bytes += receipt.wire_bytes;
        state.snapshot.staged_reused_parts += receipt.reused as u64;
        Ok(file)
    }

    async fn fetch_part(
        &self,
        part: Artifact,
        path: String,
        stop: &CancellationToken,
        authority: &impl Fn() -> Result<Duration>,
    ) -> Result<Vec<u8>> {
        let size = part.bytes as usize;
        let path = path.as_str();
        // Native Evaluation shares Data with Storage and receipt delivery.
        // Training still uses its existing exclusive execution owner.
        let shared = self.evaluation.is_some();
        let fetch = |read, retry_deadline: Instant| async move {
            // Keep the request future out of each enclosing staging/lease
            // state machine. The same bounded body is still read only once.
            let attempt = Box::pin(async {
                let started = Instant::now();
                let remaining = authority().map_err(wire_error)?;
                let dispatch_before = started
                    .checked_add(remaining)
                    .unwrap_or(retry_deadline)
                    .min(retry_deadline);
                self.allow_transfer(part.bytes).map_err(wire_error)?;
                let mut charge = self
                    .store
                    .storage_read_charge(part.bytes, dispatch_before.into_std(), stop)
                    .map_err(|error| wire_error(error.into()))?;
                let now = wall_ms();
                let limit = self.traffic_capacity(&self.state.lock().unwrap());
                let at = Timestamp::try_from(now).map_err(|error| wire_error(error.into()))?;
                charge
                    .reserve(at, limit)
                    .await
                    .map_err(|error| wire_error(error.into()))?;
                let used = charge
                    .arm()
                    .await
                    .map_err(|error| wire_error(error.into()))?;
                authority().map_err(wire_error)?;
                self.allow_transfer(0).map_err(wire_error)?;
                if wall_ms() / 86_400_000 != now / 86_400_000 {
                    return Err(TransportError::new(
                        Diagnostic::ResponseTimeout,
                        "UNAVAILABLE",
                    ));
                }
                let request = self.remote.part_request(path)?;
                charge
                    .begin_http()
                    .map_err(|error| wire_error(error.into()))?;
                self.record_transfer_usage(used, now);
                let (chunk, _) = tokio::time::timeout_at(
                    dispatch_before,
                    self.remote.read_signed_part(request, size, read, stop),
                )
                .await
                .map_err(|_| TransportError::new(Diagnostic::ResponseTimeout, "UNAVAILABLE"))??;
                if sha256(&chunk) != part.sha256 {
                    return Err(TransportError::new(Diagnostic::Unknown, "HASH_MISMATCH"));
                }
                Ok(chunk)
            });
            if shared {
                self.data_attempt(stop, retry_deadline, async { Ok(attempt.await?) })
                    .await
                    .map_err(wire_error)
            } else {
                attempt.await
            }
        };
        if shared {
            let bytes = Box::pin(self.remote.data.read_owned_attempt(
                size,
                Duration::MAX,
                stop,
                fetch,
            ))
            .await?;
            authority()?;
            Ok(bytes)
        } else {
            let read = Box::pin(self.remote.data.read_with_deadline(
                size,
                Duration::MAX,
                stop,
                fetch,
            ));
            with_live_authority(authority, read).await
        }
    }
}

pub(super) async fn into_small_bytes(file: File, size: u64) -> Result<Vec<u8>> {
    tokio::task::spawn_blocking(move || {
        let mut bytes = Vec::with_capacity(size as usize);
        file.take(size + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| failure(ErrorCode::DiskSpace, "cannot read a staged artifact"))?;
        if bytes.len() as u64 != size {
            return Err(failure(
                ErrorCode::HashMismatch,
                "staged artifact length changed",
            ));
        }
        Ok(bytes)
    })
    .await
    .map_err(|_| failure(ErrorCode::Internal, "artifact read stopped"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvalah_transport::adaptive::DataTransfer;
    use std::cell::Cell;
    use tokio::time::sleep;

    async fn authority_read(
        renew: bool,
        withdraw: bool,
        hard_deadline: Duration,
        read_time: Duration,
    ) -> Result<()> {
        let started = Instant::now();
        let expiry = Cell::new(started + Duration::from_secs(2));
        let revoked = Cell::new(false);
        let authority = || {
            if revoked.get() {
                return Err(failure(ErrorCode::ForbiddenScope, "test authority revoked"));
            }
            let remaining = expiry
                .get()
                .min(started + hard_deadline)
                .saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                Err(failure(ErrorCode::LeaseExpired, "test authority expired"))
            } else {
                Ok(remaining)
            }
        };
        let stop = CancellationToken::new();
        let mut fetches = 0;
        let data = DataTransfer::default();
        let read = data.read(1024, Duration::MAX, &stop, |_| {
            fetches += 1;
            async {
                sleep(read_time).await;
                Ok(())
            }
        });
        let (result, ()) = tokio::join!(with_live_authority(&authority, read), async {
            sleep(Duration::from_secs(1)).await;
            if renew {
                expiry.set(started + Duration::from_secs(8));
            }
            revoked.set(withdraw);
        });
        assert_eq!(fetches, 1, "a single in-flight part is enough");
        result
    }

    #[tokio::test(start_paused = true)]
    async fn renewed_lease_keeps_the_current_part() {
        authority_read(true, false, Duration::from_secs(10), Duration::from_secs(4))
            .await
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_in_flight_part_stops_on_expiry_revocation_or_round_deadline() {
        let seconds = Duration::from_secs;
        assert_eq!(
            authority_read(false, false, seconds(10), seconds(4))
                .await
                .unwrap_err()
                .code(),
            "LEASE_EXPIRED"
        );
        assert_eq!(
            authority_read(true, true, seconds(10), seconds(4))
                .await
                .unwrap_err()
                .code(),
            "FORBIDDEN_SCOPE"
        );
        assert_eq!(
            authority_read(true, false, seconds(3), seconds(4))
                .await
                .unwrap_err()
                .code(),
            "LEASE_EXPIRED"
        );
    }
}
