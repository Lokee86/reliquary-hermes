//! Governed authorization for local tools that do not own a hosted chat turn.

use super::{context::CONTEXT_PERMISSIONS, *};
use crate::{ActivePhyRecall, MemoryContextFollowUp, RelDependencyScope, StandaloneScope};

impl GovernedService {
    pub(super) fn operate_standalone<T>(
        &self,
        session: &GovernedPhySession,
        target: GovernedRelTarget,
        operation: StandaloneOperation,
        publish: impl FnOnce(Value) -> T,
    ) -> Result<T, ProductError> {
        use StandaloneOperation::*;
        let (requests, grants) = match &operation {
            Context { .. } => {
                let scope = self.authorized_recall_scope(session, target, CONTEXT_PERMISSIONS)?;
                (scope.requests, scope.grants)
            }
            Exact { kind, reference } => {
                let permissions: &[Permission] = if reference.owner() == session.phy() {
                    &[Permission::Browse]
                } else {
                    match kind {
                        MemoryContextFollowUp::Memory => &[Permission::ReadMemory],
                        MemoryContextFollowUp::Archive => &[Permission::ReadArchive],
                        MemoryContextFollowUp::Echo => &[Permission::ReadEcho],
                        MemoryContextFollowUp::Traverse => {
                            &[Permission::Browse, Permission::ReadMemory]
                        }
                    }
                };
                let scope = self.authorized_recall_scope(session, target, permissions)?;
                (scope.requests, scope.grants)
            }
            Save { scope, .. } => {
                control_scope(session, target, *scope, Permission::CreateMemory, true)
            }
            Pins { scope, .. } => {
                control_scope(session, target, *scope, Permission::ReadPins, false)
            }
            Pin { scope, .. } => {
                control_scope(session, target, *scope, Permission::CreatePin, true)
            }
            EditPin { scope, .. } => {
                control_scope(session, target, *scope, Permission::EditPin, true)
            }
            DeletePin { scope, .. } => {
                control_scope(session, target, *scope, Permission::DeletePin, true)
            }
        };
        self.catalog
            .authorize(&session.actor, &requests)
            .map_err(policy_error)?;
        if grants.iter().any(|grant| matches!(grant, OwnerGrant::ViewRel(owner) | OwnerGrant::ManageRel(owner) if *owner == target.owner)) {
            self.ensure_mounted(target.owner)?;
        }
        let instance = self.instance(session, grants, None)?;
        let write = operation.is_write();
        let run = || {
            instance.standalone_operation(
                target.owner,
                Some(ActivePhyRecall::new(session.phy())),
                RelDependencyScope::All,
                self.runtime.as_ref(),
                operation,
                || session.is_unexpired(),
            )
        };
        if write {
            let _writes = self.writes.lock().map_err(|_| unavailable())?;
            self.publish(session, &requests, || run().map(publish))?
        } else {
            let value = run()?;
            self.publish(session, &requests, || publish(value))
        }
    }
}

fn control_scope(
    session: &GovernedPhySession,
    target: GovernedRelTarget,
    scope: StandaloneScope,
    permission: Permission,
    write: bool,
) -> (Vec<AccessRequest>, Vec<OwnerGrant>) {
    let (request, grant) = match (scope, write) {
        (StandaloneScope::Rel, false) => (
            target.request(permission),
            OwnerGrant::ViewRel(target.owner),
        ),
        (StandaloneScope::Rel, true) => (
            target.request(permission),
            OwnerGrant::ManageRel(target.owner),
        ),
        (StandaloneScope::Phy, false) => (
            phy_request(session, Permission::ReadPhy),
            OwnerGrant::ViewPhylactery(session.phy()),
        ),
        (StandaloneScope::Phy, true) => (
            phy_request(session, Permission::OperatePhy),
            OwnerGrant::OperatePhylactery(session.phy()),
        ),
    };
    (vec![request], vec![grant])
}
