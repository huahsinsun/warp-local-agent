mod config;
mod pi;
mod proxy;
pub(crate) mod updates;
mod windows_session;
mod wsl;

use std::borrow::Cow;
use std::path::PathBuf;

use ai_types::AIConversationId;
pub(crate) use config::{CredentialChange, ModelConfig, ModelEnvironment};
pub(crate) use pi::{Pi, PiEvent, PiToolResult};
use serde::{Deserialize, Serialize};
use warp_core::channel::ChannelState;
use warpui::{AppContext, SingletonEntity as _};
use wsl::{WslBinding, WslPrompt};

use crate::terminal::ShellLaunchData;
use crate::terminal::model::ansi::LocalAgentEnvironment;
use crate::terminal::model::session::active_session::ActiveSession;
use crate::terminal::model::session::{Session, SessionInfo};
use crate::terminal::model::terminal_model::{SubshellInitializationInfo, TerminalModel};
use crate::terminal::shell::ShellType;
use crate::terminal::warpify::settings::{WSL_IGNORE_REGEX, WSL_SUBSHELL_REGEX};
use crate::terminal::wsl::WslInfo;

pub(crate) fn is_enabled() -> bool {
    ChannelState::is_accountless()
}

pub(crate) fn capture_wsl_prompts(session: &SessionInfo) -> bool {
    is_enabled()
        && session.shell.shell_type() != ShellType::PowerShell
        && has_wsl_lineage(session.launch_data.as_ref(), session.subshell_info.as_ref())
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) enum ExecutionBinding {
    Windows { cwd: PathBuf, path: String },
    Wsl(WslBinding),
}

impl ExecutionBinding {
    pub(crate) async fn delete_session(&self, id: AIConversationId) -> Result<(), Problem> {
        match self {
            Self::Windows { .. } => windows_session::delete(&warp_core::paths::state_dir(), id)
                .map_err(|_| Problem::DeletionFailed),
            Self::Wsl(binding) => wsl::delete_session(&binding.prompt, id).await,
        }
    }
    pub fn capture(
        model: &TerminalModel,
        session: &ActiveSession,
        ctx: &AppContext,
    ) -> Result<Self, Problem> {
        let shell = session.session(ctx).ok_or(Problem::ShellNotReady)?;
        if is_ssh_session(&shell) {
            return Err(Problem::SshSession);
        }
        let (metadata, environment) = model
            .idle_local_agent_prompt(shell.id())
            .ok_or(Problem::ShellNotReady)?;
        if let Some(distro) = local_wsl_distro(&shell, ctx) {
            let Some(LocalAgentEnvironment::Wsl(encoded)) = environment else {
                return Err(Problem::WslPromptUnavailable(distro.to_owned()));
            };
            let prompt = WslPrompt::decode(encoded)
                .filter(|prompt| prompt.distro == distro && prompt.user == shell.user())
                .ok_or_else(|| Problem::WslPromptUnavailable(distro.to_owned()))?;
            let path = shell
                .shell()
                .shell_path()
                .as_ref()
                .filter(|path| wsl::absolute_path(path))
                .ok_or_else(|| Problem::WslPromptUnavailable(distro.to_owned()))?;
            let binding = Self::Wsl(WslBinding {
                prompt,
                shell: path.clone(),
            });
            updates::track(&binding, ctx);
            return Ok(binding);
        }
        if !shell.is_local()
            || shell.is_wsl()
            || shell.subshell_info().is_some()
            || !matches!(
                shell.launch_data(),
                Some(ShellLaunchData::Executable {
                    shell_type: ShellType::PowerShell,
                    ..
                })
            )
            || shell.shell().shell_type() != ShellType::PowerShell
        {
            return Err(Problem::UnsupportedSession);
        }

        let cwd = metadata
            .current_working_directory()
            .map(PathBuf::from)
            .filter(|cwd| cwd.is_absolute())
            .ok_or(Problem::WorkingDirectoryUnavailable)?;
        let Some(LocalAgentEnvironment::Windows { path }) = environment else {
            return Err(Problem::ShellNotReady);
        };
        let binding = Self::Windows {
            cwd,
            path: path.clone(),
        };
        updates::track(&binding, ctx);
        Ok(binding)
    }

    pub fn cwd(&self) -> Cow<'_, str> {
        match self {
            Self::Windows { cwd, .. } => cwd.to_string_lossy(),
            Self::Wsl(binding) => Cow::Borrowed(&binding.prompt.cwd),
        }
    }

    pub fn environment(&self) -> ModelEnvironment {
        match self {
            Self::Windows { .. } => ModelEnvironment::Windows,
            Self::Wsl(binding) => ModelEnvironment::Wsl {
                distro: binding.prompt.distro.clone(),
                user: binding.prompt.user.clone(),
            },
        }
    }
}

fn is_ssh_session(session: &Session) -> bool {
    session.is_ssh_wrapper_session()
        || session
            .subshell_info()
            .as_ref()
            .is_some_and(|info| info.ssh_connection_info.is_some())
}

