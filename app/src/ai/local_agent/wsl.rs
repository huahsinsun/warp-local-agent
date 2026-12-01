use std::path::Path;
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use async_process::{ChildStdin, ChildStdout};
use command::r#async::Command;
use futures::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time;
use uuid::Uuid;
use warp_util::path::windows::wsl_path;

use super::Problem;
use super::pi::compatible_version;

static GUEST_SCRIPT: LazyLock<String> =
    LazyLock::new(|| include_str!("wsl_pi.sh").replace("\r\n", "\n"));
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) async fn delete_session(
    prompt: &WslPrompt,
    id: ai_types::AIConversationId,
) -> Result<(), Problem> {
    if !identity_name(&prompt.distro) || !identity_name(&prompt.user) {
        return Err(Problem::DeletionFailed);
    }
    let scope = GuestProcessScope {
        wsl: wsl_path()
            .filter(|path| path.is_absolute())
            .ok_or(Problem::DeletionFailed)?,
        distro: prompt.distro.clone(),
        user: prompt.user.clone(),
        uid: prompt.uid,
        unit: String::new(),
        test_root: test_root(),
        stopped: true,
    };
    let mut command = scope.wsl_command(false);
    scope.guest_script(&mut command, "delete");
    command.arg(id.to_string()).stdout(Stdio::null());
    if time::timeout(Duration::from_secs(30), command.status())
        .await
        .is_ok_and(|result| result.is_ok_and(|status| status.success()))
    {
        Ok(())
    } else {
        Err(Problem::DeletionFailed)
    }
}

