mod config;
mod pi;
mod proxy;

use std::path::PathBuf;

pub(crate) use config::{CredentialChange, ModelConfig};
pub(crate) use pi::{Pi, PiEvent, PiToolResult};
use warp_core::channel::ChannelState;
use warpui::AppContext;

use crate::terminal::ShellLaunchData;
use crate::terminal::model::session::active_session::ActiveSession;
use crate::terminal::shell::ShellType;

pub(crate) fn is_enabled() -> bool {
    ChannelState::is_accountless()
}

#[derive(Clone)]
pub(crate) struct ExecutionBinding {
    pub cwd: PathBuf,
    path: String,
}

impl ExecutionBinding {
    pub fn capture(session: &ActiveSession, ctx: &AppContext) -> Result<Self, Problem> {
        let shell_session = session.session(ctx).ok_or(Problem::UnsupportedSession)?;
        if !shell_session.is_local()
            || shell_session.is_ssh_wrapper_session()
            || shell_session.is_wsl()
            || !matches!(
                shell_session.launch_data(),
                Some(ShellLaunchData::Executable {
                    shell_type: ShellType::PowerShell,
                    ..
                })
            )
            || shell_session.shell().shell_type() != ShellType::PowerShell
        {
            return Err(Problem::UnsupportedSession);
        }

        let cwd = session
            .current_working_directory()
            .map(PathBuf::from)
            .filter(|cwd| cwd.is_absolute())
            .ok_or(Problem::WorkingDirectoryUnavailable)?;
        let path = shell_session
            .path()
            .as_ref()
            .filter(|path| !path.is_empty())
            .ok_or(Problem::UnsupportedSession)?
            .clone();
        Ok(Self { cwd, path })
    }
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
pub(crate) enum Problem {
    #[error("Open Local Agent from a bootstrapped Windows PowerShell terminal.")]
    UnsupportedSession,
    #[error("The original PowerShell working directory is unavailable.")]
    WorkingDirectoryUnavailable,
    #[error("Warp could not open this conversation's Pi session.")]
    SessionUnavailable,
    #[error(
        "Install Pi for Windows on this terminal's PATH, then send the prompt again to recheck."
    )]
    PiMissing,
    #[error(
        "Update Pi for Windows to a version with the required RPC support, then send the prompt again to recheck."
    )]
    PiIncompatible,
    #[error(
        "Pi stopped before completing the turn. Check any files the turn may have changed before retrying."
    )]
    PiInterrupted,
    #[error("Warp could not confirm that all of this turn's PowerShell processes stopped.")]
    StopUnconfirmed,
    #[error("Enter an HTTP or HTTPS model endpoint without credentials, a query, or a fragment.")]
    InvalidEndpoint,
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
    #[error("The local model endpoint rejected the credentials. Check the API key in Settings.")]
    EndpointUnauthorized,
}
