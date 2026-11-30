use std::io::ErrorKind;
use std::net::{SocketAddr, TcpListener};

use warp::integration_testing::step::new_step_with_default_assertions;
use warp::integration_testing::terminal::{
    execute_echo_str, wait_until_bootstrapped_single_pane_for_tab,
};
use warp_core::channel::ChannelState;
use warp_server_auth::auth_state::AuthStateProvider;
use warpui_core::SingletonEntity;
use warpui_core::integration::AssertionOutcome;

use crate::Builder;

pub fn test_accountless_terminal_with_reachable_server() -> Builder {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let mut first_peer = None;

    accountless_terminal(server.local_addr().unwrap()).with_step(
        new_step_with_default_assertions("Inspect connections to the listening Warp service")
            .add_named_assertion("Warp made no connections", move |_, _| {
                if first_peer.is_none() {
                    match server.accept() {
                        Ok((_, peer)) => first_peer = Some(peer),
                        Err(err) if err.kind() == ErrorKind::WouldBlock => {}
                        Err(err) => {
                            return AssertionOutcome::failure(format!(
                                "Could not inspect Warp connections: {err}"
                            ));
                        }
                    }
                }
                match first_peer {
                    Some(peer) => {
                        AssertionOutcome::failure(format!("Unexpected Warp connection from {peer}"))
                    }
                    None => AssertionOutcome::Success,
                }
            }),
    )
}

pub fn test_accountless_terminal_with_unreachable_server() -> Builder {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    drop(server);
    accountless_terminal(addr)
}

fn accountless_terminal(addr: SocketAddr) -> Builder {
    Builder::new()
        .with_isolated_windows_profile()
        .with_setup(move |_| {
            ChannelState::enable_accountless();
            ChannelState::override_server_root_url(format!("http://{addr}")).unwrap();
            ChannelState::override_ws_server_url(format!("ws://{addr}/graphql/v2")).unwrap();
        })
        .with_step(wait_until_bootstrapped_single_pane_for_tab(0))
        .with_step(execute_echo_str(0, "accountless terminal is ready"))
        .with_step(
            new_step_with_default_assertions("Use the terminal without a Warp account")
                .add_named_assertion("No Warp account session", |app, _| {
                    if app.read(|ctx| AuthStateProvider::as_ref(ctx).get().is_logged_in()) {
                        return AssertionOutcome::failure(
                            "Expected no Warp account session".into(),
                        );
                    }
                    AssertionOutcome::Success
                }),
        )
}
