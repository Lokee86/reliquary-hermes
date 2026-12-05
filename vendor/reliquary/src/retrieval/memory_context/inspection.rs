//! Exact Context inspection for callers that do not own model delivery.

use super::{
    ActivePhyRecall, Binding, ConfiguredRuntime, ContextClaim, EarlierContext, Instance, LiveStage,
    MemoryContextClock, MemoryContextFollowUp, MemoryContextTurn, OperationReference, OwnerId,
    ProductError, ProductErrorKind, RelDependencyScope, new_reference, stale, validate_text,
    with_operation_reference,
};
use crate::{ObservationCitation, OwnerKind};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// A source locator is an identifier. Access is checked against the admitted owners.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContextSourceReference {
    Memory {
        owner_id: OwnerId,
        memory_id: String,
        revision: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        generation: Option<[u8; 32]>,
    },
    Observation {
        citation: ObservationCitation,
    },
    Archive {
        owner_id: OwnerId,
        conversation: String,
        start_node: String,
        end_node: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        generation: Option<[u8; 32]>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        archive_version: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start_byte: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end_byte: Option<usize>,
    },
}

impl ContextSourceReference {
    pub fn owner(&self) -> OwnerId {
        match self {
            Self::Memory { owner_id, .. } | Self::Archive { owner_id, .. } => *owner_id,
            Self::Observation { citation } => OwnerId::from_bytes(citation.owner_id),
        }
    }
}

impl TryFrom<Binding> for ContextSourceReference {
    type Error = ProductError;

    fn try_from(binding: Binding) -> Result<Self, Self::Error> {
        Ok(match binding {
            Binding::Memory { exact, generation } => Self::Memory {
                owner_id: exact.owner_id.parse()?,
                memory_id: exact.memory_id,
                revision: exact.revision,
                body_id: Some(exact.body_id),
                generation: Some(generation),
            },
            Binding::Observation { citation } => Self::Observation { citation },
            Binding::Archive {
                owner,
                generation,
                archive_version,
                conversation,
                start,
                end,
            } => Self::Archive {
                owner_id: owner,
                conversation,
                start_node: start,
                end_node: end,
                generation: Some(generation),
                archive_version: Some(archive_version),
                start_byte: None,
                end_byte: None,
            },
        })
    }
}

#[derive(Serialize, Deserialize)]
pub struct ContextInspectionResult {
    pub package_id: String,
    pub claims: Vec<ContextClaim>,
    pub gaps: Vec<String>,
    pub evidence: BTreeMap<String, ContextSourceReference>,
}

/// Access to the same Context investigation over an authorized inspection scope.
/// The wrapped controller supplies evidence checks but cannot confirm delivery here.
pub struct ContextInspection {
    turn: MemoryContextTurn,
}

impl Instance {
    pub fn begin_context_inspection(
        &self,
        primary: OwnerId,
        phy: Option<ActivePhyRecall>,
        parents: RelDependencyScope,
    ) -> Result<ContextInspection, ProductError> {
        let request = new_reference();
        Ok(ContextInspection {
            turn: self.begin_memory_context_turn_with_dependencies(
                primary, phy, &request, &request, parents,
            )?,
        })
    }
}

impl ContextInspection {
    pub fn retrieve(
        &mut self,
        question: &str,
        earlier: &[ContextSourceReference],
        unavailable_packages: usize,
        clock: MemoryContextClock<'_>,
        runtime: &ConfiguredRuntime,
        continue_work: impl Fn() -> bool,
    ) -> Result<ContextInspectionResult, ProductError> {
        validate_text(question)?;
        if earlier.len() > crate::MAX_MANAGEMENT_PAGE_ITEMS {
            return Err(ProductError::invalid("too many earlier Context references"));
        }
        self.turn.validate_dependencies()?;
        self.turn
            .instance
            .validate_retrieval(self.turn.chat.session())?;
        let endpoint = MemoryContextTurn::investigation_endpoint(runtime)?;
        let mut previous = Vec::with_capacity(earlier.len());
        let mut missing = unavailable_packages;
        for reference in earlier {
            // Packages emit complete Archive node ranges. Exact reads can use
            // byte subranges, which are not expanded into prior evidence.
            if matches!(
                reference,
                ContextSourceReference::Archive {
                    start_byte: Some(_),
                    ..
                } | ContextSourceReference::Archive {
                    end_byte: Some(_),
                    ..
                }
            ) {
                missing = missing.saturating_add(1);
                continue;
            }
            match self.bind(reference) {
                Ok(bound) => previous.push((new_reference(), bound)),
                Err(error) if error.kind() == ProductErrorKind::Revoked => return Err(error),
                Err(_) => missing = missing.saturating_add(1),
            }
        }
        let reference = OperationReference::current_or_new();
        with_operation_reference(reference, || {
            self.turn.status.begin(LiveStage::MemoryContext, reference);
            let result = crate::error::observe("memory_context", "inspection", || {
                let result = self.turn.investigate_sources(
                    question,
                    runtime,
                    clock,
                    endpoint,
                    EarlierContext {
                        bindings: previous,
                        unavailable: missing,
                        ..EarlierContext::default()
                    },
                    continue_work,
                )?;
                let evidence = locators(result.bindings)?;
                Ok(ContextInspectionResult {
                    package_id: new_reference(),
                    claims: result.answer.claims,
                    gaps: result.answer.gaps,
                    evidence,
                })
            });
            match &result {
                Ok(_) => self.turn.status.complete(),
                Err(error) => self.turn.status.failed(error.safe_diagnostic()),
            }
            result
        })
    }

