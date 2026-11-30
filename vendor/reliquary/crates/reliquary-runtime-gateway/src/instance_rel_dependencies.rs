use super::*;
use reliquary_owner_session::{RelDependencyDeclaration, canonical_rel_dependency_ids};

/// The trusted host's selection of immediate dependencies for this turn.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RelDependencyScope {
    #[default]
    All,
    PrimaryOnly,
    Project(OwnerId),
}

impl RelDependencyScope {
    pub(super) fn includes_root_edge(self, owner: OwnerId) -> bool {
        match self {
            Self::All => true,
            Self::PrimaryOnly => false,
            Self::Project(project) => project == owner,
        }
    }
}

impl Instance {
    pub fn rel_dependencies(
        &self,
        owner: OwnerId,
    ) -> Result<RelDependencyDeclaration, GatewayError> {
        let result = self.with_reliquary(owner, |session| session.rel_dependencies().clone())?;
        self.ensure_credential_active()?;
        Ok(result)
    }

    pub fn replace_rel_dependencies(
        &self,
        owner: OwnerId,
        expected_generation: u64,
        dependency_ids: Vec<[u8; 16]>,
    ) -> Result<(RelDependencyDeclaration, bool), GatewayError> {
        self.authorize_rel_access(owner)?;
        let dependency_ids = canonical_rel_dependency_ids(owner.0, dependency_ids)?;
        let _topology = self
            .rel_topology
            .write()
            .map_err(|_| GatewayError::RegistryPoisoned)?;
        let current = self.with_rel_writer(owner, |writer| {
            writer.read_session().rel_dependencies().clone()
        })?;
        if current.generation != expected_generation {
            return Err(OwnerSessionError::ManagementStale.into());
        }
        if current.owner_ids != dependency_ids {
            for &id in &dependency_ids {
                self.authorize_rel_access(OwnerId(id))?;
            }
            dependency_order([owner], |id| {
                if id == owner {
                    Ok(Some(dependency_ids.clone()))
                } else {
                    self.mounted_rel_dependency_ids(id)
                        .map(Some)
                        .map_err(dependency_mount_error)
                }
            })?;
        }
        self.with_rel_writer(owner, |writer| {
            writer.replace_rel_dependencies(expected_generation, dependency_ids)
        })?
        .map_err(Into::into)
    }

    pub fn resolve_rel_dependencies(&self, owner: OwnerId) -> Result<Vec<OwnerId>, GatewayError> {
        self.with_rel_dependency_order(owner, Ok)
    }

    pub fn resolve_scoped_rel_dependencies(
        &self,
        owner: OwnerId,
        scope: RelDependencyScope,
    ) -> Result<Vec<OwnerId>, GatewayError> {
        self.with_scoped_rel_dependency_order(owner, scope, Ok)
    }

    /// Read the authorized graph and use its order before allowing a topology change.
    pub(super) fn with_rel_dependency_order<T>(
        &self,
        owner: OwnerId,
        read: impl FnOnce(Vec<OwnerId>) -> Result<T, GatewayError>,
    ) -> Result<T, GatewayError> {
        self.with_scoped_rel_dependency_order(owner, RelDependencyScope::All, read)
    }

    pub(super) fn with_scoped_rel_dependency_order<T>(
        &self,
        owner: OwnerId,
        scope: RelDependencyScope,
        read: impl FnOnce(Vec<OwnerId>) -> Result<T, GatewayError>,
    ) -> Result<T, GatewayError> {
        self.authorize_rel_access(owner)?;
        if let RelDependencyScope::Project(project) = scope {
            self.authorize_rel_access(project)?;
        }
        let _topology = self
            .rel_topology
            .read()
            .map_err(|_| GatewayError::RegistryPoisoned)?;
        let order = dependency_order([owner], |id| {
            if !self.rel_grants.contains(&id) {
                return Ok(None);
            }
            let mut children = self
                .with_reliquary(id, RelSession::rel_dependency_ids)
                .map_err(dependency_mount_error)??;
            if id == owner {
                if let RelDependencyScope::Project(project) = scope
                    && !children.contains(&project.0)
                {
                    return Err(GatewayError::RelDependencyUnresolved);
                }
                children.retain(|&child| scope.includes_root_edge(OwnerId(child)));
            }
            Ok(Some(children))
        })?;
        let value = read(order)?;
        self.ensure_credential_active()?;
        Ok(value)
    }

    /// Resolve the union of the host's connected RELs and their granted parents.
    pub(super) fn with_connected_rel_dependency_order<T>(
        &self,
        roots: &BTreeSet<OwnerId>,
        read: impl FnOnce(Vec<OwnerId>) -> Result<T, GatewayError>,
    ) -> Result<T, GatewayError> {
        for &root in roots {
            self.authorize_rel_access(root)?;
        }
        let _topology = self
            .rel_topology
            .read()
            .map_err(|_| GatewayError::RegistryPoisoned)?;
        let order = dependency_order(roots.iter().copied(), |id| {
            if !self.rel_grants.contains(&id) {
                return Ok(None);
            }
            self.mounted_rel_dependency_ids(id)
                .map(Some)
                .map_err(dependency_mount_error)
        })?;
        let value = read(order)?;
        self.ensure_credential_active()?;
        Ok(value)
    }
}

fn dependency_mount_error(error: GatewayError) -> GatewayError {
    match error {
        GatewayError::UnknownOwner(_) | GatewayError::WrongOwnerKind(_) => {
            GatewayError::RelDependencyUnresolved
        }
        error => error,
    }
}

fn dependency_order(
    roots: impl IntoIterator<Item = OwnerId>,
    mut read: impl FnMut(OwnerId) -> Result<Option<Vec<[u8; 16]>>, GatewayError>,
) -> Result<Vec<OwnerId>, GatewayError> {
    enum Visit {
        Enter(OwnerId),
        Leave(OwnerId),
    }
    let mut pending = roots.into_iter().map(Visit::Enter).collect::<Vec<_>>();
    let mut active = BTreeSet::new();
    let mut complete = BTreeSet::new();
    let mut order = Vec::new();
    while let Some(visit) = pending.pop() {
        match visit {
            Visit::Enter(owner) => {
                if complete.contains(&owner) {
                    continue;
                }
                if active.contains(&owner) {
                    return Err(GatewayError::RelDependencyCycle);
                }
                let Some(children) = read(owner)? else {
                    complete.insert(owner);
                    continue;
                };
                active.insert(owner);
                pending.push(Visit::Leave(owner));
                pending.extend(
                    children
                        .into_iter()
                        .rev()
                        .map(|id| Visit::Enter(OwnerId(id))),
                );
            }
            Visit::Leave(owner) => {
                active.remove(&owner);
                complete.insert(owner);
                order.push(owner);
            }
        }
    }
    Ok(order)
}
