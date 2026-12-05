use crate::{Result, Worker, WorkerError, failure};
use kvalah_core::ErrorCode;
use kvalah_protocol::hash::sha256;
use kvalah_storage::{Artifact, StreamLayout};
use kvalah_transport::{CancellationToken, Diagnostic, TransportError};
use std::{fs::File, future::Future, io::Read, sync::Arc, time::Duration};
use tokio::time::{Instant, sleep_until};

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
        let read = self
            .remote
            .data
            .read(size, Duration::MAX, stop, |read| async move {
                authority().map_err(wire_error)?;
                self.authorize_transfer(part.bytes)
                    .await
                    .map_err(wire_error)?;
                authority().map_err(wire_error)?;
                let chunk = self.remote.get_part(path, size, read, stop).await?;
                if sha256(&chunk) != part.sha256 {
                    return Err(TransportError::new(Diagnostic::Unknown, "HASH_MISMATCH"));
                }
                Ok(chunk)
            });
        with_live_authority(authority, read).await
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
