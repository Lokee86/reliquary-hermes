mod credentials;
mod key_lifecycle;
pub(crate) mod master_key;
mod routes;

use crate::config_document::{ConfigDocument, ConfigObject};
use crate::device_auth::DeviceAuth;
use crate::model_config::invalid;
use crate::{
    CodexDeviceCode, ConfiguredRoutes, ConfiguredRuntimeError, Credential, CredentialId,
    CredentialsConfig, DeviceAuthError, ModelRoute, ModelSlot, SecretString,
};
use crate::{
    ConfiguredDecisionEndpoint, ConfiguredEmbeddingEndpoint, ConfiguredGeneralEndpoint,
    DecisionEndpoint, EmbeddingEndpoint, GeneralEndpoint, HostedEmbeddingInputSemantics,
};
use credentials::PREFIX;
use master_key::MasterKey;
use std::collections::BTreeSet;
use std::fmt;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// One explicit Switchboard embedding route with its nonsecret provider identity.
pub struct ResolvedEmbeddingRoute {
    pub endpoint: Arc<dyn EmbeddingEndpoint>,
    pub provider: String,
    pub input_semantics: HostedEmbeddingInputSemantics,
}

impl ResolvedEmbeddingRoute {
    /// Resolve only the embedding slot and its credential. No provider request is made.
    pub fn from_path(path: &Path) -> Result<Option<Self>, ConfiguredRuntimeError> {
        let Some((ModelRoute::Embedding(route), credentials)) = read_bound_route(
            path,
            ModelSlot::Embedding,
            "embedding credential is missing",
        )?
        else {
            return Ok(None);
        };
        let endpoint = ConfiguredEmbeddingEndpoint::from_route(&route, &credentials)
            .map_err(|_| ConfiguredRuntimeError::Setup { route: "embedding" })?;
        let provider = endpoint.provider_identity();
        Ok(Some(Self {
            endpoint: Arc::new(endpoint),
            provider,
            input_semantics: HostedEmbeddingInputSemantics::SearchQueryDocument,
        }))
    }
}

/// The explicit General Decision endpoint and its nonsecret route identity.
pub struct ResolvedDecisionRoute {
    pub endpoint: Arc<dyn DecisionEndpoint>,
    pub identity: String,
}

impl ResolvedDecisionRoute {
    /// Resolve only General Decision and its credential. No provider request is made.
    pub fn from_path(path: &Path) -> Result<Option<Self>, ConfiguredRuntimeError> {
        let slot = ModelSlot::GeneralDecision;
        let Some((ModelRoute::Decision(route), credentials)) =
            read_bound_route(path, slot, "General Decision credential is missing")?
        else {
            return Ok(None);
        };
        let endpoint =
            ConfiguredDecisionEndpoint::from_route(&route, &credentials).map_err(|_| {
                ConfiguredRuntimeError::Setup {
                    route: slot.label(),
                }
            })?;
        let binding = serde_json::json!([slot.object_key(), route.url, route.credential_id.0]);
        let digest = ring::digest::digest(&ring::digest::SHA256, binding.to_string().as_bytes());
        Ok(Some(Self {
            endpoint: Arc::new(endpoint),
            identity: hex::encode(digest.as_ref()),
        }))
    }
}

