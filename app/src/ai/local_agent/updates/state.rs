use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const DAY: u64 = 24 * 60 * 60;
const BUSY_RETRY: u64 = 60;
const FAILED_RETRY: u64 = 15 * 60;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Recovery {
    pub root: String,
    pub version: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) enum Attempt {
    Busy,
    Unavailable,
    Unsupported,
    Current(String),
    Updated(String),
    Failed {
        reason: Failure,
        version: Option<String>,
    },
    Interrupted,
    Incompatible,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) enum Failure {
    Release,
    PackageManager,
    Other,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub(super) enum Status {
    #[default]
    Unchecked,
    Checking,
    Finished(Attempt),
}

#[derive(Default, Deserialize, Serialize)]
pub(super) struct State {
    pub status: Status,
    pub recovery: Option<Recovery>,
    check_after: u64,
    failures: u8,
}

impl State {
    pub fn should_check(&self, now: u64, enabled: bool, manual: bool) -> bool {
        manual
            || (enabled && (now >= self.check_after || self.check_after > now.saturating_add(DAY)))
    }

    pub fn begin(&mut self, now: u64) {
        self.status = Status::Checking;
        self.check_after = now.saturating_add(BUSY_RETRY);
    }

    pub fn finish(&mut self, now: u64, result: Attempt) {
        let delay = match &result {
            Attempt::Busy | Attempt::Unavailable => BUSY_RETRY,
            Attempt::Current(_) | Attempt::Updated(_) | Attempt::Unsupported => {
                self.failures = 0;
                DAY
            }
            Attempt::Failed { .. } | Attempt::Interrupted | Attempt::Incompatible => {
                let delay = FAILED_RETRY * (1 << self.failures.min(7));
                self.failures = self.failures.saturating_add(1);
                delay.min(DAY)
            }
        };
        self.check_after = now.saturating_add(delay);
        self.status = match (result, &self.status) {
            (Attempt::Busy | Attempt::Unavailable, status) if status.requires_recheck() => {
                status.clone()
            }
            (Attempt::Unsupported, status)
                if status.requires_recheck() && self.recovery.is_some() =>
            {
                Status::Finished(Attempt::Incompatible)
            }
            (result, _) => Status::Finished(result),
        };
    }
}

impl Status {
    pub fn requires_recheck(&self) -> bool {
        matches!(
            self,
            Self::Checking | Self::Finished(Attempt::Interrupted | Attempt::Incompatible)
        )
    }
}

pub(super) struct Store {
    directory: PathBuf,
    environment: String,
}

impl Store {
    pub fn new(directory: &Path, environment: &str) -> Self {
        Self {
            directory: directory.to_owned(),
            environment: environment.to_owned(),
        }
    }

    pub fn load(&self) -> io::Result<State> {
        match fs::read(self.directory.join(format!("{}.json", self.environment))) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(State::default()),
            Err(err) => Err(err),
        }
    }

    pub fn save(&self, state: &State) -> io::Result<()> {
        fs::create_dir_all(&self.directory)?;
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer(&mut file, state)?;
        file.flush()?;
        file.as_file().sync_data()?;
        file.persist(self.directory.join(format!("{}.json", self.environment)))?;
        Ok(())
    }

    pub fn try_lease(&self, shared: bool) -> io::Result<Option<File>> {
        fs::create_dir_all(&self.directory)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.directory.join(format!("{}.lock", self.environment)))?;
        let result = if shared {
            file.try_lock_shared()
        } else {
            file.try_lock()
        };
        match result {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