pub(super) async fn running_distro(distro: &str) -> bool {
    let Some(wsl) = wsl_path().filter(|path| path.is_absolute()) else {
        return false;
    };
    let mut command = Command::new(wsl);
    let result = time::timeout(
        STOP_TIMEOUT,
        command
            .args(["--list", "--running", "--quiet"])
            .kill_on_drop(true)
            .output(),
    )
    .await;
    let Ok(Ok(output)) = result else { return false };
    if !output.status.success() {
        return false;
    }
    let stdout = if output.stdout.contains(&0) {
        let units: Vec<_> = output
            .stdout
            .chunks_exact(2)
            .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    stdout
        .trim_start_matches('\u{feff}')
        .lines()
        .any(|line| line.trim() == distro)
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct WslBinding {
    pub prompt: WslPrompt,
    pub shell: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct WslPrompt {
    pub distro: String,
    pub user: String,
    pub uid: u32,
    pub cwd: String,
    pub path: String,
    pub virtual_env: Option<String>,
    #[serde(default)]
    pub ssh_auth_sock: Option<String>,
}

impl WslPrompt {
    pub fn decode(encoded: &str) -> Option<Self> {
        if encoded.len() > 24_576 {
            return None;
        }
        let bytes = hex::decode(encoded).ok()?;
        let fields: Vec<_> = str::from_utf8(&bytes).ok()?.split('\0').collect();
        let &[distro, user, uid, path, virtual_env, ref rest @ ..] = fields.as_slice() else {
            return None;
        };
        let (ssh_auth_sock, cwd) = match rest {
            [cwd] => (None, *cwd),
            [socket, cwd] => ((!socket.is_empty()).then_some(*socket), *cwd),
            _ => return None,
        };
        let cwd = cwd.strip_suffix('\n')?;
        if !identity_name(distro)
            || !identity_name(user)
            || !absolute_path(cwd)
            || path.is_empty()
            || path.chars().any(char::is_control)
            || (!virtual_env.is_empty() && !absolute_path(virtual_env))
            || ssh_auth_sock.is_some_and(|socket| socket.chars().any(char::is_control))
        {
            return None;
        }
        Some(Self {
            distro: distro.to_owned(),
            user: user.to_owned(),
            uid: uid.parse().ok()?,
            cwd: cwd.to_owned(),
            path: path.to_owned(),
            virtual_env: (!virtual_env.is_empty()).then(|| virtual_env.to_owned()),
            ssh_auth_sock: ssh_auth_sock.map(str::to_owned),
        })
    }
}

pub(super) fn absolute_path(path: &str) -> bool {
    path.starts_with('/') && !path.chars().any(char::is_control)
}

fn identity_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
}

pub(super) struct GuestProcessScope {
    wsl: &'static Path,
    distro: String,
    user: String,
    uid: u32,
    unit: String,
    test_root: String,
    stopped: bool,
}

impl GuestProcessScope {
    pub fn maintenance(
        distro: &str,
        user: &str,
        uid: u32,
        path: &str,
        lines: &str,
    ) -> Result<(Command, Self), Problem> {
        if !identity_name(distro) || !identity_name(user) {
            return Err(Problem::WslUnavailable(distro.to_owned()));
        }
        let wsl = wsl_path()
            .filter(|path| path.is_absolute())
            .ok_or_else(|| Problem::WslUnavailable(distro.to_owned()))?;
        let scope = Self {
            wsl,
            distro: distro.to_owned(),
            user: user.to_owned(),
            uid,
            unit: format!("warp-local-agent-update-{}.scope", Uuid::new_v4().simple()),
            test_root: test_root(),
            stopped: false,
        };
        let mut command = scope.wsl_command(true);
        command.env_clear().env("WSLENV", "");
        if let Some(root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", root);
        }
        command.args([
            "/usr/bin/systemd-run",
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "--expand-environment=no",
            "--property=RuntimeMaxSec=220s",
            "--property=TimeoutStopSec=2s",
            "--unit",
            &scope.unit,
            "--",
        ]);
        scope.guest_script(&mut command, "update");
        command.args([path, lines]);
        Ok((command, scope))
    }

    pub fn launch(
        binding: &WslBinding,
        session: &str,
        resume: bool,
        model: &str,
    ) -> Result<(Command, Self), Problem> {
        let prompt = &binding.prompt;
        let session = Uuid::parse_str(session).map_err(|_| Problem::SessionUnavailable)?;
        let scope = Self {
            wsl: wsl_path()
                .filter(|path| path.is_absolute())
                .ok_or_else(|| Problem::WslUnavailable(prompt.distro.clone()))?,
            distro: prompt.distro.clone(),
            user: prompt.user.clone(),
            uid: prompt.uid,
            unit: format!("warp-local-agent-{}.scope", Uuid::new_v4().simple()),
            test_root: test_root(),
            stopped: false,
        };
        let mut command = scope.wsl_command(true);
        command.args([
            "/usr/bin/systemd-run",
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "--expand-environment=no",
            "--property=TimeoutStopSec=2s",
            "--unit",
            &scope.unit,
            "--",
        ]);
        scope.guest_script(&mut command, "start");
        command.args([
            prompt.cwd.as_str(),
            prompt.path.as_str(),
            prompt.virtual_env.as_deref().unwrap_or_default(),
            binding.shell.as_str(),
            &session.to_string(),
            model,
            if resume { "resume" } else { "new" },
            prompt.ssh_auth_sock.as_deref().unwrap_or_default(),
        ]);
        Ok((command, scope))
    }

    pub fn unavailable(&self) -> Problem {
        Problem::WslUnavailable(self.distro.clone())
    }

    pub fn incompatible(&self) -> Problem {
        Problem::WslPiIncompatible(self.distro.clone())
    }

    pub async fn prepare(
        &self,
        shell: &str,
        models: &Value,
        input: &mut ChildStdin,
        output: &mut BufReader<ChildStdout>,
    ) -> Result<(), Problem> {
        let mut status = String::new();
        output
            .read_line(&mut status)
            .await
            .map_err(|_| self.unavailable())?;
        let Some(version) = status.trim_end().strip_prefix("warp-local-agent:version ") else {
            return Err(self.startup_error(&status));
        };
        if !compatible_version(version) {
            return Err(self.incompatible());
        }

        let settings = json!({ "shellPath": shell });
        input
            .write_all(format!("{models}\n{settings}\n").as_bytes())
            .await
            .map_err(|_| self.unavailable())?;
        input.flush().await.map_err(|_| self.unavailable())?;
        status.clear();
        output
            .read_line(&mut status)
            .await
            .map_err(|_| self.unavailable())?;
        if status.trim_end() != "warp-local-agent:ready" {
            return Err(self.startup_error(&status));
        }
        Ok(())
    }

    fn startup_error(&self, status: &str) -> Problem {
        match status.trim_end() {
            "warp-local-agent:directory" => {
                Problem::WslWorkingDirectoryUnavailable(self.distro.clone())
            }
            "warp-local-agent:missing" => Problem::WslPiMissing(self.distro.clone()),
            "warp-local-agent:incompatible" => self.incompatible(),
            "warp-local-agent:updating" => {
                Problem::PiUpdateInProgress(format!("WSL ({})", self.distro))
            }
            "warp-local-agent:profile" => Problem::SettingsUnavailable,
            "warp-local-agent:session" => Problem::SessionUnavailable,
            "warp-local-agent:busy" => Problem::SessionBusy,
            _ => self.unavailable(),
        }
    }

    pub async fn stop(&mut self) -> bool {
        self.stopped = time::timeout(STOP_TIMEOUT, self.stop_command(true).status())
            .await
            .is_ok_and(|result| result.is_ok_and(|status| status.success()));
        self.stopped
    }

    pub async fn stop_maintenance(&mut self) {
        if running_distro(&self.distro).await {
            self.stop().await;
        } else {
            self.stopped = true;
        }
    }

    fn stop_command(&self, kill_on_drop: bool) -> Command {
        let mut command = self.wsl_command(false);
        self.guest_script(&mut command, "stop");
        command.kill_on_drop(kill_on_drop);
        command
    }

    fn wsl_command(&self, in_job: bool) -> Command {
        let mut command = if in_job {
            Command::new_in_job(self.wsl)
        } else {
            Command::new(self.wsl)
        };
        command
            .args([
                "--distribution",
                &self.distro,
                "--user",
                &self.user,
                "--cd",
                "/",
                "--exec",
            ])
            .env("WSLENV", "")
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command
    }

    fn guest_script(&self, command: &mut Command, mode: &str) {
        command.args([
            "/bin/sh",
            "-c",
            GUEST_SCRIPT.as_str(),
            "warp-local-agent",
            mode,
            &self.distro,
            &self.user,
            &self.uid.to_string(),
            &self.unit,
            &self.test_root,
        ]);
    }
}

impl Drop for GuestProcessScope {
    fn drop(&mut self) {
        if !self.stopped {
            let _ = self.stop_command(false).spawn();
        }
    }
}

fn test_root() -> String {
    #[cfg(feature = "integration_tests")]
    if warp_core::paths::has_isolated_windows_test_profile() {
        return std::env::var("WARP_LOCAL_AGENT_WSL_TEST_DIR")
            .ok()
            .filter(|path| absolute_path(path))
            .unwrap_or_default();
    }
    String::new()
}

#[cfg(test)]
#[path = "wsl_tests.rs"]
mod tests;