fn read_bound_route(
    path: &Path,
    slot: ModelSlot,
    missing_credential: &'static str,
) -> Result<Option<(ModelRoute, CredentialsConfig)>, ConfiguredRuntimeError> {
    let path = path
        .canonicalize()
        .map_err(|error| ConfiguredRuntimeError::Io(error.kind()))?;
    let document = ConfigDocument::read(&path)?;
    let Some(route) = routes::get(&document, slot)? else {
        return Ok(None);
    };
    let (id, _) = route.binding();
    let credential = format!("{PREFIX}{id}");
    if !document.0.contains_key(&credential) {
        return Err(credential_error(missing_credential));
    }
    let (_, credentials) = key_lifecycle::open_credentials(&path, &document, Some(&credential))?;
    Ok(Some((route, credentials)))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CredentialKind {
    ApiKey,
    ChatGptDeviceCode,
}

/// Switchboard-owned binary configuration and protected credential state.
pub struct ConfigFile {
    path: PathBuf,
    resolved_path: Option<PathBuf>,
    document: ConfigDocument,
    credentials: CredentialsConfig,
    master_key: Option<MasterKey>,
    dirty_credentials: BTreeSet<CredentialId>,
}

pub(crate) fn config_file_lock(path: &Path) -> std::io::Result<File> {
    key_lifecycle::lock(path)
}

pub(crate) fn config_destination(path: &Path) -> Result<PathBuf, ConfiguredRuntimeError> {
    key_lifecycle::new_destination(path)
}

impl fmt::Debug for ConfigFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigFile")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl ConfigFile {
    /// Resolve only an explicit Memory Context route and its credential.
    pub fn resolve_memory_context_from_path(
        path: &Path,
    ) -> Result<Option<Arc<dyn GeneralEndpoint>>, ConfiguredRuntimeError> {
        let slot = ModelSlot::MemoryContext;
        let Some((ModelRoute::General(route), credentials)) =
            read_bound_route(path, slot, "Memory Context credential is missing")?
        else {
            return Ok(None);
        };
        let endpoint = ConfiguredGeneralEndpoint::from_route_with_reasoning_effort(
            &route.endpoint,
            &credentials,
            route.reasoning_effort,
        )
        .map_err(|_| ConfiguredRuntimeError::Setup {
            route: slot.label(),
        })?;
        Ok(Some(Arc::new(endpoint)))
    }

    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            resolved_path: None,
            document: ConfigDocument::default(),
            credentials: CredentialsConfig::default(),
            master_key: None,
            dirty_credentials: BTreeSet::new(),
        }
    }

    pub fn open(path: &Path) -> Result<Self, ConfiguredRuntimeError> {
        let mut config = Self::new(path);
        let resolved = path
            .canonicalize()
            .map_err(|error| ConfiguredRuntimeError::Io(error.kind()))?;
        config.document = ConfigDocument::read(&resolved)?;
        if config
            .document
            .0
            .keys()
            .any(|name| name.starts_with(PREFIX))
        {
            let (key, credentials) =
                key_lifecycle::open_credentials(&resolved, &config.document, None)?;
            config.master_key = Some(key);
            config.credentials = credentials;
        }
        config.resolved_path = Some(resolved);
        Ok(config)
    }

    #[cfg(test)]
    pub(super) fn credentials_for_test(&mut self) -> &mut CredentialsConfig {
        &mut self.credentials
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn object(&self, name: &str) -> Option<&ConfigObject> {
        self.document.0.get(name)
    }

    /// Product owners set their own objects without interpreting Switchboard objects.
    pub fn set_product_object(
        &mut self,
        name: &str,
        object: ConfigObject,
    ) -> Result<(), ConfiguredRuntimeError> {
        if name.starts_with(PREFIX) || name.starts_with("models.") {
            return Err(invalid("configuration", "reserved Switchboard object key"));
        }
        self.document.0.insert(name.to_owned(), object);
        Ok(())
    }

    pub fn model(&self, slot: ModelSlot) -> Result<Option<ModelRoute>, ConfiguredRuntimeError> {
        routes::get(&self.document, slot)
    }

    pub fn set_model(
        &mut self,
        slot: ModelSlot,
        route: &ModelRoute,
    ) -> Result<(), ConfiguredRuntimeError> {
        let object = routes::encode(slot, route)?;
        self.document.0.insert(slot.object_key().to_owned(), object);
        Ok(())
    }

    pub fn clear_model(&mut self, slot: ModelSlot) {
        self.document.0.remove(slot.object_key());
    }

    pub fn credentials(&self) -> impl Iterator<Item = (&CredentialId, CredentialKind)> {
        self.credentials.entries.iter().map(|(id, credential)| {
            let kind = match credential {
                Credential::ApiKey { .. } => CredentialKind::ApiKey,
                Credential::CodexOAuth { .. } => CredentialKind::ChatGptDeviceCode,
            };
            (id, kind)
        })
    }

    pub fn add_api_key(&mut self, id: CredentialId, secret: SecretString) {
        self.dirty_credentials.insert(id.clone());
        self.credentials
            .entries
            .insert(id, Credential::ApiKey { secret });
    }

    pub fn remove_credential(&mut self, id: &CredentialId) -> Result<(), ConfiguredRuntimeError> {
        if !self.credentials.entries.contains_key(id) {
            return Err(credential_error("credential is missing"));
        }
        for slot in ModelSlot::ALL {
            if self
                .model(slot)?
                .is_some_and(|route| route.binding().0 == id)
            {
                return Err(ConfiguredRuntimeError::Credential {
                    route: slot.label(),
                    reason: "credential is in use",
                });
            }
        }
        self.credentials.entries.remove(id);
        self.dirty_credentials.remove(id);
        self.document.0.remove(&format!("{PREFIX}{id}"));
        Ok(())
    }

    pub fn login_codex(
        &mut self,
        id: CredentialId,
        on_code: impl FnOnce(&CodexDeviceCode),
    ) -> Result<(), ConfiguredRuntimeError> {
        self.login_codex_with(id, on_code, &DeviceAuth::new()?)
    }

    pub(super) fn login_codex_with(
        &mut self,
        id: CredentialId,
        on_code: impl FnOnce(&CodexDeviceCode),
        auth: &DeviceAuth,
    ) -> Result<(), ConfiguredRuntimeError> {
        let credential = auth.login(on_code)?;
        self.credentials.entries.insert(id.clone(), credential);
        self.dirty_credentials.insert(id);
        Ok(())
    }

    pub fn refresh_codex(&mut self, id: &CredentialId) -> Result<(), ConfiguredRuntimeError> {
        self.refresh_codex_with(id, |saved| DeviceAuth::new()?.refresh(saved))
    }

    pub(super) fn refresh_codex_with(
        &mut self,
        id: &CredentialId,
        refresh: impl FnOnce(&Credential) -> Result<Credential, DeviceAuthError>,
    ) -> Result<(), ConfiguredRuntimeError> {
        self.bind()?;
        let saved = self
            .credentials
            .entries
            .get(id)
            .ok_or_else(|| credential_error("credential is missing"))?;
        if !matches!(saved, Credential::CodexOAuth { .. }) {
            return Err(credential_error("credential is not Codex OAuth"));
        }
        let refreshed = refresh(saved)?;
        self.credentials.entries.insert(id.clone(), refreshed);
        self.dirty_credentials.insert(id.clone());
        Ok(())
    }

    pub fn bind(&self) -> Result<ConfiguredRoutes, ConfiguredRuntimeError> {
        self.bind_with_completion_limits(true)
    }

    /// Bind the completion routes without a local deadline or response size cap.
    pub fn bind_without_completion_limits(
        &self,
    ) -> Result<ConfiguredRoutes, ConfiguredRuntimeError> {
        self.bind_with_completion_limits(false)
    }

    fn bind_with_completion_limits(
        &self,
        completion_limited: bool,
    ) -> Result<ConfiguredRoutes, ConfiguredRuntimeError> {
        for slot in ModelSlot::ALL {
            let Some(route) = self.model(slot)? else {
                continue;
            };
            let (id, provider) = route.binding();
            if self.credentials.auth(id, provider).is_none() {
                let reason = if self.credentials.entries.contains_key(id) {
                    "credential has the wrong auth kind or is missing account data"
                } else {
                    "credential is missing"
                };
                return Err(ConfiguredRuntimeError::Credential {
                    route: slot.label(),
                    reason,
                });
            }
        }
        ConfiguredRoutes::bind(
            routes::decode(&self.document)?,
            &self.credentials,
            completion_limited,
        )
    }

    pub fn save(&mut self) -> Result<(), ConfiguredRuntimeError> {
        self.bind()?;
        let replace = self.resolved_path.is_some();
        let path = match &self.resolved_path {
            Some(path) => path.clone(),
            None => key_lifecycle::new_destination(&self.path)?,
        };
        let _lock = key_lifecycle::lock(&path)
            .map_err(|error| ConfiguredRuntimeError::Write(error.kind()))?;
        if !replace
            && path
                .try_exists()
                .map_err(|error| ConfiguredRuntimeError::Write(error.kind()))?
        {
            return Err(ConfiguredRuntimeError::Write(
                std::io::ErrorKind::AlreadyExists,
            ));
        }
        let mut document = self.document.clone();
        let has_credentials = !self.credentials.entries.is_empty();
        if !has_credentials {
            document.0.remove(credentials::ROUTE_AUTH_OBJECT);
            document.save(&path, replace)?;
            self.document = document;
            self.resolved_path = Some(path);
            self.dirty_credentials.clear();
            return Ok(());
        }
        let key = key_lifecycle::key_for_write(&path, self.master_key.as_ref())?;
        for id in &self.dirty_credentials {
            let name = format!("{PREFIX}{id}");
            let object = credentials::encode(&name, &self.credentials.entries[id], &key)
                .map_err(credential_error)?;
            document.0.insert(name, object);
        }
        let auth = credentials::authenticate_routes(&document, &key);
        document
            .0
            .insert(credentials::ROUTE_AUTH_OBJECT.to_owned(), auth);
        document.save(&path, replace)?;
        self.document = document;
        self.resolved_path = Some(path);
        self.master_key = Some(key);
        self.dirty_credentials.clear();
        Ok(())
    }
}

fn credential_error(reason: &'static str) -> ConfiguredRuntimeError {
    ConfiguredRuntimeError::Credential {
        route: "credentials",
        reason,
    }
}

#[cfg(test)]
mod tests;
