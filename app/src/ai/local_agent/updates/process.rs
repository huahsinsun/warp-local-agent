use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use std::{env, fs};

use async_process::{Child, ChildStdin, ChildStdout};
use command::r#async::{Command, JobGuard};
use futures::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use serde::Deserialize;
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use tempfile::TempDir;
use tokio::time;

use super::state::{Attempt, Failure};
use super::{Target, directory};
use crate::ai::local_agent::pi::WindowsPi;
use crate::ai::local_agent::wsl::{GuestProcessScope, running_distro};

const SCRIPT: &str = include_str!("pi_maintenance.cjs");
const PREPARE_TIMEOUT: Duration = Duration::from_secs(45);
const UPDATE_TIMEOUT: Duration = Duration::from_secs(150);

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum Report {
    Prepared {
        version: Option<String>,
        root: String,
    },
    Busy,
    Unavailable,
    Unsupported,
    Current {
        version: String,
    },
    Updated {
        version: String,
    },
    Network {
        version: String,
    },
    Package {
        version: String,
    },
    Failed {
        version: Option<String>,
    },
    Interrupted,
    Incompatible {
        previous_available: Option<bool>,
    },
}

impl Report {
    pub fn into_attempt(self) -> Attempt {
        match self {
            Self::Busy => Attempt::Busy,
            Self::Unavailable => Attempt::Unavailable,
            Self::Unsupported => Attempt::Unsupported,
            Self::Current { version } => Attempt::Current(version),
            Self::Updated { version } => Attempt::Updated(version),
            Self::Network { version } => Attempt::Failed {
                reason: Failure::Release,
                version: Some(version),
            },
            Self::Package { version } => Attempt::Failed {
                reason: Failure::PackageManager,
                version: Some(version),
            },
            Self::Failed { version } => Attempt::Failed {
                reason: Failure::Other,
                version,
            },
            Self::Interrupted => Attempt::Interrupted,
            Self::Incompatible { .. } => Attempt::Incompatible,
            Self::Prepared { .. } => Attempt::Failed {
                reason: Failure::Other,
                version: None,
            },
        }
    }
}

