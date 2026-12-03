use reliquary_application::{VectorWorkflowError, prepare_compatibility_profile};
use reliquary_runtime_gateway::InsomniaWorkerConfig;
use reliquary_switchboard::{
    ConfiguredRoutes, DecisionConsumer, HostedModelRoute, HostedSwitchboardConfig, ModelSlot,
};
use reliquary_vectors::SwitchboardEmbeddingEndpoint;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use crate::{ConfiguredRuntimeError, ReliquaryConfig, RetrievalConfig};
pub use reliquary_switchboard::RuntimeEndpointFailure;
pub use reliquary_switchboard::{
    ConfiguredDecisionEndpoint, DecisionEndpoint, DecisionEndpointError, EmbeddingEndpoint,
    EmbeddingEndpointError, GeneralEndpoint, GeneralEndpointError, HostedEmbeddingInputSemantics,
    HostedInferenceIdentity,
};
pub use reliquary_vectors::{
    CompatibilityProbeReference, CompatibilityProfile, EmbeddingMode, VectorNormalization,
};
pub type SwitchboardEmbeddingMode = reliquary_switchboard::EmbeddingMode;

/// Offline-validated provider bundle for Root workflows.
pub struct ConfiguredRuntime {
    routes: ConfiguredRoutes,
    pub(crate) retrieval: RetrievalConfig,
}

impl fmt::Debug for ConfiguredRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfiguredRuntime")
            .field("readiness", &self.readiness())
            .finish()
    }
}

impl ConfiguredRuntime {
    pub(crate) fn new(routes: ConfiguredRoutes, retrieval: RetrievalConfig) -> Self {
        Self { routes, retrieval }
    }

    /// Opens CVCFG and resolves its OS-backed key and route bindings offline.
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, ConfiguredRuntimeError> {
        ReliquaryConfig::open(path)?.configured_runtime()
    }

    /// Bind host-owned inference transports without opening Reliquary CVCFG.
    ///
    /// Ordinary general and decision routes use the supplied general endpoint.
    /// Retrieval and worker behavior retain product defaults.
    pub fn hosted(
        general: Arc<dyn GeneralEndpoint>,
        embedding: Arc<dyn EmbeddingEndpoint>,
        identity: HostedInferenceIdentity,
    ) -> Result<Self, ConfiguredRuntimeError> {
        let routes = ConfiguredRoutes::hosted(general, embedding, identity)?;
        Ok(Self::new(routes, RetrievalConfig::default()))
    }

    /// Bind the persisted Switchboard route selections to host-owned transports.
    /// The resolvers must only select/build local adapters; network calls happen
    /// through the returned runtime or its explicit online probe.
    pub fn hosted_switchboard<C, E>(
        config: &HostedSwitchboardConfig,
        completion_resolver: C,
        embedding_resolver: E,
    ) -> Result<Self, ConfiguredRuntimeError>
    where
        C: FnMut(
            ModelSlot,
            &HostedModelRoute,
        ) -> Result<(String, Arc<dyn GeneralEndpoint>), ConfiguredRuntimeError>,
        E: FnMut(
            ModelSlot,
            &HostedModelRoute,
        ) -> Result<(String, Arc<dyn EmbeddingEndpoint>), ConfiguredRuntimeError>,
    {
        let routes =
            ConfiguredRoutes::hosted_switchboard(config, completion_resolver, embedding_resolver)?;
        Ok(Self::new(routes, RetrievalConfig::default()))
    }

    /// Bind an explicit Memory Context completion endpoint for the host.
    pub fn with_memory_context_endpoint(mut self, endpoint: Arc<dyn GeneralEndpoint>) -> Self {
        self.routes = self.routes.with_memory_context_endpoint(endpoint);
        self
    }

    /// Load the explicit Switchboard Memory Context slot without binding other routes.
    pub fn resolve_memory_context_from_path(
        path: &Path,
    ) -> Result<Option<Arc<dyn GeneralEndpoint>>, ConfiguredRuntimeError> {
        reliquary_switchboard::ConfigFile::resolve_memory_context_from_path(path)
    }

