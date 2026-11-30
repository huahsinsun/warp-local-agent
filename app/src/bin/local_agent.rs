#![cfg_attr(all(windows, feature = "release_bundle"), windows_subsystem = "windows")]

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    use warp_core::{channel::ChannelState, features::DEBUG_FLAGS};

    let mut state = ChannelState::windows_local_agent();
    if cfg!(debug_assertions) {
        state = state.with_additional_features(DEBUG_FLAGS);
    }
    ChannelState::set(state);

    warp::run()
}

#[cfg(not(windows))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("Warp Local Agent is available on Windows.")
}
