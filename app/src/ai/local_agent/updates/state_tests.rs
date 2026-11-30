use tempfile::tempdir;

use super::{Attempt, Failure, Recovery, State, Status, Store};

#[test]
fn successful_check_is_shared_for_one_day() {
    let directory = tempdir().unwrap();
    let first_window = Store::new(directory.path(), "windows");
    let second_window = Store::new(directory.path(), "windows");
    let mut state = first_window.load().unwrap();
    state.begin(100);
    state.finish(101, Attempt::Current("1.7.0".to_owned()));
    first_window.save(&state).unwrap();

    let state = second_window.load().unwrap();

    assert!(!state.should_check(86_500, true, false));
    assert!(state.should_check(86_501, true, false));
    assert!(state.should_check(102, false, true));
}

#[test]
fn a_panel_prevents_maintenance_in_its_environment() {
    let directory = tempdir().unwrap();
    let windows = Store::new(directory.path(), "windows");
    let wsl = Store::new(directory.path(), "wsl-ubuntu");
    let panel = windows.try_lease(true).unwrap().unwrap();

    assert!(windows.try_lease(false).unwrap().is_none());
    assert!(wsl.try_lease(false).unwrap().is_some());
    drop(panel);
    let update = windows.try_lease(false).unwrap().unwrap();
    assert!(windows.try_lease(true).unwrap().is_none());
    drop(update);
    assert!(windows.try_lease(true).unwrap().is_some());
}

#[test]
fn interrupted_update_can_be_retried_with_the_previous_version() {
    let directory = tempdir().unwrap();
    let store = Store::new(directory.path(), "wsl-ubuntu");
    let mut state = State {
        recovery: Some(Recovery {
            root: "/install".to_owned(),
            version: "1.6.0".to_owned(),
        }),
        ..State::default()
    };
    state.begin(100);
    store.save(&state).unwrap();

    let state = store.load().unwrap();

    assert_eq!(state.status, Status::Checking);
    assert_eq!(state.recovery.unwrap().version, "1.6.0");
}

#[test]
fn a_missing_package_after_interruption_keeps_recovery_information() {
    let mut state = State {
        recovery: Some(Recovery {
            root: "C:/npm".to_owned(),
            version: "1.7.0".to_owned(),
        }),
        ..State::default()
    };
    state.begin(100);
    state.finish(101, Attempt::Unsupported);

    assert_eq!(state.status, Status::Finished(Attempt::Incompatible));
    assert_eq!(state.recovery.unwrap().version, "1.7.0");
}

#[test]
fn failures_back_off_until_a_manual_retry_or_the_next_check() {
    let mut state = State::default();
    state.finish(100, Attempt::Interrupted);
    state.finish(
        1_000,
        Attempt::Failed {
            reason: Failure::Release,
            version: Some("1.6.0".to_owned()),
        },
    );

    assert!(!state.should_check(2_799, true, false));
    assert!(state.should_check(2_800, true, false));
    assert!(!state.should_check(10_000, false, false));
    assert!(state.should_check(1_001, false, true));
}
