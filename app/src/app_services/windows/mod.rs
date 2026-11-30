use registry::register_uri_handler;
use warp_core::channel::{Channel, ChannelState};
#[cfg(feature = "release_bundle")]
use warp_errors::report_error;
use warpui::AppContext;
#[cfg(feature = "release_bundle")]
use {
    service_impl::forward_uri_to_sole_running_instance,
    single_instance_manager::SingleInstanceManager, thiserror::Error, url::Url,
};

mod registry;
#[cfg(feature = "release_bundle")]
mod service_impl;
#[cfg(feature = "release_bundle")]
mod single_instance_manager;

#[derive(Error, Debug)]
#[cfg(feature = "release_bundle")]
pub enum StartupArgsForwardingError {
    #[error("should not forward arguments after an auto-update")]
    IgnoredAfterAutoUpdate,
    /// The crash recovery watcher process, spawned by the main instance on
    /// every launch, must not forward a new-window URL back to its parent,
    /// which would open a duplicate window.
    #[error("should not forward arguments from the crash recovery process")]
    IgnoredForCrashRecoveryProcess,
    #[error("there is no other instance of Warp")]
    NoExistingInstance,
    #[error("failed to construct url")]
    CouldNotCreateUrl(#[from] url::ParseError),
    #[error("IPC Client failed to send message")]
    IpcError(#[from] ipc::ClientError),
    #[error("Win32 error")]
    WindowsError(#[from] windows::core::Error),
}

#[cfg(feature = "release_bundle")]
pub fn pass_startup_args_to_existing_instance(
    args: &warp_cli::AppArgs,
) -> Result<(), StartupArgsForwardingError> {
    if args.finish_update {
        return Err(StartupArgsForwardingError::IgnoredAfterAutoUpdate);
    }
    if crate::crash_recovery::is_crash_recovery_process(args) {
        return Err(StartupArgsForwardingError::IgnoredForCrashRecoveryProcess);
    }
    if SingleInstanceManager::is_sole_running_instance()? {
        return Err(StartupArgsForwardingError::NoExistingInstance);
    }

    warpui::r#async::block_on(async {
        if args.urls.is_empty() {
            // If there are no URLs on the command line, send one to open a new
            // window using the same current working directory as this process.
            let mut url = Url::parse(&format!(
                "{}://action/new_window",
                ChannelState::url_scheme()
            ))?;
            if let Ok(current_dir) = std::env::current_dir() {
                match current_dir.into_os_string().into_string() {
                    Ok(current_dir) => {
                        url.query_pairs_mut().append_pair("path", &current_dir);
                    }
                    Err(os_string) => {
                        report_error!(
                            "Failed to convert OsString to String",
                            extra: { "os_string" => ?os_string }
                        );
                    }
                }
            }

            forward_uri_to_sole_running_instance(vec![url]).await?
        } else {
            forward_uri_to_sole_running_instance(args.urls.clone()).await?
        }

        Ok(())
    })
}

pub(super) fn init(_ctx: &mut AppContext) {
    if ChannelState::channel() == Channel::Integration {
        return;
    }
    #[cfg(feature = "release_bundle")]
    _ctx.add_singleton_model(SingleInstanceManager::new);
    // The Local Agent installer owns this registration, including uninstall cleanup.
    if !ChannelState::is_windows_local_agent()
        && (!ChannelState::is_accountless() || ChannelState::data_profile().is_none())
    {
        register_uri_handler();
    }
}
