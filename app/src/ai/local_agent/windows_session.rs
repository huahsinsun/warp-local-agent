use std::fs::{self, OpenOptions};
use std::io;
use std::os::windows::fs::MetadataExt as _;
use std::path::Path;

use ai_types::AIConversationId;
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

pub(super) const SESSION_ROOT: &str = "local-agent/sessions/windows";
pub(super) const HISTORY_FILE: &str = "history.jsonl";

pub(super) fn delete(state_dir: &Path, id: AIConversationId) -> io::Result<()> {
    if !state_dir.is_absolute() {
        return Err(io::Error::other("Missing Warp state directory"));
    }
    let mut dir = state_dir.to_owned();
    let relative = Path::new(SESSION_ROOT).join(id.to_string());
    for component in relative.iter() {
        dir.push(component);
        let metadata = match dir.symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(io::Error::other("Unexpected Pi session directory"));
        }
    }
    let lock_path = dir.join("session.lock");
    let lock = OpenOptions::new()
        .write(true)
        .read(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    lock.try_lock()?;
    match fs::remove_file(dir.join(HISTORY_FILE)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        result => result?,
    }
    fs::remove_file(lock_path)?;
    drop(lock);
    fs::remove_dir(dir)
}

#[cfg(test)]
#[path = "windows_session_tests.rs"]
mod tests;
