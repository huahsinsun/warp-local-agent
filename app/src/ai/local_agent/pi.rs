use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use std::{env, io};

use async_process::{Child, ChildStdin, ChildStdout};
use command::r#async::{Command, JobGuard};
use futures::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use reqwest::header::HeaderValue;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time;
use uuid::Uuid;
use version_compare::Cmp;

use super::proxy::ModelProxy;
use super::wsl::GuestProcessScope;
use super::{ExecutionBinding, ModelConfig, Problem, updates, windows_session};

const PROVIDER: &str = "warp-local";
const RPC_TIMEOUT: Duration = Duration::from_secs(12);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) enum PiEvent {
    Text {
        block: u64,
        delta: String,
    },
    AssistantMessageStarted,
    AssistantMessageEnded,
    ToolStarted {
        id: String,
        name: String,
        args: Value,
    },
    ToolUpdated {
        id: String,
        output: String,
    },
    ToolFinished {
        id: String,
        result: PiToolResult,
    },
}

pub(crate) struct PiToolResult {
    pub output: String,
    pub exit_code: Option<i32>,
    pub diff: Option<String>,
    pub is_error: bool,
}

impl PiEvent {
    fn from_rpc(record: &Value) -> Option<Self> {
        match record["type"].as_str()? {
            "message_update" => {
                let update = &record["assistantMessageEvent"];
                let delta = update["delta"].as_str()?;
                (update["type"] == "text_delta" && !delta.is_empty()).then_some(Self::Text {
                    block: update["contentIndex"].as_u64()?,
                    delta: delta.to_owned(),
                })
            }
            "message_start" if record["message"]["role"] == "assistant" => {
                Some(Self::AssistantMessageStarted)
            }
            "message_end" if record["message"]["role"] == "assistant" => {
                Some(Self::AssistantMessageEnded)
            }
            "tool_execution_start" => Some(Self::ToolStarted {
                id: record["toolCallId"].as_str()?.to_owned(),
                name: record["toolName"].as_str()?.to_owned(),
                args: record["args"].clone(),
            }),
            "tool_execution_update" => Some(Self::ToolUpdated {
                id: record["toolCallId"].as_str()?.to_owned(),
                output: tool_output(&record["partialResult"]),
            }),
            "tool_execution_end" => {
                let result = &record["result"];
                Some(Self::ToolFinished {
                    id: record["toolCallId"].as_str()?.to_owned(),
                    result: PiToolResult {
                        output: tool_output(result),
                        exit_code: result["structuredContent"]["exit_code"]
                            .as_i64()
                            .and_then(|code| i32::try_from(code).ok()),
                        diff: result["details"]["patch"]
                            .as_str()
                            .or_else(|| result["details"]["diff"].as_str())
                            .map(str::to_owned),
                        is_error: record["isError"].as_bool()?,
                    },
                })
            }
            _ => None,
        }
    }
}

