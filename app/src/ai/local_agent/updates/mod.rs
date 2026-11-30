mod process;
mod state;

use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::time;
use warpui::AppContext;

use self::process::{Report, Runner};
use self::state::{Attempt, Failure, Recovery, State, Status, Store};
use super::wsl::WslPrompt;
use super::{ExecutionBinding, ModelEnvironment, Problem};

static TARGETS: LazyLock<Mutex<HashMap<String, Target>>> = LazyLock::new(Mutex::default);
static CHANGES: LazyLock<watch::Sender<()>> = LazyLock::new(|| watch::channel(()).0);
const POLL_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
enum Target {
    Windows {
        path: String,
    },
    Wsl {
        distro: String,
        user: String,
        uid: u32,
        path: String,
    },
}

impl Target {
    fn environment(&self) -> ModelEnvironment {
        match self {
            Self::Windows { .. } => ModelEnvironment::Windows,
            Self::Wsl { distro, user, .. } => ModelEnvironment::Wsl {
                distro: distro.clone(),
                user: user.clone(),
            },
        }
    }
}

impl From<&ExecutionBinding> for Target {
    fn from(binding: &ExecutionBinding) -> Self {
        match binding {
            ExecutionBinding::Windows { path, .. } => Self::Windows { path: path.clone() },
            ExecutionBinding::Wsl(binding) => {
                let WslPrompt {
                    distro,
                    user,
                    uid,
                    path,
                    ..
                } = &binding.prompt;
                Self::Wsl {
                    distro: distro.clone(),
                    user: user.clone(),
                    uid: *uid,
                    path: path.clone(),
                }
            }
        }
    }
}

fn directory() -> PathBuf {
    warp_core::paths::state_dir()
        .join("local-agent")
        .join("pi-updates")
}

fn store(environment: &ModelEnvironment) -> Store {
    Store::new(&directory(), &environment.name())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) fn automatic_enabled() -> bool {
    directory()
        .join("disabled")
        .try_exists()
        .is_ok_and(|disabled| !disabled)
}

pub(crate) fn toggle_automatic() -> io::Result<()> {
    let directory = directory();
    let disabled = directory.join("disabled");
    if automatic_enabled() {
        fs::create_dir_all(&directory)?;
        File::create(disabled)?;
    } else {
        match fs::remove_file(disabled) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            result => result?,
        }
    }
    Ok(())
}

fn maintenance_allowed() -> bool {
    // Integration tests may intentionally launch an existing system Pi to exercise RPC.
    #[cfg(feature = "integration_tests")]
    if warp_core::paths::has_isolated_windows_test_profile() {
        return false;
    }
    true
}

pub(crate) fn initialize(ctx: &AppContext) {
    if !super::is_enabled() || !maintenance_allowed() {
        return;
    }
    let Ok(entries) = fs::read_dir(directory()) else {
        return;
    };
    for entry in entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "target"))
    {
        if let Ok(bytes) = fs::read(entry.path())
            && let Ok(target) = serde_json::from_slice::<Target>(&bytes)
        {
            track_target(target, ctx);
        }
    }
}

pub(crate) fn track(binding: &ExecutionBinding, ctx: &AppContext) {
    if !maintenance_allowed() {
        return;
    }
    let target = Target::from(binding);
    let environment = target.environment();
    let known = TARGETS.lock().get(&environment.name()) == Some(&target);
    if !known {
        let record = target.clone();
        ctx.background_executor()
            .spawn(async move {
                let _ = remember_target(&record);
            })
            .detach();
        track_target(target, ctx);
    }
}

fn remember_target(target: &Target) -> io::Result<()> {
    let directory = directory();
    fs::create_dir_all(&directory)?;
    let mut file = tempfile::NamedTempFile::new_in(&directory)?;
    serde_json::to_writer(file.as_file_mut(), target)?;
    file.persist(directory.join(format!("{}.target", target.environment().name())))?;
    Ok(())
}

fn track_target(target: Target, ctx: &AppContext) {
    let key = target.environment().name();
    if TARGETS.lock().insert(key.clone(), target).is_some() {
        return;
    }
    ctx.background_executor()
        .spawn(async move {
            loop {
                // Give the foreground conversation the first chance to acquire its Pi lease.
                time::sleep(POLL_INTERVAL).await;
                if automatic_enabled() {
                    let target = TARGETS.lock().get(&key).cloned();
                    if let Some(target) = target {
                        let _ = check(target, false).await;
                    }
                }
            }
        })
        .detach();
}

pub(crate) fn environments() -> Vec<ModelEnvironment> {
    let mut environments: Vec<_> = TARGETS.lock().values().map(Target::environment).collect();
    environments.sort_by_key(|environment| {
        (
            matches!(environment, ModelEnvironment::Wsl { .. }),
            environment.label(),
        )
    });
    environments
}

pub(crate) fn changes() -> impl futures::Stream<Item = ()> {
    futures::stream::unfold(CHANGES.subscribe(), |mut receiver| async {
        receiver.changed().await.ok()?;
        Some(((), receiver))
    })
}

pub(crate) async fn retry(environment: ModelEnvironment) -> String {
    let target = TARGETS.lock().get(&environment.name()).cloned();
    let Some(target) = target.filter(|_| maintenance_allowed()) else {
        return "Open Local Agent in this environment first so Warp can find its Pi installation."
            .to_owned();
    };
    match check(target, true).await {
        Ok(Some(status)) => status,
        Ok(None) => status(&environment),
        Err(_) => "Warp could not read or save Pi update status.".to_owned(),
    }
}

