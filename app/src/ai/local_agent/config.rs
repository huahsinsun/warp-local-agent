use std::fs;
use std::io::{self, Write as _};
use std::path::PathBuf;

use reqwest::header::HeaderValue;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use url::Url;
use warpui::AppContext;
use warpui_extras::secure_storage::{self, AppContextExt as _};

use super::{Problem, local_wsl_distro};
use crate::terminal::model::session::Session;

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum ModelEnvironment {
    Windows,
    Wsl { distro: String, user: String },
}

impl ModelEnvironment {
    pub fn from_wsl_session(session: &Session, ctx: &AppContext) -> Option<Self> {
        Some(Self::Wsl {
            distro: local_wsl_distro(session, ctx)?.to_owned(),
            user: session.user().to_owned(),
        })
    }

    pub fn label(&self) -> String {
        match self {
            Self::Windows => "Windows PowerShell".to_owned(),
            Self::Wsl { distro, user } => format!("WSL · {distro} · {user}"),
        }
    }

    pub(super) fn name(&self) -> String {
        match self {
            Self::Windows => "windows".to_owned(),
            Self::Wsl { distro, user } => {
                let identity = format!("{distro}\0{user}");
                format!("wsl-{:x}", Sha256::digest(identity.as_bytes()))
            }
        }
    }

    fn config_file(&self) -> PathBuf {
        warp_core::paths::state_dir()
            .join("local-agent")
            .join(format!("{}.json", self.name()))
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct ModelConfig {
    pub endpoint: String,
    pub model: String,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            endpoint: "http://127.0.0.1:18000/v1".to_owned(),
            model: "qwen38".to_owned(),
        }
    }
}

pub(crate) enum CredentialChange<'a> {
    Keep,
    Set(&'a str),
    Remove,
}

impl ModelConfig {
    pub fn load(environment: &ModelEnvironment) -> Result<Self, Problem> {
        match fs::read(environment.config_file()) {
            Ok(data) => serde_json::from_slice::<Self>(&data)
                .map_err(|_| Problem::SettingsUnavailable)?
                .validated(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(_) => Err(Problem::SettingsUnavailable),
        }
    }

    pub fn validated(mut self) -> Result<Self, Problem> {
        let endpoint = Url::parse(self.endpoint.trim().trim_end_matches('/'))
            .map_err(|_| Problem::InvalidEndpoint)?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(Problem::InvalidEndpoint);
        }
        let model = self.model.trim();
        if model.is_empty() || model.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(Problem::InvalidModel);
        }
        self.endpoint = endpoint.to_string();
        self.model = model.to_owned();
        Ok(self)
    }

    pub fn save(
        self,
        environment: &ModelEnvironment,
        credential: CredentialChange<'_>,
        ctx: &AppContext,
    ) -> Result<(), Problem> {
        let config = self.validated()?;
        let file = environment.config_file();
        let directory = file.parent().ok_or(Problem::SettingsUnavailable)?;
        fs::create_dir_all(directory).map_err(|_| Problem::SettingsUnavailable)?;
        let mut temp =
            tempfile::NamedTempFile::new_in(directory).map_err(|_| Problem::SettingsUnavailable)?;
        serde_json::to_writer(&mut temp, &config).map_err(|_| Problem::SettingsUnavailable)?;
        temp.flush().map_err(|_| Problem::SettingsUnavailable)?;

        let key = config.storage_key(environment);
        let storage = ctx.secure_storage();
        let previous = match credential {
            CredentialChange::Keep => None,
            CredentialChange::Set(value) => {
                authorization_header(value)?;
                let previous = read_credential(storage, &key)?;
                storage
                    .write_value(&key, value)
                    .map_err(|_| Problem::CredentialUnavailable)?;
                Some(previous)
            }
            CredentialChange::Remove => {
                let previous = read_credential(storage, &key)?;
                if previous.is_some() {
                    storage
                        .remove_value(&key)
                        .map_err(|_| Problem::CredentialUnavailable)?;
                }
                Some(previous)
            }
        };
        if temp.persist(&file).is_err() {
            if let Some(previous) = previous {
                let result = match previous {
                    Some(value) => storage.write_value(&key, &value),
                    None => storage.remove_value(&key),
                };
                if result.is_err_and(|error| !matches!(error, secure_storage::Error::NotFound)) {
                    return Err(Problem::CredentialUnavailable);
                }
            }
            return Err(Problem::SettingsUnavailable);
        }
        Ok(())
    }

    pub fn authorization(
        &self,
        environment: &ModelEnvironment,
        ctx: &AppContext,
    ) -> Result<Option<HeaderValue>, Problem> {
        read_credential(ctx.secure_storage(), &self.storage_key(environment))?
            .map(|value| authorization_header(&value))
            .transpose()
    }

    pub fn has_credential(
        &self,
        environment: &ModelEnvironment,
        ctx: &AppContext,
    ) -> Result<bool, Problem> {
        Ok(read_credential(ctx.secure_storage(), &self.storage_key(environment))?.is_some())
    }

    pub(super) fn chat_completions_url(&self) -> Result<Url, Problem> {
        let mut url = Url::parse(&self.endpoint).map_err(|_| Problem::InvalidEndpoint)?;
        url.path_segments_mut()
            .map_err(|()| Problem::InvalidEndpoint)?
            .pop_if_empty()
            .extend(["chat", "completions"]);
        Ok(url)
    }

    fn storage_key(&self, environment: &ModelEnvironment) -> String {
        format!(
            "local-agent-{}-{:x}",
            environment.name(),
            Sha256::digest(self.endpoint.as_bytes())
        )
    }
}

fn read_credential(
    storage: &dyn secure_storage::SecureStorage,
    key: &str,
) -> Result<Option<String>, Problem> {
    match storage.read_value(key) {
        Ok(value) => Ok((!value.is_empty()).then_some(value)),
        Err(secure_storage::Error::NotFound) => Ok(None),
        Err(_) => Err(Problem::CredentialUnavailable),
    }
}

fn authorization_header(value: &str) -> Result<HeaderValue, Problem> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(Problem::InvalidCredential);
    }
    let mut header = HeaderValue::from_str(&format!("Bearer {value}"))
        .map_err(|_| Problem::InvalidCredential)?;
    header.set_sensitive(true);
    Ok(header)
}
