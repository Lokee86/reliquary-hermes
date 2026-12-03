//! Tool operations shared by the local CLI and the governing service.

use crate::diagnostics::{DiagnosticCode, DiagnosticDetail};
use crate::{
    ActivePhyRecall, ConfiguredRuntime, ContextSourceReference, CreateMemoryRequest, EgoPin,
    EgoPinId, EgoPinPatch, EgoPinPriority, EgoScope, Instance, MAX_MANAGEMENT_PAGE_ITEMS,
    MemoryContextClock, MemoryContextFollowUp, OwnerId, OwnerKind, ProductError, ProductErrorKind,
    RelDependencyScope,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Copy, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StandaloneScope {
    Rel,
    Phy,
}

impl StandaloneScope {
    fn owner(
        self,
        rel: OwnerId,
        phy: Option<&ActivePhyRecall>,
    ) -> Result<(OwnerId, OwnerKind), ProductError> {
        match self {
            Self::Rel => Ok((rel, OwnerKind::Rel)),
            Self::Phy => phy
                .map(|phy| (phy.owner(), OwnerKind::Phylactery))
                .ok_or_else(|| ProductError::invalid("Select a private PHY for this operation")),
        }
    }

    fn ego(self, rel: OwnerId, phy: Option<&ActivePhyRecall>) -> Result<EgoScope, ProductError> {
        let (owner, kind) = self.owner(rel, phy)?;
        Ok(match kind {
            OwnerKind::Rel => EgoScope::Rel(owner),
            OwnerKind::Phylactery => EgoScope::Phy(owner),
        })
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StandalonePinAdjustment {
    Reaffirm,
    Soften,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum StandaloneOperation {
    Context {
        question: String,
        earlier: Vec<ContextSourceReference>,
        unavailable_packages: usize,
        request_time_ns: i64,
        calendar_zone: String,
    },
    Exact {
        kind: MemoryContextFollowUp,
        reference: ContextSourceReference,
    },
    Save {
        scope: StandaloneScope,
        request: CreateMemoryRequest,
    },
    Pins {
        scope: StandaloneScope,
        query: Option<String>,
    },
    Pin {
        scope: StandaloneScope,
        text: String,
        priority: Option<EgoPinPriority>,
    },
    EditPin {
        scope: StandaloneScope,
        id: EgoPinId,
        revision: u64,
        patch: EgoPinPatch,
        adjust: Option<StandalonePinAdjustment>,
    },
    DeletePin {
        scope: StandaloneScope,
        id: EgoPinId,
        revision: u64,
    },
}

impl StandaloneOperation {
    pub fn is_write(&self) -> bool {
        matches!(
            self,
            Self::Save { .. } | Self::Pin { .. } | Self::EditPin { .. } | Self::DeletePin { .. }
        )
    }
}

impl Instance {
    /// Perform a tool operation on the already admitted REL and its active PHY.
    pub fn standalone_operation(
        &self,
        rel: OwnerId,
        phy: Option<ActivePhyRecall>,
        parents: RelDependencyScope,
        runtime: Option<&ConfiguredRuntime>,
        operation: StandaloneOperation,
        continue_work: impl Fn() -> bool,
    ) -> Result<Value, ProductError> {
        use StandaloneOperation::*;
        match operation {
            Context {
                question,
                earlier,
                unavailable_packages,
                request_time_ns,
                calendar_zone,
            } => {
                let runtime = runtime.ok_or_else(|| {
                    let detail = DiagnosticDetail::new(DiagnosticCode::RouteUnconfigured);
                    ProductError::new(ProductErrorKind::Unavailable, detail.summary())
                        .with_diagnostic(detail)
                })?;
                let clock = MemoryContextClock {
                    request_time_ns,
                    calendar_zone: &calendar_zone,
                };
                let result = self.begin_context_inspection(rel, phy, parents)?.retrieve(
                    &question,
                    &earlier,
                    unavailable_packages,
                    clock,
                    runtime,
                    continue_work,
                )?;
                encode(result)
            }
            Exact { kind, reference } => self
                .begin_context_inspection(rel, phy, parents)?
                .exact(kind, &reference),
            Save { scope, request } => {
                let (owner, kind) = scope.owner(rel, phy.as_ref())?;
                let cut = self.semantic_graph_inspection_cut(owner, kind)?;
                encode(self.save_timed_memory_at_cut(owner, kind, cut, request)?)
            }
            Pins { scope, query } => {
                let scope = scope.ego(rel, phy.as_ref())?;
                if query.as_ref().is_some_and(|query| query.len() > 2500) {
                    return Err(ProductError::invalid("Pin lookup text is too long"));
                }
                let query = query.as_deref().map(str::to_lowercase);
                let mut pins: Vec<_> = self
                    .ego_pins(scope)?
                    .into_iter()
                    .filter(|pin| {
                        query
                            .as_ref()
                            .is_none_or(|query| pin.text.to_lowercase().contains(query))
                    })
                    .take(MAX_MANAGEMENT_PAGE_ITEMS + 1)
                    .map(pin_value)
                    .collect();
                let truncated = pins.len() > MAX_MANAGEMENT_PAGE_ITEMS;
                pins.truncate(MAX_MANAGEMENT_PAGE_ITEMS);
                Ok(json!({"pins": pins, "truncated": truncated}))
            }
            Pin {
                scope,
                text,
                priority,
            } => Ok(pin_value(self.pin_anchor(
                scope.ego(rel, phy.as_ref())?,
                text,
                priority,
            )?)),
            EditPin {
                scope,
                id,
                revision,
                mut patch,
                adjust,
            } => {
                let scope = scope.ego(rel, phy.as_ref())?;
                if let Some(adjust) = adjust {
                    if patch.priority.is_some() || patch.text.is_some() {
                        return Err(ProductError::invalid(
                            "A Pin priority adjustment takes no other changes",
                        ));
                    }
                    let pin = self
                        .ego_pins(scope)?
                        .into_iter()
                        .find(|pin| pin.id == id)
                        .ok_or_else(|| {
                            ProductError::new(ProductErrorKind::Stale, "Pin is no longer current")
                        })?;
                    if pin.revision != revision {
                        return Err(ProductError::new(
                            ProductErrorKind::Stale,
                            "Pin revision changed",
                        ));
                    }
                    let priority = adjusted_priority(pin.priority, adjust);
                    if priority == pin.priority {
                        return Ok(pin_value(pin));
                    }
                    patch.priority = Some(priority);
                }
                if patch.text.is_none() && patch.priority.is_none() {
                    return Err(ProductError::invalid("Specify a Pin change"));
                }
                Ok(pin_value(self.modify_anchor(scope, id, revision, patch)?))
            }
            DeletePin {
                scope,
                id,
                revision,
            } => {
                self.delete_anchor(scope.ego(rel, phy.as_ref())?, id, revision)?;
                Ok(json!({"deleted": true, "id": hex::encode(id.0)}))
            }
        }
    }
}

fn pin_value(pin: EgoPin) -> Value {
    json!({
        "id": hex::encode(pin.id.0),
        "revision": pin.revision,
        "priority": pin.priority,
        "text": pin.text,
    })
}

fn adjusted_priority(
    priority: EgoPinPriority,
    adjustment: StandalonePinAdjustment,
) -> EgoPinPriority {
    use EgoPinPriority::{High, Low, Normal};
    use StandalonePinAdjustment::{Reaffirm, Soften};
    match (priority, adjustment) {
        (Low, Reaffirm) | (High, Soften) => Normal,
        (Normal, Reaffirm) | (High, Reaffirm) => High,
        (Normal, Soften) | (Low, Soften) => Low,
    }
}

fn encode(value: impl Serialize) -> Result<Value, ProductError> {
    serde_json::to_value(value).map_err(|_| {
        ProductError::new(
            ProductErrorKind::Unavailable,
            "Could not encode a standalone result",
        )
    })
}
