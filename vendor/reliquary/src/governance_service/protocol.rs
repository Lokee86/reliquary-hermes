//! Typed local requests for protected-owner clients.

use super::*;
use crate::{
    CompanionOAuthCallback, CompanionOAuthError, CompanionOAuthStart, GovernanceIpcEndpoint,
    GovernanceIpcError,
    governance_ipc::{GovernanceIpcConnection, GovernanceIpcListener},
    governance_oauth::CompanionOAuth,
};
use serde::de::DeserializeOwned;
use std::{collections::HashMap, sync::mpsc, thread};
use zeroize::Zeroizing;

mod context;
use context::ContextSlot;
pub use context::{GovernedContextId, GovernedContextOperation};

const MAX_SESSIONS: usize = 4096;
const MAX_WORKERS: usize = 8;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Request {
    HostChallenge,
    HostExchange(SignedHostHandoff),
    OAuthStart {
        redirect: String,
    },
    OAuthComplete {
        request: String,
        callback: CompanionOAuthCallback,
    },
    Check {
        token: String,
    },
    BeginContext {
        token: String,
        target: GovernedRelTarget,
        conversation: String,
        turn: String,
    },
    Context {
        token: String,
        id: GovernedContextId,
        operation: GovernedContextOperation,
    },
    Operate {
        token: String,
        target: GovernedRelTarget,
        operation: GovernedRelOperation,
    },
}

type Response = Result<Value, WireError>;

#[derive(Deserialize, Serialize)]
struct WireError {
    kind: ProductErrorKind,
    message: String,
}

