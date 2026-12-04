use crate::{Result, Worker, WorkerError, failure};
use kvalah_core::ErrorCode;
use kvalah_protocol::hash::sha256;
use kvalah_storage::{Artifact, StreamLayout};
use kvalah_transport::{CancellationToken, Diagnostic, TransportError};
use std::{fs::File, io::Read, sync::Arc, time::Duration};

fn wire_error(error: WorkerError) -> TransportError {
    match error {
        WorkerError::Transport(error) => error,
        other => TransportError::new(Diagnostic::Unknown, other.code()),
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
        let budget = authority()?;
        let size = part.bytes as usize;
        let path = path.as_str();
        let bytes = self
            .remote
            .data
            .read(size, budget, stop, |read| async move {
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
            })
            .await?;
        Ok(bytes)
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
