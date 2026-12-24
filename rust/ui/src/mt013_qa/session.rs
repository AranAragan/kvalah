//! Control records for one isolated Workspace QA window.
use super::invalid;
use serde::Deserialize;
use std::{
    fs::OpenOptions,
    io::{self, Read},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::{Instant, sleep, timeout_at};

const MAX_CONTROL_BYTES: u64 = 4096;
const MAX_SESSION: Duration = Duration::from_secs(1500);
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

pub(super) struct CaptureSession {
    pub scope: String,
    pub generation: String,
    pub observer: String,
    pub deadline: Instant,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScoreWindow {
    schema: u8,
    scope: String,
    generation: String,
    pub session: String,
    window_pid: u32,
    qpc_frequency: u64,
    pub start_qpc: u64,
}

impl ScoreWindow {
    fn verify(&self, capture: &CaptureSession, pid: u32, frequency: u64) -> io::Result<()> {
        if self.schema != 1
            || self.scope != capture.scope
            || self.generation != capture.generation
            || self.window_pid != pid
            || self.qpc_frequency != frequency
            || !self
                .session
                .parse::<u64>()
                .is_ok_and(|n| n.to_string() == self.session)
        {
            return Err(invalid("Dioxus scoring window belongs to another launch"));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Finished {
    schema: u8,
    scope: String,
    generation: String,
    session: String,
    window_pid: u32,
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl CaptureSession {
    pub(super) fn new(
        scope: &str,
        generation: &str,
        observer: &str,
        expires: &str,
    ) -> io::Result<Self> {
        let expiry = expires
            .parse::<u64>()
            .ok()
            .map(Duration::from_millis)
            .ok_or_else(|| invalid("invalid Dioxus observer expiration"))?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        let remaining = expiry
            .checked_sub(now)
            .filter(|duration| !duration.is_zero() && *duration <= MAX_SESSION)
            .ok_or_else(|| invalid("Dioxus observer expiration is outside the session"))?;
        if !digest(scope)
            || !digest(observer)
            || !generation
                .parse::<u64>()
                .is_ok_and(|n| n > 0 && n.to_string() == generation)
        {
            return Err(invalid(
                "invalid scope, generation or image for the Dioxus observer",
            ));
        }
        Ok(Self {
            scope: scope.into(),
            generation: generation.into(),
            observer: observer.into(),
            deadline: Instant::now() + remaining,
        })
    }

    pub(super) async fn score_window(
        &self,
        folder: &Path,
        frequency: u64,
    ) -> io::Result<ScoreWindow> {
        let plan: ScoreWindow = read_at(folder, "SCORE-WINDOW.json", self.deadline).await?;
        plan.verify(self, std::process::id(), frequency)?;
        Ok(plan)
    }

    pub(super) async fn stop_trigger(
        &self,
        folder: &Path,
        frequency: u64,
    ) -> io::Result<ScoreWindow> {
        let trigger: ScoreWindow = read_at(folder, "STOP-TRIGGER.json", self.deadline).await?;
        trigger.verify(self, std::process::id(), frequency)?;
        Ok(trigger)
    }

    pub(super) async fn wait_finished(&self, folder: &Path, session: &str) -> io::Result<()> {
        let row: Finished = read_at(folder, "SCORE-ENDED.json", self.deadline).await?;
        if row.schema != 1
            || row.scope != self.scope
            || row.generation != self.generation
            || row.session != session
            || row.window_pid != std::process::id()
        {
            return Err(invalid(
                "Dioxus scoring window terminal belongs to another launch",
            ));
        }
        Ok(())
    }
}

async fn read_at<T: serde::de::DeserializeOwned>(
    dir: &Path,
    name: &str,
    deadline: Instant,
) -> io::Result<T> {
    let path = dir.join(name);
    timeout_at(deadline, async move {
        loop {
            let opened = OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&path);
            match opened {
                Ok(file) => {
                    let metadata = file.metadata()?;
                    if !metadata.is_file()
                        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                    {
                        return Err(invalid("Dioxus control record must be a regular file"));
                    }
                    let mut bytes = Vec::new();
                    file.take(MAX_CONTROL_BYTES + 1).read_to_end(&mut bytes)?;
                    if bytes.len() as u64 > MAX_CONTROL_BYTES {
                        return Err(invalid("Dioxus control record exceeds its bound"));
                    }
                    return Ok(serde_json::from_slice(&bytes)?);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    sleep(Duration::from_millis(10)).await
                }
                Err(error) => return Err(error),
            }
        }
    })
    .await
    .map_err(|_| invalid("Dioxus capture session expired while waiting for its scorer"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_another_launch_or_expired_observer_without_opening_a_window() -> io::Result<()> {
        let scope = "1".repeat(64);
        let observer = "2".repeat(64);
        let expires = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis()
            + 30_000;
        let approved = CaptureSession::new(&scope, "13", &observer, &expires.to_string())?;
        assert!(CaptureSession::new(&scope, "13", &observer, "0").is_err());
        assert!(CaptureSession::new(&scope, "0113", &observer, &expires.to_string()).is_err());
        assert!(CaptureSession::new(&observer, "13", "bad", &expires.to_string()).is_err());
        let mut plan = ScoreWindow {
            schema: 1,
            generation: "13".into(),
            scope,
            session: "147".into(),
            window_pid: 237,
            qpc_frequency: 10_000_000,
            start_qpc: 120_000_000,
        };
        plan.verify(&approved, 237, 10_000_000)?;
        assert!(plan.verify(&approved, 238, 10_000_000).is_err());
        assert!(plan.verify(&approved, 237, 1_000_000).is_err());
        plan.generation = "14".into();
        assert!(plan.verify(&approved, 237, 10_000_000).is_err());
        Ok(())
    }
}