    /// Bind the hosted decision route for Observation Contribution and Verify.
    ///
    /// Pass a stable, nonsecret route identity that changes when the native
    /// route changes. Credential values and worker leases do not belong in it.
    pub fn with_native_perception_decision(
        mut self,
        endpoint: Arc<dyn DecisionEndpoint>,
        route_identity: &str,
    ) -> Result<Self, ConfiguredRuntimeError> {
        self.routes = self
            .routes
            .with_native_perception_decision(endpoint, route_identity)?;
        Ok(self)
    }

    /// Reports route availability and selection without contacting providers.
    pub fn readiness(&self) -> String {
        self.routes.readiness()
    }

    /// Explicitly probes each selected transport with synthetic input.
    pub fn online_probe(&self) -> Result<String, ConfiguredRuntimeError> {
        self.routes.online_probe()
    }

    /// Probe a single configured route with synthetic input.
    pub fn online_probe_route(&self, route: &str) -> Result<String, ConfiguredRuntimeError> {
        self.routes.online_probe_route(route)
    }

    /// Lease duration for configured worker claims, in nanoseconds.
    pub fn worker_lease_duration_ns(&self) -> i64 {
        InsomniaWorkerConfig::default().lease_duration_ns
    }

    /// Explicitly computes the configured embedding endpoint's compatibility
    /// profile with the existing bounded query and document probes.
    pub fn probe_embedding_profile(
        &self,
    ) -> Result<Option<CompatibilityProfile>, ConfiguredRuntimeError> {
        self.embedding_endpoint()
            .map(|endpoint| {
                prepare_compatibility_profile(&SwitchboardEmbeddingEndpoint::new(endpoint))
            })
            .transpose()
            .map_err(|error| ConfiguredRuntimeError::Probe {
                route: "embedding",
                failure: match error {
                    VectorWorkflowError::IncompatibleEndpoint => {
                        RuntimeEndpointFailure::InvalidConfiguration
                    }
                    _ => RuntimeEndpointFailure::RequestFailed,
                },
            })
    }

    pub(crate) fn general_endpoint(&self) -> Option<Arc<dyn GeneralEndpoint>> {
        self.routes.general_endpoint()
    }

    pub(crate) fn memory_context_endpoint(&self) -> Option<Arc<dyn GeneralEndpoint>> {
        self.routes.memory_context_endpoint()
    }

    pub(crate) fn insomnia_endpoint(&self) -> Option<Arc<dyn GeneralEndpoint>> {
        self.routes.insomnia_endpoint()
    }

    pub(crate) fn insomnia_ownership_endpoint(&self) -> Option<Arc<dyn GeneralEndpoint>> {
        self.routes.insomnia_ownership_endpoint()
    }

    pub(crate) fn dream_endpoint(&self) -> Option<Arc<dyn GeneralEndpoint>> {
        self.routes.dream_endpoint()
    }

    pub(crate) fn entity_endpoint(&self) -> Option<Arc<dyn GeneralEndpoint>> {
        self.routes.entity_endpoint()
    }

    pub(crate) fn entity_extraction_endpoint(&self) -> Option<Arc<dyn GeneralEndpoint>> {
        self.routes
            .entity_extraction_endpoint()
            .or_else(|| self.routes.insomnia_endpoint())
    }

    pub(crate) fn decision_endpoint(&self) -> Option<Arc<dyn DecisionEndpoint>> {
        self.routes.decision_endpoint(DecisionConsumer::Chronos)
    }

    pub(crate) fn decision_endpoint_for(
        &self,
        consumer: DecisionConsumer,
    ) -> Option<Arc<dyn DecisionEndpoint>> {
        self.routes.decision_endpoint(consumer)
    }

    pub(crate) fn embedding_endpoint(&self) -> Option<Arc<dyn EmbeddingEndpoint>> {
        self.routes.embedding_endpoint()
    }

    pub(crate) fn processing_route_identity(
        &self,
    ) -> reliquary_switchboard::ProcessingRouteIdentity {
        self.routes.processing_route_identity()
    }

    pub(crate) fn embedding_endpoint_for(&self, name: &str) -> Option<Arc<dyn EmbeddingEndpoint>> {
        (name == "embedding")
            .then(|| self.embedding_endpoint())
            .flatten()
    }
}