impl From<ProductError> for WireError {
    fn from(error: ProductError) -> Self {
        Self {
            kind: error.kind(),
            message: error.message().to_owned(),
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Login {
    token: String,
    phy: OwnerId,
}

/// A daemon profile has one service and an optional standalone OAuth client.
/// Mercury handoffs use the same registered actor and REL operation boundary.
pub struct GovernedDaemon {
    service: GovernedService,
    oauth: Option<CompanionOAuth>,
    sessions: Mutex<HashMap<[u8; 32], GovernedPhySession>>,
    turns: Mutex<HashMap<GovernedContextId, ContextSlot>>,
}

impl GovernedService {
    /// Initialize a standalone profile after its owner signs in and the
    /// companion verifies the provider proof. Create the catalog only once.
    pub fn initialize_standalone(
        policy: &Path,
        profile: ProfileId,
        target: GovernedRelTarget,
        phy: OwnerId,
        client_id: String,
        client_secret: Option<String>,
        open_login: impl FnOnce(&str),
    ) -> Result<(), ProductError> {
        use reliquary_governance::{
            Assignment, MemberId, PolicyChange, PolicyMutation, ProfileConfig, RequestId,
            RoleDefinition, RoleId, ScopeDefinition, ScopeKind,
        };
        if policy.exists() {
            return Err(ProductError::new(
                ProductErrorKind::Conflict,
                "the policy catalog already exists",
            ));
        }
        let oauth = CompanionOAuth::google(client_id, client_secret).map_err(oauth_error)?;
        let loopback = crate::CompanionOAuthLoopback::bind().map_err(oauth_error)?;
        let start = oauth.start(&loopback.redirect_uri()).map_err(oauth_error)?;
        open_login(&start.authorization_url);
        let callback = loopback.receive(&start).map_err(oauth_error)?;
        let identity = oauth
            .complete(&start.request, callback)
            .map_err(oauth_error)?;

        let parent = policy.parent().unwrap_or_else(|| Path::new("."));
        let staged = tempfile::NamedTempFile::new_in(parent).map_err(io_error)?;
        let owner = MemberId::new();
        let role = RoleId::new();
        let rel = RelOwnerId::from_bytes(target.owner.as_bytes());
        let catalog = PolicyCatalog::create(
            staged.path(),
            ProfileConfig {
                id: profile,
                owner,
                owner_identity: identity,
                trusted_issuers: ["https://accounts.google.com".to_owned()].into(),
                teams_enabled: false,
            },
        )
        .map_err(policy_error)?;
        let operator = catalog.trusted_recovery_actor().map_err(policy_error)?;
        catalog
            .apply(
                &operator,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: catalog.revision().map_err(policy_error)?,
                    changes: vec![
                        PolicyChange::RegisterPhy {
                            member: owner,
                            owner: PhyOwnerId::from_bytes(phy.as_bytes()),
                        },
                        PolicyChange::RegisterRel { owner: rel },
                        PolicyChange::SetScope {
                            scope: target.scope,
                            definition: ScopeDefinition {
                                name: "General".into(),
                                kind: ScopeKind::General,
                                rels: [rel].into(),
                            },
                        },
                        PolicyChange::CreateRole {
                            role,
                            definition: RoleDefinition {
                                name: "Owner".into(),
                                tier: 1,
                                permissions: std::iter::once(Permission::Access)
                                    .chain(Permission::rel_operations())
                                    .collect(),
                                scopes: [target.scope].into(),
                            },
                        },
                        PolicyChange::AssignRole(Assignment {
                            member: owner,
                            scope: target.scope,
                            role,
                        }),
                    ],
                },
            )
            .map_err(policy_error)?;
        staged.as_file().sync_all().map_err(io_error)?;
        staged
            .persist_noclobber(policy)
            .map_err(|error| io_error(error.error))?;
        Ok(())
    }
}

impl GovernedDaemon {
    pub fn new(service: GovernedService) -> Self {
        Self {
            service,
            oauth: None,
            sessions: Mutex::new(HashMap::new()),
            turns: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_google_oauth(
        mut self,
        client_id: String,
        client_secret: Option<String>,
    ) -> Result<Self, ProductError> {
        self.oauth = Some(CompanionOAuth::google(client_id, client_secret).map_err(oauth_error)?);
        Ok(self)
    }

    /// Serve the profile-local IPC endpoint until the service is stopped.
    pub fn serve(&self) -> Result<(), ProductError> {
        let endpoint =
            GovernanceIpcEndpoint::for_profile(&self.service.directory, self.service.profile())
                .map_err(ipc_error)?;
        let mut listener = GovernanceIpcListener::bind(&endpoint).map_err(ipc_error)?;
        let (pending, receiver) = mpsc::sync_channel::<GovernanceIpcConnection>(MAX_WORKERS);
        let queue = Mutex::new(receiver);
        thread::scope(|workers| {
            workers.spawn(|| self.service.resume_registered_imports());
            for _ in 0..MAX_WORKERS {
                let receiver = &queue;
                workers.spawn(move || {
                    while let Some(mut connection) =
                        receiver.lock().ok().and_then(|queue| queue.recv().ok())
                    {
                        match connection.receive() {
                            Ok(request) => {
                                let reply = self.handle(request);
                                let _ = connection.reply(&reply);
                            }
                            Err(GovernanceIpcError::Connection) => {}
                            Err(error) => {
                                let reply: Response = Err(ipc_error(error).into());
                                let _ = connection.reply(&reply);
                            }
                        }
                    }
                });
            }
            let result = loop {
                match listener.accept() {
                    Ok(connection) => {
                        if pending.send(connection).is_err() {
                            break Err(unavailable());
                        }
                    }
                    Err(error) => break Err(ipc_error(error)),
                }
            };
            drop(pending);
            result
        })
    }

    fn handle(&self, request: Request) -> Response {
        self.respond(request).map_err(Into::into)
    }

    fn respond(&self, request: Request) -> Result<Value, ProductError> {
        match request {
            Request::HostChallenge => encode(self.service.begin_host_handoff()?),
            Request::HostExchange(proof) => {
                self.register(self.service.exchange_host_handoff(proof)?)
            }
            Request::OAuthStart { redirect } => {
                let oauth = self.oauth.as_ref().ok_or_else(oauth_unavailable)?;
                encode(oauth.start(&redirect).map_err(oauth_error)?)
            }
            Request::OAuthComplete { request, callback } => {
                let oauth = self.oauth.as_ref().ok_or_else(oauth_unavailable)?;
                let identity = oauth.complete(&request, callback).map_err(oauth_error)?;
                self.register(self.service.admit_standalone(&identity)?)
            }
            Request::Check { token } => {
                let session = self.session(&Zeroizing::new(token))?;
                self.service
                    .catalog
                    .with_admitted_publication(&session.actor, |revision| encode(revision.0))
                    .map_err(policy_error)?
            }
            Request::BeginContext {
                token,
                target,
                conversation,
                turn,
            } => self.begin_memory_context(&Zeroizing::new(token), target, &conversation, &turn),
            Request::Context {
                token,
                id,
                operation,
            } => self.memory_context(&Zeroizing::new(token), id, operation),
            Request::Operate {
                token,
                target,
                operation,
            } => {
                let session = self.session(&Zeroizing::new(token))?;
                // The operation places the response in this request's outbox
                // as part of its final authorization.
                let mut reply = None;
                self.service
                    .operate_rel(&session, target, operation, |value| reply = Some(value))?;
                reply.ok_or_else(unavailable)
            }
        }
    }

    fn register(&self, session: GovernedPhySession) -> Result<Value, ProductError> {
        let mut sessions = self.sessions.lock().map_err(|_| unavailable())?;
        sessions.retain(|_, active| active.is_unexpired());
        if sessions.len() >= MAX_SESSIONS {
            return Err(unavailable());
        }
        let mut randomness = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *randomness).map_err(|_| unavailable())?;
        let token = Zeroizing::new(hex::encode(&*randomness));
        let key = *blake3::hash(token.as_bytes()).as_bytes();
        let actor = session.actor;
        self.service
            .catalog
            .with_admitted_publication(&actor, |_| {
                if !session.is_unexpired() {
                    return Err(crate::governance_handoff::revoked());
                }
                let phy = session.phy();
                let reply = encode(Login {
                    token: token.to_string(),
                    phy,
                })?;
                sessions.insert(key, session);
                Ok(reply)
            })
            .map_err(policy_error)?
    }

    fn session(&self, token: &str) -> Result<GovernedPhySession, ProductError> {
        if token.len() != 64 {
            return Err(denied());
        }
        let fingerprint = *blake3::hash(token.as_bytes()).as_bytes();
        let mut sessions = self.sessions.lock().map_err(|_| unavailable())?;
        let session = sessions.get(&fingerprint).cloned().ok_or_else(denied)?;
        if !session.is_unexpired() {
            sessions.remove(&fingerprint);
            return Err(crate::governance_handoff::revoked());
        }
        Ok(session)
    }
}

/// An admitted registered PHY for requests to the configured service.
pub struct GovernedClientSession {
    token: Zeroizing<String>,
    phy: OwnerId,
}

impl GovernedClientSession {
    pub fn phy(&self) -> OwnerId {
        self.phy
    }
}

impl From<Login> for GovernedClientSession {
    fn from(login: Login) -> Self {
        Self {
            token: Zeroizing::new(login.token),
            phy: login.phy,
        }
    }
}

#[derive(Clone)]
pub struct GovernedClient {
    endpoint: GovernanceIpcEndpoint,
}

impl GovernedClient {
    pub fn for_profile(directory: &Path, profile: ProfileId) -> Result<Self, ProductError> {
        Ok(Self {
            endpoint: GovernanceIpcEndpoint::for_profile(directory, profile).map_err(ipc_error)?,
        })
    }

    /// Exchange a logged-in host identity using the profile's trusted key.
    /// The host is responsible for supplying only its verified OAuth claims.
    pub fn authenticate_host(
        &self,
        key: &HostHandoffKey,
        login_id: [u8; 16],
        issuer: &str,
        subject: &str,
    ) -> Result<GovernedClientSession, ProductError> {
        let challenge = self.call(&Request::HostChallenge)?;
        let proof =
            key.sign_verified_identity(challenge, login_id, issuer.into(), subject.into())?;
        self.call::<Login>(&Request::HostExchange(proof))
            .map(Into::into)
    }

    pub fn begin_standalone(&self, redirect: String) -> Result<CompanionOAuthStart, ProductError> {
        self.call(&Request::OAuthStart { redirect })
    }

    pub fn complete_standalone(
        &self,
        request: String,
        callback: CompanionOAuthCallback,
    ) -> Result<GovernedClientSession, ProductError> {
        self.call::<Login>(&Request::OAuthComplete { request, callback })
            .map(Into::into)
    }

    pub fn current_revision(&self, session: &GovernedClientSession) -> Result<u64, ProductError> {
        self.call(&Request::Check {
            token: session.token.to_string(),
        })
    }

    pub fn operate_rel(
        &self,
        session: &GovernedClientSession,
        target: GovernedRelTarget,
        operation: GovernedRelOperation,
    ) -> Result<Value, ProductError> {
        self.call(&Request::Operate {
            token: session.token.to_string(),
            target,
            operation,
        })
    }

    fn call<T: DeserializeOwned>(&self, request: &Request) -> Result<T, ProductError> {
        let response: Response = self.endpoint.call(request).map_err(ipc_error)?;
        let response = response.map_err(|error| ProductError::new(error.kind, error.message))?;
        serde_json::from_value(response).map_err(|_| unavailable())
    }
}

fn ipc_error(error: GovernanceIpcError) -> ProductError {
    ProductError::new(ProductErrorKind::Unavailable, error.to_string())
}

fn oauth_error(error: CompanionOAuthError) -> ProductError {
    ProductError::new(ProductErrorKind::Unauthorized, error.to_string())
}

fn oauth_unavailable() -> ProductError {
    ProductError::new(
        ProductErrorKind::Unsupported,
        "standalone sign-in is not configured for this profile",
    )
}

#[cfg(any(test, feature = "test-support"))]
impl GovernedDaemon {
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn serve_fixture(
        &self,
        requests: usize,
        ready: impl FnOnce(),
    ) -> Result<(), GovernanceIpcError> {
        let endpoint =
            GovernanceIpcEndpoint::for_profile(&self.service.directory, self.service.profile())?;
        let listener = GovernanceIpcListener::bind(&endpoint)?;
        ready();
        self.serve_test_requests(listener, requests)
    }

    pub(super) fn serve_test_requests(
        &self,
        mut listener: GovernanceIpcListener,
        requests: usize,
    ) -> Result<(), GovernanceIpcError> {
        for _ in 0..requests {
            listener.serve_one(|request| self.handle(request))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