    pub fn exact(
        &self,
        follow_up: MemoryContextFollowUp,
        source: &ContextSourceReference,
    ) -> Result<Value, ProductError> {
        self.turn.validate_dependencies()?;
        let binding = self.bind(source)?;
        let reference = new_reference();
        let (mut data, bindings, _) = self
            .turn
            .exact_evidence()
            .follow_up(follow_up, &reference, binding)?;
        if matches!(follow_up, MemoryContextFollowUp::Archive) {
            restrict_archive_bytes(&mut data, source)?;
        }
        self.turn.validate_dependencies()?;
        self.turn
            .instance
            .validate_retrieval(self.turn.chat.session())?;
        let mut evidence = locators(bindings)?;
        if let ContextSourceReference::Archive {
            start_byte,
            end_byte,
            ..
        } = source
            && let Some(ContextSourceReference::Archive {
                start_byte: canonical_start,
                end_byte: canonical_end,
                ..
            }) = evidence.get_mut(&reference)
        {
            *canonical_start = *start_byte;
            *canonical_end = *end_byte;
        }
        Ok(json!({"result": data, "evidence": evidence}))
    }

    fn bind(&self, reference: &ContextSourceReference) -> Result<Binding, ProductError> {
        let exact = self.turn.exact_evidence();
        let (_, kind) = exact.session_for(reference.owner()).map_err(|error| {
            if error.kind() == ProductErrorKind::Unauthorized {
                ProductError::new(
                    ProductErrorKind::Unauthorized,
                    "Source owner is outside the inspection scope",
                )
            } else {
                error
            }
        })?;
        match reference {
            ContextSourceReference::Memory {
                owner_id,
                memory_id,
                revision,
                body_id,
                generation,
            } => {
                let (binding, _) =
                    exact.memory(*owner_id, super::evidence::memory_id(memory_id)?)?;
                let Binding::Memory {
                    exact,
                    generation: current,
                } = &binding
                else {
                    return Err(stale());
                };
                if exact.revision != *revision
                    || body_id.as_ref().is_some_and(|body| *body != exact.body_id)
                    || generation.is_some_and(|generation| generation != *current)
                {
                    return Err(stale());
                }
                Ok(binding)
            }
            ContextSourceReference::Observation { citation } => Ok(Binding::Observation {
                citation: *citation,
            }),
            ContextSourceReference::Archive {
                owner_id,
                conversation,
                start_node,
                end_node,
                generation,
                archive_version,
                ..
            } => {
                if kind != OwnerKind::Rel {
                    return Err(ProductError::invalid("Archive sources require a REL"));
                }
                let current = self
                    .turn
                    .instance
                    .semantic_graph_inspection_cut(*owner_id, kind)?;
                Ok(Binding::Archive {
                    owner: *owner_id,
                    generation: generation.unwrap_or(current.generation),
                    archive_version: archive_version.or(current.archive).ok_or_else(stale)?,
                    conversation: conversation.clone(),
                    start: start_node.clone(),
                    end: end_node.clone(),
                })
            }
        }
    }
}

fn locators(
    bindings: BTreeMap<String, Binding>,
) -> Result<BTreeMap<String, ContextSourceReference>, ProductError> {
    bindings
        .into_iter()
        .map(|(key, binding)| Ok((key, binding.try_into()?)))
        .collect()
}

fn restrict_archive_bytes(
    response: &mut Value,
    source: &ContextSourceReference,
) -> Result<(), ProductError> {
    let ContextSourceReference::Archive {
        start_byte,
        end_byte,
        ..
    } = source
    else {
        return Ok(());
    };
    if start_byte.is_none() && end_byte.is_none() {
        return Ok(());
    }
    let rows = response
        .get_mut("data")
        .and_then(Value::as_array_mut)
        .ok_or_else(stale)?;
    let count = rows.len();
    for (position, row) in rows.iter_mut().enumerate() {
        let start = if position == 0 { *start_byte } else { None };
        let end = if position + 1 == count {
            *end_byte
        } else {
            None
        };
        if start.is_some() || end.is_some() {
            let content = row["content"].as_str().ok_or_else(stale)?;
            let selected = content
                .get(start.unwrap_or(0)..end.unwrap_or(content.len()))
                .ok_or_else(|| ProductError::invalid("Invalid Archive byte range"))?;
            row["content"] = Value::String(selected.to_owned());
        }
    }
    Ok(())
}