fn has_wsl_lineage(
    launch: Option<&ShellLaunchData>,
    subshell: Option<&SubshellInitializationInfo>,
) -> bool {
    match subshell {
        None => matches!(launch, Some(ShellLaunchData::WSL { .. })),
        Some(info) => {
            let command = info.spawning_command.trim();
            info.ssh_connection_info.is_none()
                && WSL_SUBSHELL_REGEX.is_match(command)
                && !WSL_IGNORE_REGEX.is_match(command)
        }
    }
}

fn local_wsl_distro<'a>(session: &'a Session, ctx: &AppContext) -> Option<&'a str> {
    if is_ssh_session(session)
        || !matches!(
            session.shell().shell_type(),
            ShellType::Bash | ShellType::Zsh | ShellType::Fish
        )
    {
        return None;
    }
    let distro = session.wsl_distro_name()?;
    if !has_wsl_lineage(session.launch_data(), session.subshell_info().as_ref())
        || matches!(session.launch_data(), Some(ShellLaunchData::WSL { distro: launched }) if launched != distro)
    {
        return None;
    }
    let registered = ctx.has_singleton_model::<WslInfo>()
        && WslInfo::as_ref(ctx)
            .distributions()
            .any(|distribution| distribution.name == distro);
    registered.then_some(distro)
}

#[derive(Clone, Debug, thiserror::Error)]
pub(crate) enum Problem {
    #[error("Open Local Agent from a local Windows PowerShell or WSL terminal.")]
    UnsupportedSession,
    #[error("Open a new Local Agent conversation from a ready, idle PowerShell or WSL prompt.")]
    ShellNotReady,
    #[error("This is an SSH session. Open Local Agent from a local Windows or WSL terminal.")]
    SshSession,
    #[error(
        "Warp could not identify the current Linux user and working directory in WSL ({0}). Open Local Agent from a ready local prompt."
    )]
    WslPromptUnavailable(String),
    #[error("The original working directory in WSL ({0}) is unavailable.")]
    WslWorkingDirectoryUnavailable(String),
    #[error(
        "Warp could not start a local process as the original user in WSL ({0}). Check that the distribution and its systemd user manager are available."
    )]
    WslUnavailable(String),
    #[error(
        "Install Linux Pi on this terminal's PATH in WSL ({0}), then send the prompt again to recheck."
    )]
    WslPiMissing(String),
    #[error(
        "Update Linux Pi in WSL ({0}) to a version with the required RPC support, then send the prompt again to recheck."
    )]
    WslPiIncompatible(String),
    #[error("The original PowerShell working directory is unavailable.")]
    WorkingDirectoryUnavailable,
    #[error("Warp could not open this conversation's Pi session.")]
    SessionUnavailable,
    #[error(
        "Could not delete this conversation. Check that its original environment and history storage are available, then retry."
    )]
    DeletionFailed,
    #[error("Stop the active turn and wait for it to finish before deleting this conversation.")]
    DeletionBusy,
    #[error("This conversation is being deleted.")]
    DeletionInProgress,
    #[error(
        "The original execution environment is unavailable. Open a new Local Agent conversation from the terminal you want to use."
    )]
    OriginalEnvironmentUnavailable,
    #[error(
        "Warp could not save this prompt in local history. Send it again when local storage is available."
    )]
    HistoryUnavailable,
    #[error(
        "This conversation's Pi session is still in use. Send the prompt again once Pi has stopped."
    )]
    SessionBusy,
    #[error(
        "Install Pi for Windows on this terminal's PATH, then send the prompt again to recheck."
    )]
    PiMissing,
    #[error(
        "Update Pi for Windows to a version with the required RPC support, then send the prompt again to recheck."
    )]
    PiIncompatible,
    #[error("Warp is checking or updating Pi in {0}. Retry when the check finishes.")]
    PiUpdateInProgress(String),
    #[error("{0}")]
    PiUpdateRecovery(String),
    #[error(
        "Pi stopped before completing the turn. Check any files the turn may have changed before retrying."
    )]
    PiInterrupted,
    #[error("Warp could not confirm that all of this turn's processes stopped.")]
    StopUnconfirmed,
    #[error("Enter an HTTP or HTTPS model endpoint without credentials, a query, or a fragment.")]
    InvalidEndpoint,
    #[error("Save the endpoint before removing its API key.")]
    UnsavedEndpoint,
    #[error("Enter a model ID without whitespace.")]
    InvalidModel,
    #[error("Could not read or save the local model settings.")]
    SettingsUnavailable,
    #[error("The endpoint API key could not be read or saved in Windows secure storage.")]
    CredentialUnavailable,
    #[error("Enter an API key without spaces or control characters.")]
    InvalidCredential,
    #[error(
        "The local model endpoint is unreachable. Reconnect the tunnel and send the prompt again."
    )]
    EndpointUnavailable,
    #[error(
        "The local model endpoint rejected the request. Check the endpoint and model in Settings."
    )]
    EndpointRejected,
    #[error("The model endpoint is busy. Wait a moment before sending the prompt again.")]
    EndpointBusy,
    #[error("The local model endpoint rejected the credentials. Check the API key in Settings.")]
    EndpointUnauthorized,
}