pub(super) struct Runner {
    job: JobGuard,
    guest: Option<GuestProcessScope>,
    windows: Option<(WindowsPi, String)>,
    _profile: Option<TempDir>,
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Runner {
    pub async fn start(target: &Target) -> Result<Self, Attempt> {
        let (mut command, guest, windows, profile) = match target {
            Target::Windows { path } => {
                let install = WindowsPi::find(path).map_err(|_| Attempt::Unsupported)?;
                let (node, entry, prefix) = install.update_install().ok_or(Attempt::Unsupported)?;
                if windows_pi_is_active(node, entry, None) {
                    return Err(Attempt::Busy);
                }
                let node_dir = node.parent().ok_or(Attempt::Unsupported)?;
                let npm = node_dir.join("node_modules/npm/bin/npm-cli.js");
                let npm = dunce::canonicalize(npm).map_err(|_| Attempt::Unsupported)?;
                if !npm.starts_with(node_dir.join("node_modules/npm")) || !npm.is_file() {
                    return Err(Attempt::Unsupported);
                }
                let system_root = env::var_os("SystemRoot").ok_or(Attempt::Unsupported)?;
                let system = PathBuf::from(&system_root).join("System32");
                let trusted_path =
                    env::join_paths([node_dir, &system]).map_err(|_| Attempt::Unsupported)?;
                let profile =
                    tempfile::tempdir_in(directory()).map_err(|_| Attempt::Unsupported)?;
                let script = profile.path().join("pi_maintenance.cjs");
                fs::write(&script, SCRIPT).map_err(|_| Attempt::Unsupported)?;
                let mut command = Command::new_in_job(node);
                command
                    .arg(script)
                    .arg("npm")
                    .arg(prefix)
                    .arg(entry)
                    .arg(npm)
                    .current_dir(profile.path())
                    .env_clear()
                    .env("SystemRoot", system_root)
                    .env("PATH", trusted_path);
                (command, None, Some((install, path.clone())), Some(profile))
            }
            Target::Wsl {
                distro,
                user,
                uid,
                path,
            } => {
                if !running_distro(distro).await {
                    return Err(Attempt::Unavailable);
                }
                let lines = SCRIPT.lines().count().to_string();
                let (command, scope) =
                    GuestProcessScope::maintenance(distro, user, *uid, path, &lines)
                        .map_err(|_| Attempt::Unavailable)?;
                (command, Some(scope), None, None)
            }
        };
        let (mut child, job) = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn_in_job()
            .map_err(|_| Attempt::Unavailable)?;
        let input = child.stdin.take().ok_or(Attempt::Unavailable)?;
        let output = BufReader::new(child.stdout.take().ok_or(Attempt::Unavailable)?);
        Ok(Self {
            job,
            guest,
            windows,
            _profile: profile,
            child,
            input,
            output,
        })
    }

    pub async fn prepare(&mut self) -> Report {
        time::timeout(PREPARE_TIMEOUT, async {
            if self.guest.is_some() && self.write(SCRIPT.as_bytes()).await.is_err() {
                return Report::Unavailable;
            }
            self.report().await
        })
        .await
        .unwrap_or(Report::Unavailable)
    }

    pub async fn update(&mut self) -> Report {
        if let Some((install, _)) = &self.windows {
            let Some((node, entry, _)) = install.update_install() else {
                return Report::Unsupported;
            };
            if windows_pi_is_active(node, entry, Some(self.child.id())) {
                return Report::Busy;
            }
        }
        let report = time::timeout(UPDATE_TIMEOUT, async {
            if self.write(b"update\n").await.is_err() {
                return Report::Interrupted;
            }
            self.report().await
        })
        .await
        .unwrap_or(Report::Interrupted);
        if let Some((install, path)) = &self.windows
            && matches!(
                report,
                Report::Current { .. }
                    | Report::Updated { .. }
                    | Report::Network { .. }
                    | Report::Package { .. }
                    | Report::Unsupported
                    | Report::Failed { version: Some(_) }
            )
            && install.update_install().map(|(_, _, prefix)| prefix)
                != WindowsPi::find(path)
                    .ok()
                    .as_ref()
                    .and_then(WindowsPi::update_install)
                    .map(|(_, _, prefix)| prefix)
        {
            return Report::Incompatible {
                previous_available: None,
            };
        }
        report
    }

    pub async fn stop(&mut self) {
        if let Some(guest) = self.guest.as_mut() {
            let _ = self.input.close().await;
            guest.stop_maintenance().await;
        }
        self.job.terminate();
        let _ = self.child.status().await;
        while self.job.is_alive() {
            time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.input.write_all(bytes).await?;
        self.input.flush().await
    }

    async fn report(&mut self) -> Report {
        let mut reply = String::new();
        if self
            .output
            .read_line(&mut reply)
            .await
            .is_ok_and(|count| count != 0)
        {
            serde_json::from_str(&reply).unwrap_or(Report::Interrupted)
        } else {
            Report::Interrupted
        }
    }
}

fn windows_pi_is_active(node: &Path, entry: &Path, supervisor: Option<u32>) -> bool {
    let entry_name = entry.file_name();
    let mut system = System::new();
    let count = system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_exe(UpdateKind::Always)
            .with_cmd(UpdateKind::Always),
    );
    count == 0
        || system.processes().values().any(|process| {
            if supervisor == Some(process.pid().as_u32()) {
                return false;
            }
            let name = process.name().to_string_lossy();
            if ["pi.exe", "pi-rpc.exe", "pi", "pi-rpc"]
                .iter()
                .any(|candidate| name.eq_ignore_ascii_case(candidate))
            {
                return true;
            }
            if !name.eq_ignore_ascii_case("node.exe")
                && !name.eq_ignore_ascii_case("node")
                && process.exe() != Some(node)
            {
                return false;
            }
            let args = process.cmd();
            if args.len() < 2 {
                return true;
            }
            args.iter().skip(1).any(|arg| {
                if arg
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .contains("pi-coding-agent")
                {
                    return true;
                }
                Path::new(arg).file_name().is_some_and(|name| {
                    ["pi", "pi-rpc", "rpc-entry.js"]
                        .iter()
                        .any(|candidate| name.eq_ignore_ascii_case(candidate))
                        || (process.exe() == Some(node)
                            && entry_name.is_some_and(|entry| name.eq_ignore_ascii_case(entry)))
                })
            })
        })
}