pub(crate) fn status(environment: &ModelEnvironment) -> String {
    match store(environment).load() {
        Ok(state) => describe(&state, environment),
        Err(_) => "Warp could not read Pi update status.".to_owned(),
    }
}

fn describe(state: &State, environment: &ModelEnvironment) -> String {
    match &state.status {
        Status::Unchecked => "Waiting for an idle Pi installation.".to_owned(),
        Status::Checking => {
            if store(environment).try_lease(true).is_ok_and(|lock| lock.is_none()) {
                "Checking and verifying Pi…".to_owned()
            } else {
                "The previous Pi update was interrupted. Retry to recheck the installation.".to_owned()
            }
        }
        Status::Finished(Attempt::Busy) => "Pi is in use. Close active Pi panels or terminal sessions to update.".to_owned(),
        Status::Finished(Attempt::Unavailable) => "The execution environment is unavailable. Open it in Warp to retry.".to_owned(),
        Status::Finished(Attempt::Unsupported) => "Warp could not verify a writable Pi installation it can update. Update Pi with its original installer or package manager, then retry.".to_owned(),
        Status::Finished(Attempt::Current(version)) => format!("Pi {version} is up to date and compatible."),
        Status::Finished(Attempt::Updated(version)) => format!("Updated Pi to {version} and verified RPC compatibility."),
        Status::Finished(Attempt::Failed { reason, version }) => {
            let failure = match reason {
                Failure::Release => "Warp could not check or download the Pi release.",
                Failure::PackageManager => "The Pi package manager reported an update failure.",
                Failure::Other => "Warp could not update Pi.",
            };
            version.as_ref().map_or_else(|| failure.to_owned(), |version| format!("{failure} Pi {version} is still compatible."))
        }
        Status::Finished(Attempt::Interrupted) => {
            "The Pi update was interrupted. Retry to recheck the installation.".to_owned()
        }
        Status::Finished(Attempt::Incompatible) => repair_message(environment, state.recovery.as_ref()),
    }
}

fn repair_message(environment: &ModelEnvironment, recovery: Option<&Recovery>) -> String {
    let label = environment.label();
    let Some(recovery) = recovery else {
        return format!(
            "Pi in {label} failed the RPC check after an update. Reinstall a compatible version of Pi, then retry."
        );
    };
    let Recovery { version, root } = recovery;
    match environment {
        ModelEnvironment::Windows => {
            let prefix = root.replace('\'', "''");
            format!(
                "Pi in {label} failed the RPC check. With Pi closed, restore the last compatible version using `npm install --global --ignore-scripts --prefix '{prefix}' '@earendil-works/pi-coding-agent@{version}'`, then retry."
            )
        }
        ModelEnvironment::Wsl { .. } => {
            format!(
                "Pi in {label} failed the RPC check. With Pi closed, restore the compatible release {version} by setting {root}/current-version to {version}, then retry."
            )
        }
    }
}

pub(super) fn launch_error(binding: &ExecutionBinding, problem: Problem) -> Problem {
    if !matches!(
        problem,
        Problem::PiMissing
            | Problem::PiIncompatible
            | Problem::WslPiMissing(_)
            | Problem::WslPiIncompatible(_)
    ) {
        return problem;
    }
    let environment = binding.environment();
    let Ok(state) = store(&environment).load() else {
        return problem;
    };
    if state.status.requires_recheck() {
        Problem::PiUpdateRecovery(repair_message(&environment, state.recovery.as_ref()))
    } else {
        problem
    }
}

pub(super) fn needs_recovery_check(binding: &ExecutionBinding) -> bool {
    store(&binding.environment())
        .load()
        .is_ok_and(|state| state.status.requires_recheck())
}

pub(super) fn panel_lease(binding: &ExecutionBinding) -> Result<File, Problem> {
    let environment = binding.environment();
    let store = store(&environment);
    store
        .try_lease(true)
        .map_err(|_| Problem::SettingsUnavailable)?
        .ok_or_else(|| Problem::PiUpdateInProgress(environment.label()))
}

async fn check(target: Target, manual: bool) -> io::Result<Option<String>> {
    let environment = target.environment();
    let store = store(&environment);
    if !store
        .load()?
        .should_check(now(), automatic_enabled(), manual)
    {
        return Ok(None);
    }
    let Some(_lease) = store.try_lease(false)? else {
        return Ok(manual
            .then(|| "Pi is in use or another Warp window is checking for updates.".to_owned()));
    };
    let mut state = store.load()?;
    if !state.should_check(now(), automatic_enabled(), manual) {
        return Ok(None);
    }
    let previous = state.status.clone();
    let result = match Runner::start(&target).await {
        Ok(mut runner) => {
            let result = match runner.prepare().await {
                Report::Prepared { version, root } => {
                    if !manual && !automatic_enabled() {
                        runner.stop().await;
                        return Ok(None);
                    }
                    if let Some(version) = version {
                        state.recovery = Some(Recovery { version, root });
                    }
                    state.begin(now());
                    store.save(&state)?;
                    CHANGES.send_replace(());
                    match runner.update().await {
                        Report::Incompatible {
                            previous_available: Some(false),
                        } => {
                            state.recovery = None;
                            Attempt::Incompatible
                        }
                        report => report.into_attempt(),
                    }
                }
                report => report.into_attempt(),
            };
            runner.stop().await;
            result
        }
        Err(result) => result,
    };
    if matches!(
        result,
        Attempt::Busy | Attempt::Unavailable | Attempt::Unsupported
    ) {
        state.status = previous;
    }
    state.finish(now(), result);
    store.save(&state)?;
    CHANGES.send_replace(());
    Ok(manual.then(|| describe(&state, &environment)))
}