fn tool_output(result: &Value) -> String {
    result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| match part["type"].as_str() {
            Some("text") => part["text"].as_str(),
            Some("image") => Some("Pi returned an image."),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) struct Pi {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    rpc_line: Vec<u8>,
    child: Child,
    job: JobGuard,
    guest_scope: Option<GuestProcessScope>,
    proxy: ModelProxy,
    _profile: Option<TempDir>,
    _session_lock: Option<File>,
    session_id: Uuid,
    request_number: u64,
    prompt_active: bool,
    _install_lease: File,
}

impl Pi {
    pub async fn start(
        binding: ExecutionBinding,
        session: String,
        expected_session_id: Option<String>,
        config: ModelConfig,
        authorization: Option<HeaderValue>,
    ) -> Result<Self, Problem> {
        let install_lease = updates::panel_lease(&binding)?;
        let proxy = ModelProxy::start(&config, authorization).await?;
        let models = json!({
            "providers": {
                PROVIDER: {
                    "baseUrl": proxy.base_url,
                    "apiKey": proxy.token,
                    "api": "openai-completions",
                    "models": [{
                        "id": config.model,
                        "name": config.model,
                        "reasoning": false,
                        "contextWindow": 262144,
                        "maxTokens": 4096,
                    }],
                },
            },
        });
        let resume = expected_session_id.is_some();
        let (mut command, profile, session_lock, guest_scope) = match &binding {
            ExecutionBinding::Windows { cwd, path } => {
                let (command, profile, lock) =
                    WindowsPi::prepare(cwd, path, &session, resume, &config.model, &models)
                        .await
                        .map_err(|problem| updates::launch_error(&binding, problem))?;
                (command, Some(profile), Some(lock), None)
            }
            ExecutionBinding::Wsl(binding) => {
                let (command, scope) =
                    GuestProcessScope::launch(binding, &session, resume, &config.model)?;
                (command, None, None, Some(scope))
            }
        };
        let launch_error = || {
            guest_scope
                .as_ref()
                .map_or(Problem::PiIncompatible, GuestProcessScope::unavailable)
        };
        let (mut child, job) = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn_in_job()
            .map_err(|_| launch_error())?;
        let input = child.stdin.take().ok_or_else(launch_error)?;
        let output = child.stdout.take().ok_or_else(launch_error)?;
        let mut pi = Self {
            input,
            output: BufReader::new(output),
            rpc_line: Vec::new(),
            child,
            job,
            guest_scope,
            proxy,
            _profile: profile,
            _session_lock: session_lock,
            session_id: Uuid::nil(),
            request_number: 0,
            prompt_active: false,
            _install_lease: install_lease,
        };
        let result = time::timeout(RPC_TIMEOUT, async {
            if let ExecutionBinding::Wsl(binding) = &binding
                && let Some(scope) = &pi.guest_scope
            {
                scope
                    .prepare(&binding.shell, &models, &mut pi.input, &mut pi.output)
                    .await?;
            }
            pi.initialize(&config.model, expected_session_id.as_deref())
                .await
                .map_err(|problem| match problem {
                    Problem::SessionUnavailable => problem,
                    _ => pi.incompatible(),
                })?;
            if updates::needs_recovery_check(&binding) {
                let entries = pi
                    .call("get_entries", json!({}))
                    .await
                    .map_err(|_| pi.incompatible())?;
                if !entries["entries"].is_array() {
                    return Err(pi.incompatible());
                }
                pi.call("abort", json!({}))
                    .await
                    .map_err(|_| pi.incompatible())?;
            }
            Ok(())
        })
        .await
        .unwrap_or_else(|_| Err(pi.incompatible()));
        if let Err(problem) = result {
            let confirmed = pi.terminate().await;
            return Err(
                if confirmed || matches!(problem, Problem::WslUnavailable(_)) {
                    updates::launch_error(&binding, problem)
                } else {
                    Problem::StopUnconfirmed
                },
            );
        }
        Ok(pi)
    }

    pub fn session_id(&self) -> Uuid {
        self.session_id
    }

    fn incompatible(&self) -> Problem {
        self.guest_scope
            .as_ref()
            .map_or(Problem::PiIncompatible, GuestProcessScope::incompatible)
    }

    async fn initialize(
        &mut self,
        model: &str,
        expected_session_id: Option<&str>,
    ) -> Result<(), Problem> {
        let state = self.call("get_state", json!({})).await?;
        let model_state = &state["model"];
        if model_state["provider"] != PROVIDER
            || model_state["id"] != model
            || model_state["baseUrl"] != self.proxy.base_url
            || model_state["api"] != "openai-completions"
        {
            return Err(Problem::PiIncompatible);
        }
        let session_id = state["sessionId"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or(Problem::SessionUnavailable)?;
        match expected_session_id {
            Some(expected) if Uuid::parse_str(expected).ok() != Some(session_id) => {
                return Err(Problem::SessionUnavailable);
            }
            None if state["messageCount"] != 0 => return Err(Problem::SessionUnavailable),
            Some(_) | None => {}
        }
        self.session_id = session_id;
        self.call("set_auto_retry", json!({"enabled": false}))
            .await?;
        self.call("set_auto_compaction", json!({"enabled": false}))
            .await?;
        self.call("clear_queue", json!({})).await?;
        Ok(())
    }

    pub async fn prompt<F>(
        &mut self,
        message: String,
        mut emit: impl FnMut(PiEvent) -> F,
    ) -> Result<(), Problem>
    where
        F: Future<Output = Result<(), Problem>>,
    {
        self.proxy.take_failure();
        self.prompt_active = true;
        let id = self
            .write_command("prompt", json!({"message": message}))
            .await?;
        let mut accepted = false;
        let mut settled = false;
        let mut interrupted = false;
        let acceptance_deadline = time::Instant::now() + RPC_TIMEOUT;
        while !accepted || !settled {
            let response = if accepted {
                self.read_event().await?
            } else {
                time::timeout_at(acceptance_deadline, self.read_event())
                    .await
                    .map_err(|_| Problem::PiIncompatible)??
            };
            match response["type"].as_str() {
                Some("response") if response["id"] == id => {
                    if response["success"] != true {
                        self.prompt_active = false;
                        return Err(Problem::PiInterrupted);
                    }
                    match response["data"]["disposition"].as_str() {
                        Some("started") => accepted = true,
                        Some("handled") => {
                            self.prompt_active = false;
                            return Ok(());
                        }
                        _ => return Err(Problem::PiIncompatible),
                    }
                }
                Some("message_end") if response["message"]["role"] == "assistant" => {
                    interrupted |= matches!(
                        response["message"]["stopReason"].as_str(),
                        Some("error" | "aborted")
                    );
                }
                Some("agent_settled") => {
                    interrupted |= response["aborted"] == true;
                    settled = true;
                }
                _ => {}
            }
            if let Some(event) = PiEvent::from_rpc(&response) {
                emit(event).await?;
            }
        }
        if let Some(problem) = self.proxy.take_failure() {
            return Err(problem);
        }
        if interrupted {
            return Err(Problem::PiInterrupted);
        }
        Ok(())
    }

    pub async fn stop<F>(mut self, mut emit: impl FnMut(PiEvent) -> F) -> bool
    where
        F: Future<Output = Result<(), Problem>>,
    {
        self.proxy.cancel();
        if self.prompt_active {
            let _ = time::timeout(STOP_TIMEOUT, async {
                self.call_with_events("clear_queue", json!({}), &mut emit)
                    .await?;
                self.call_with_events("abort", json!({}), &mut emit).await?;
                while self.prompt_active {
                    if let Some(event) = PiEvent::from_rpc(&self.read_event().await?) {
                        emit(event).await?;
                    }
                }
                Ok::<_, Problem>(())
            })
            .await;
        }
        self.terminate().await
    }

    pub async fn terminate(mut self) -> bool {
        self.proxy.cancel();
        let guest_stopped = match self.guest_scope.as_mut() {
            Some(scope) => scope.stop().await,
            None => true,
        };
        self.job.terminate();
        let host_stopped = time::timeout(STOP_TIMEOUT, async {
            let _ = self.child.status().await;
            while self.job.is_alive() {
                time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .is_ok();
        guest_stopped && host_stopped
    }

    async fn call(&mut self, command: &str, arguments: Value) -> Result<Value, Problem> {
        self.call_with_events(command, arguments, |_| async { Ok(()) })
            .await
    }

    async fn call_with_events<F>(
        &mut self,
        command: &str,
        arguments: Value,
        mut emit: impl FnMut(PiEvent) -> F,
    ) -> Result<Value, Problem>
    where
        F: Future<Output = Result<(), Problem>>,
    {
        let id = self.write_command(command, arguments).await?;
        loop {
            let event = self.read_event().await?;
            if event["type"] == "response" && event["id"] == id {
                return if event["success"] == true {
                    Ok(event["data"].clone())
                } else {
                    Err(Problem::PiIncompatible)
                };
            }
            if let Some(event) = PiEvent::from_rpc(&event) {
                emit(event).await?;
            }
        }
    }

    async fn write_command(
        &mut self,
        command: &str,
        mut arguments: Value,
    ) -> Result<String, Problem> {
        self.request_number += 1;
        let id = self.request_number.to_string();
        arguments["id"] = json!(id);
        arguments["type"] = json!(command);
        let line = format!("{arguments}\n");
        self.input
            .write_all(line.as_bytes())
            .await
            .map_err(|_| Problem::PiInterrupted)?;
        self.input
            .flush()
            .await
            .map_err(|_| Problem::PiInterrupted)?;
        Ok(id)
    }

    async fn read_event(&mut self) -> Result<Value, Problem> {
        // Stop can interrupt a read after it has consumed part of a record.
        let count = self
            .output
            .read_until(b'\n', &mut self.rpc_line)
            .await
            .map_err(|_| Problem::PiInterrupted)?;
        if count == 0 || self.rpc_line.last() != Some(&b'\n') {
            return Err(self.proxy.take_failure().unwrap_or(Problem::PiInterrupted));
        }
        let event: Result<Value, _> = serde_json::from_slice(&self.rpc_line);
        self.rpc_line.clear();
        let event = event.map_err(|_| Problem::PiInterrupted)?;
        if event["type"] == "agent_settled" {
            self.prompt_active = false;
        }
        Ok(event)
    }
}

pub(super) struct WindowsPi {
    executable: PathBuf,
    entrypoint: Option<PathBuf>,
    npm_prefix: Option<PathBuf>,
}

impl WindowsPi {
    async fn prepare(
        cwd: &Path,
        path: &str,
        session: &str,
        resume: bool,
        model: &str,
        models: &Value,
    ) -> Result<(Command, TempDir, File), Problem> {
        if !cwd.is_dir() {
            return Err(Problem::WorkingDirectoryUnavailable);
        }
        let launch = Self::find(path)?;
        let state_dir = warp_core::paths::state_dir();
        if !state_dir.is_absolute() {
            return Err(Problem::SessionUnavailable);
        }
        let profiles_dir = state_dir.join("local-agent/profiles/windows");
        let session_dir = state_dir.join(windows_session::SESSION_ROOT).join(session);
        std::fs::create_dir_all(&profiles_dir).map_err(|_| Problem::SettingsUnavailable)?;
        if !resume {
            std::fs::create_dir_all(&session_dir).map_err(|_| Problem::SessionUnavailable)?;
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(session_dir.join("session.lock"))
            .map_err(|_| Problem::SessionUnavailable)?;
        lock.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => Problem::SessionBusy,
            std::fs::TryLockError::Error(_) => Problem::SessionUnavailable,
        })?;
        let session_file = session_dir.join(windows_session::HISTORY_FILE);
        match std::fs::symlink_metadata(&session_file) {
            Ok(metadata) if metadata.is_file() && (!resume || metadata.len() != 0) => {}
            Err(error) if !resume && error.kind() == io::ErrorKind::NotFound => {
                File::create_new(&session_file).map_err(|_| Problem::SessionUnavailable)?;
            }
            Ok(_) | Err(_) => return Err(Problem::SessionUnavailable),
        }
        let profile =
            tempfile::tempdir_in(&profiles_dir).map_err(|_| Problem::SettingsUnavailable)?;
        launch.verify_version(path, profile.path()).await?;
        std::fs::write(profile.path().join("models.json"), models.to_string())
            .map_err(|_| Problem::SettingsUnavailable)?;

        let mut command = launch.command(path, profile.path(), cwd, true);
        command
            .args([
                "--mode",
                "rpc",
                "--no-approve",
                "--no-extensions",
                "--no-mcp",
                "--no-skills",
                "--no-prompt-templates",
                "--provider",
                PROVIDER,
                "--model",
                model,
                "--tools",
                "read,powershell,edit,write",
                "--session-dir",
            ])
            .arg(&session_dir)
            .arg("--session")
            .arg(session_file);
        Ok((command, profile, lock))
    }

    pub(super) fn find(path: &str) -> Result<Self, Problem> {
        for prefix in env::split_paths(path).filter(|path| path.is_absolute()) {
            let exe = prefix.join("pi.exe");
            if exe.is_file() {
                return Ok(Self {
                    executable: exe,
                    entrypoint: None,
                    npm_prefix: None,
                });
            }
            if prefix.join("pi.cmd").is_file() {
                return Self::from_npm(&prefix, path).ok_or(Problem::PiIncompatible);
            }
        }
        Err(Problem::PiMissing)
    }

    /// npm's cmd shim requires shell parsing. Run its installed Node entrypoint with argv.
    fn from_npm(prefix: &Path, path: &str) -> Option<Self> {
        let package = prefix
            .join("node_modules")
            .join("@earendil-works")
            .join("pi-coding-agent");
        let manifest = std::fs::read(package.join("package.json")).ok()?;
        let manifest: Value = serde_json::from_slice(&manifest).ok()?;
        if manifest["name"] != "@earendil-works/pi-coding-agent" {
            return None;
        }
        let entrypoint = dunce::canonicalize(package.join(manifest["bin"]["pi"].as_str()?)).ok()?;
        let package = dunce::canonicalize(package).ok()?;
        if !entrypoint.starts_with(package) || !entrypoint.is_file() {
            return None;
        }
        let executable = std::iter::once(prefix.to_path_buf())
            .chain(env::split_paths(OsStr::new(path)))
            .filter(|path| path.is_absolute())
            .map(|path| path.join("node.exe"))
            .find(|path| path.is_file())?;
        Some(Self {
            executable: dunce::canonicalize(executable).ok()?,
            entrypoint: Some(entrypoint),
            npm_prefix: dunce::canonicalize(prefix).ok(),
        })
    }

    pub(super) fn update_install(&self) -> Option<(&Path, &Path, &Path)> {
        Some((
            &self.executable,
            self.entrypoint.as_deref()?,
            self.npm_prefix.as_deref()?,
        ))
    }

    async fn verify_version(&self, path: &str, profile: &Path) -> Result<(), Problem> {
        let mut command = self.command(path, profile, profile, false);
        let output = time::timeout(RPC_TIMEOUT, command.arg("--version").output())
            .await
            .map_err(|_| Problem::PiIncompatible)?
            .map_err(|_| Problem::PiIncompatible)?;
        let version = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() || !compatible_version(&version) {
            return Err(Problem::PiIncompatible);
        }
        Ok(())
    }

    fn command(&self, path: &str, profile: &Path, cwd: &Path, in_job: bool) -> Command {
        let mut command = if in_job {
            Command::new_in_job(&self.executable)
        } else {
            Command::new(&self.executable)
        };
        if let Some(entrypoint) = &self.entrypoint {
            command.arg(entrypoint);
        }
        command
            .current_dir(cwd)
            .env("PATH", path)
            .env("PI_CODING_AGENT_DIR", profile)
            .env("PI_OFFLINE", "1")
            .env("NO_PROXY", "127.0.0.1")
            .env_remove("NODE_OPTIONS")
            .env_remove("NODE_USE_ENV_PROXY")
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command
    }
}

pub(super) fn compatible_version(version: &str) -> bool {
    matches!(
        version_compare::compare(version.trim(), "1.6.0"),
        Ok(Cmp::Eq | Cmp::Gt)
    )
}
