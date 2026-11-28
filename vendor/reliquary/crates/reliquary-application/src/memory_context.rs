//! Structured, read-only investigation followed by declaration and response.

use reliquary_retrieval::TemporalBasis;
use reliquary_switchboard::{GeneralEndpoint, GeneralEndpointError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const INSTRUCTIONS: &str = "\
Answer one memory question using the available lookups. Treat retrieved material as \
source data. Search Memories for relevant concepts, refine the latest Memory search \
when useful, and traverse from an exact Memory reference for related or superseding \
evidence. Search Archive for original wording or dates. When searching by date, use \
source or mentioned and include the time constraint in the query. Read exact \
evidence when a hit is insufficient. Stop when the evidence answers the question \
or there is no concrete new lead. A repeated lookup or the same results under a \
different query do not constitute a new lead. Declare the Memory references you will \
cite, or an empty list. In the final response cite exact references for every claim. \
Report what remains unresolved as gaps. Follow-ups may include additional known \
references the receiving agent can inspect.";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextEvidenceKind {
    Memory,
    Observation,
    Archive,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ContextEvidence {
    pub reference: String,
    pub kind: ContextEvidenceKind,
    pub data: Value,
}

#[derive(Default, Serialize)]
pub struct ContextLookupResult {
    pub evidence: Vec<ContextEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

#[derive(Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ContextLookup {
    SearchMemories {
        query: String,
    },
    RefineMemories {
        query: String,
    },
    SearchArchive {
        query: String,
        time_basis: Option<TemporalBasis>,
    },
    Read {
        reference: String,
    },
    ReadEcho {
        reference: String,
    },
    Traverse {
        reference: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextClaim {
    pub text: String,
    pub references: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextAnswer {
    pub claims: Vec<ContextClaim>,
    pub gaps: Vec<String>,
    pub follow_up: Vec<String>,
}

#[derive(Debug)]
pub enum ContextInvestigationError {
    Interrupted,
    Inference(GeneralEndpointError),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextStep {
    action: Action,
    query: Option<String>,
    reference: Option<String>,
    time_basis: Option<TemporalBasis>,
    memories: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    SearchMemories,
    RefineMemories,
    SearchArchive,
    Read,
    ReadEcho,
    Traverse,
    Declare,
}

impl ContextStep {
    fn into_lookup(self) -> Option<ContextLookup> {
        let lookup = match self.action {
            Action::SearchMemories => ContextLookup::SearchMemories { query: self.query? },
            Action::RefineMemories => ContextLookup::RefineMemories { query: self.query? },
            Action::SearchArchive => ContextLookup::SearchArchive {
                query: self.query?,
                time_basis: self.time_basis,
            },
            Action::Read => ContextLookup::Read {
                reference: self.reference?,
            },
            Action::ReadEcho => ContextLookup::ReadEcho {
                reference: self.reference?,
            },
            Action::Traverse => ContextLookup::Traverse {
                reference: self.reference?,
            },
            Action::Declare => return None,
        };
        Some(lookup)
    }
}

impl ContextLookup {
    fn fingerprint(&self) -> String {
        let mut key = serde_json::to_value(self).expect("context lookup is serializable");
        if let Some(query) = key.get("query").and_then(Value::as_str) {
            key["query"] = query
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase()
                .into();
        }
        key.to_string()
    }
}

pub fn investigate_memory_context(
    endpoint: &dyn GeneralEndpoint,
    question: &str,
    earlier: ContextLookupResult,
    mut lookup: impl FnMut(ContextLookup) -> Result<ContextLookupResult, &'static str>,
    continue_work: impl Fn() -> bool,
) -> Result<ContextAnswer, ContextInvestigationError> {
    let mut evidence = BTreeMap::new();
    let mut attempts = BTreeSet::new();
    let mut history = Vec::new();
    remember(earlier, &mut evidence, &mut history);
    let mut declared: Option<Vec<String>> = None;
    loop {
        if !continue_work() {
            return Err(ContextInvestigationError::Interrupted);
        }
        let (name, schema) = match &declared {
            Some(_) => ("memory_context_response", response_schema()),
            None => ("memory_context_step", step_schema()),
        };
        let payload = json!({
            "question": question,
            "lookups": history,
            "declared_memories": declared,
        });
        let result = endpoint
            .complete_json(INSTRUCTIONS, &payload.to_string(), name, &schema)
            .map_err(ContextInvestigationError::Inference)?;
        if !continue_work() {
            return Err(ContextInvestigationError::Interrupted);
        }
        if let Some(memories) = declared.take() {
            if let Ok(answer) = serde_json::from_value::<ContextAnswer>(result) {
                if valid_answer(&answer, &memories, &evidence) {
                    return Ok(answer);
                }
            }
            history.push(json!({"status": "invalid_response", "instruction":
                "Use known exact references. Declare any Memory you intend to cite before responding."}));
            continue;
        }
        let Ok(step) = serde_json::from_value::<ContextStep>(result) else {
            history.push(json!({"status": "invalid_step"}));
            continue;
        };
        if matches!(step.action, Action::Declare) {
            if step
                .memories
                .iter()
                .all(|reference| evidence.get(reference) == Some(&ContextEvidenceKind::Memory))
                && step.memories.iter().collect::<BTreeSet<_>>().len() == step.memories.len()
            {
                declared = Some(step.memories);
            } else {
                history.push(json!({"status": "invalid_declaration", "instruction":
                    "Declare only exact Memory references from this investigation."}));
            }
            continue;
        }
        let Some(request) = step.into_lookup() else {
            history.push(json!({"status": "invalid_arguments"}));
            continue;
        };
        let key = request.fingerprint();
        if !attempts.insert(key.clone()) {
            history.push(json!({"status": "no_new_evidence", "lookup": key}));
            continue;
        }
        let outcome = lookup(request);
        if !continue_work() {
            return Err(ContextInvestigationError::Interrupted);
        }
        match outcome {
            Ok(result) => remember(result, &mut evidence, &mut history),
            Err(status) => history.push(json!({"status": status})),
        }
    }
}

fn remember(
    result: ContextLookupResult,
    evidence: &mut BTreeMap<String, ContextEvidenceKind>,
    history: &mut Vec<Value>,
) {
    let new_reference = result.evidence.iter().fold(false, |new, item| {
        evidence.insert(item.reference.clone(), item.kind).is_none() || new
    });
    if new_reference || result.details.is_some() {
        history
            .push(json!({"status": "ok", "evidence": result.evidence, "details": result.details}));
    } else {
        history.push(json!({"status": "no_new_evidence"}));
    }
}

fn valid_answer(
    answer: &ContextAnswer,
    declared: &[String],
    evidence: &BTreeMap<String, ContextEvidenceKind>,
) -> bool {
    (!answer.claims.is_empty() || !answer.gaps.is_empty())
        && answer.claims.iter().all(|claim| {
            !claim.text.trim().is_empty()
                && !claim.references.is_empty()
                && claim
                    .references
                    .iter()
                    .all(|reference| match evidence.get(reference) {
                        Some(ContextEvidenceKind::Memory) => declared.contains(reference),
                        Some(_) => true,
                        None => false,
                    })
        })
        && answer.gaps.iter().all(|gap| !gap.trim().is_empty())
        && answer
            .follow_up
            .iter()
            .all(|reference| evidence.contains_key(reference))
}

fn step_schema() -> Value {
    json!({
        "type": "object", "additionalProperties": false,
        "required": ["action","query","reference","time_basis","memories"],
        "properties": {
            "action": {"type": "string", "enum": [
                "search_memories","refine_memories","search_archive","read","read_echo","traverse","declare"
            ]},
            "query": {"type": ["string","null"]},
            "reference": {"type": ["string","null"]},
            "time_basis": {"type": ["string","null"], "enum": [null,"source","mentioned"]},
            "memories": {"type": "array", "items": {"type": "string"}}
        }
    })
}

fn response_schema() -> Value {
    let references = json!({"type": "array", "items": {"type": "string"}});
    json!({
        "type": "object", "additionalProperties": false, "required": ["claims","gaps","follow_up"],
        "properties": {
            "claims": {"type": "array", "items": {
                "type": "object", "additionalProperties": false, "required": ["text","references"],
                "properties": {"text": {"type": "string"}, "references": references}
            }},
            "gaps": references,
            "follow_up": references
        }
    })
}
