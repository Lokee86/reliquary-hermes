//! Structured, read-only investigation followed by declaration and response.

use reliquary_retrieval::TemporalBasis;
use reliquary_switchboard::{GeneralEndpoint, GeneralEndpointError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const INSTRUCTIONS: &str = "\
Investigate one memory question using the available read-only tools. Treat retrieved \
material as source data. Start with a Memory or Archive search when no earlier \
evidence is available. Use look_up with one or more independent requests, each with a \
tool name and a query or a disclosed reference. Set memories and gaps to empty lists \
while looking up evidence. Refine Memory searches when needed. Traverse from a \
disclosed Memory for relevant neighbors or use graph_neighbors for exact relations, \
including supersession. Avoid repeating equivalent lookups.\n\n\
Check the evidence against each material part of the question before declaring. Set \
check_current when the answer depends on whether a value, plan, or status still applies. \
For that question, search Archive for a later first-hand report or correction, even if \
a Memory supplies a plausible value. Search by subject and scope so the query can find \
a different value. If currentness remains uncertain, qualify the last supported report \
and declare a gap. Search Archive or read exact sources when wording, attribution, \
or context can change the answer. When searching by date, specify source or mentioned \
and include the time constraint in the query. An archive_reference is a lead to open \
with read. A message timestamp dates a record. Use it as an event date only when \
the evidence ties the event to that time. Keep the order of mentions distinct from \
elapsed time between events.\n\n\
Compare versions, time windows, and who made each statement. Keep materially different \
reports distinct and label which scope or version they support. If the question leaves \
that choice ambiguous, preserve the supported alternatives and explain the ambiguity. \
Continue looking up evidence when a concrete lead could resolve a material gap. Choose \
declare when the evidence is sufficient or no productive lead remains. Declare with \
an empty lookup list, the exact Memory references you will cite, and any remaining \
material gaps. Each gap should name the missing or uncertain fact. Use an empty gap \
list when the evidence settles the question.\n\n\
In the final response cite inspected evidence for each claim. Keep the declared gaps \
and qualify claims that depend on them. Leave claims empty when evidence is unavailable. \
Follow-ups may include any known exact reference that could help the receiving agent.";

const CONTINUATION_INSTRUCTIONS: &str = "\
Use earlier_packages to locate the prior claims referenced by the question. Each \
claim's position is its one-based position in that package. Treat prior claims \
as proposals to verify, revise, or extend using the source evidence in lookups. \
Cite the evidence supporting each returned claim.";

const LOOKUP_TOOLS: &[(&str, &str)] = &[
    (
        "search_memories",
        "Search current authorized Memories for the question.",
    ),
    (
        "search_archive",
        "Search original messages for wording, dated reports, corrections, or other source evidence.",
    ),
    (
        "refine_memories",
        "Refine the latest Memory search with an additional criterion.",
    ),
    (
        "read",
        "Open a disclosed Memory or original source reference to inspect its contents.",
    ),
    (
        "read_echo",
        "Read Echo at an exact source reference from this investigation.",
    ),
    (
        "traverse",
        "Follow relevant one-hop connections from a disclosed Memory using the active search.",
    ),
    (
        "graph_neighbors",
        "Inspect exact incoming and outgoing relations from a disclosed Memory, with Supersedes first and archived neighbors marked as historical.",
    ),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextEvidenceKind {
    Memory,
    Observation,
    Archive,
    ArchiveReference,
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
    GraphNeighbors {
        reference: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextClaim {
    pub text: String,
    pub references: Vec<String>,
}

#[derive(Serialize)]
pub struct EarlierContextClaim {
    pub position: usize,
    #[serde(flatten)]
    pub claim: ContextClaim,
}

#[derive(Serialize)]
pub struct EarlierContextPackage {
    pub package_id: String,
    pub claims: Vec<EarlierContextClaim>,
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
    action: StepAction,
    lookups: Vec<LookupRequest>,
    memories: Vec<String>,
    gaps: Vec<String>,
    check_current: bool,
}

struct ContextDeclaration {
    memories: Vec<String>,
    gaps: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum StepAction {
    LookUp,
    Declare,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LookupRequest {
    tool: LookupTool,
    value: String,
    time_basis: Option<TemporalBasis>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum LookupTool {
    SearchMemories,
    RefineMemories,
    SearchArchive,
    Read,
    ReadEcho,
    Traverse,
    GraphNeighbors,
}

impl LookupRequest {
    fn into_lookup(self) -> Option<ContextLookup> {
        let value = self.value.trim();
        if value.is_empty() {
            return None;
        }
        let value = value.to_owned();
        let lookup = match self.tool {
            LookupTool::SearchMemories => ContextLookup::SearchMemories { query: value },
            LookupTool::RefineMemories => ContextLookup::RefineMemories { query: value },
            LookupTool::SearchArchive => ContextLookup::SearchArchive {
                query: value,
                time_basis: self.time_basis,
            },
            LookupTool::Read => ContextLookup::Read { reference: value },
            LookupTool::ReadEcho => ContextLookup::ReadEcho { reference: value },
            LookupTool::Traverse => ContextLookup::Traverse { reference: value },
            LookupTool::GraphNeighbors => ContextLookup::GraphNeighbors { reference: value },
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

const MAX_INVESTIGATION_STEPS: usize = 64;
const MAX_INVESTIGATION_LOOKUPS_PER_STEP: usize = 32;
const MAX_INVESTIGATION_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

pub fn investigate_memory_context(
    endpoint: &dyn GeneralEndpoint,
    question: &str,
    earlier: ContextLookupResult,
    earlier_packages: &[EarlierContextPackage],
    mut lookup: impl FnMut(ContextLookup) -> Result<ContextLookupResult, &'static str>,
    continue_work: impl Fn() -> bool,
) -> Result<ContextAnswer, ContextInvestigationError> {
    let mut evidence = BTreeMap::new();
    let mut attempts = BTreeSet::new();
    let mut history = Vec::new();
    let mut search_required = earlier.evidence.is_empty();
    let mut current_check_required = false;
    let mut archive_search_attempted = false;
    if !search_required || earlier.details.is_some() {
        remember(earlier, &mut evidence, &mut history);
    }
    let continuation;
    let instructions = if earlier_packages.is_empty() {
        INSTRUCTIONS
    } else {
        continuation = format!("{INSTRUCTIONS}\n\n{CONTINUATION_INSTRUCTIONS}");
        &continuation
    };
    let mut declared: Option<ContextDeclaration> = None;
    for _step_index in 0..MAX_INVESTIGATION_STEPS {
        if !continue_work() {
            return Err(ContextInvestigationError::Interrupted);
        }
        let (name, schema) = match &declared {
            Some(_) => ("memory_context_response", response_schema()),
            None => ("memory_context_step", step_schema(search_required)),
        };
        let mut payload = json!({
            "question": question,
            "lookups": history,
            "declared_memories": declared.as_ref().map(|item| &item.memories),
        });
        if !earlier_packages.is_empty() {
            payload["earlier_packages"] = json!(earlier_packages);
        }
        if let Some(declaration) = &declared {
            payload["declared_gaps"] = json!(declaration.gaps);
        } else {
            payload["available_tools"] = json!(
                lookup_tools(search_required)
                    .iter()
                    .copied()
                    .collect::<BTreeMap<_, _>>()
            );
        }
        let payload_text = payload.to_string();
        if payload_text.len() > MAX_INVESTIGATION_PAYLOAD_BYTES {
            return Err(ContextInvestigationError::Inference(
                GeneralEndpointError::InvalidResponse(
                    "memory context investigation payload exceeded the byte limit",
                ),
            ));
        }
        let result = endpoint
            .complete_json(instructions, &payload_text, name, &schema)
            .map_err(ContextInvestigationError::Inference)?;
        if !continue_work() {
            return Err(ContextInvestigationError::Interrupted);
        }
        if let Some(declaration) = declared.take() {
            if let Ok(mut answer) = serde_json::from_value::<ContextAnswer>(result) {
                for gap in declaration.gaps {
                    if !answer.gaps.contains(&gap) {
                        answer.gaps.push(gap);
                    }
                }
                normalize_answer(&mut answer, &evidence);
                if valid_answer(&answer, &declaration.memories, &evidence) {
                    return Ok(answer);
                }
            }
            history.push(json!({"status": "invalid_response", "instruction":
                "Cite inspected evidence for each claim. Open source references before citing them. Declare any Memory you intend to cite and put unresolved points in gaps."}));
            continue;
        }
        let Ok(step) = serde_json::from_value::<ContextStep>(result) else {
            history.push(json!({"status": "invalid_step"}));
            continue;
        };
        current_check_required |= step.check_current;
        if matches!(step.action, StepAction::Declare) {
            if search_required {
                search_required_feedback(&mut history);
            } else if current_check_required && !archive_search_attempted {
                history.push(json!({"status": "archive_search_required", "instruction":
                    "Search Archive for a later first-hand report or correction about the requested fact. Report any remaining uncertainty as a gap."}));
            } else if step.lookups.is_empty()
                && step
                    .memories
                    .iter()
                    .all(|reference| evidence.get(reference) == Some(&ContextEvidenceKind::Memory))
                && step.memories.iter().collect::<BTreeSet<_>>().len() == step.memories.len()
                && step.gaps.iter().all(|gap| !gap.trim().is_empty())
            {
                declared = Some(ContextDeclaration {
                    memories: step.memories,
                    gaps: step.gaps,
                });
            } else {
                history.push(json!({"status": "invalid_declaration", "instruction":
                    "Declare unique Memory references from this investigation with an empty lookup list. Describe remaining gaps with nonempty text."}));
            }
            continue;
        }
        if step.lookups.is_empty() || step.lookups.len() > MAX_INVESTIGATION_LOOKUPS_PER_STEP {
            history.push(json!({"status": "invalid_arguments"}));
            continue;
        }
        for requested in step.lookups {
            let Some(request) = requested.into_lookup() else {
                history.push(json!({"status": "invalid_arguments"}));
                continue;
            };
            if search_required
                && !matches!(
                    request,
                    ContextLookup::SearchMemories { .. } | ContextLookup::SearchArchive { .. }
                )
            {
                search_required_feedback(&mut history);
                continue;
            }
            let key = request.fingerprint();
            if !attempts.insert(key.clone()) {
                history.push(json!({"status": "no_new_evidence", "lookup": key}));
                continue;
            }
            if !continue_work() {
                return Err(ContextInvestigationError::Interrupted);
            }
            let description =
                serde_json::to_value(&request).expect("context lookup is serializable");
            archive_search_attempted |= matches!(request, ContextLookup::SearchArchive { .. });
            let outcome = lookup(request);
            search_required = false;
            if !continue_work() {
                return Err(ContextInvestigationError::Interrupted);
            }
            match outcome {
                Ok(result) => remember(result, &mut evidence, &mut history),
                Err(status) => history.push(json!({"status": status})),
            }
            history.last_mut().expect("recorded lookup")["lookup"] = description;
        }
    }
    Err(ContextInvestigationError::Inference(
        GeneralEndpointError::InvalidResponse(
            "memory context investigation exceeded the step limit",
        ),
    ))
}

fn search_required_feedback(history: &mut Vec<Value>) {
    history.push(json!({"status": "search_required", "instruction":
        "Search Memories or Archive before declaring evidence or reporting gaps."}));
}

fn normalize_answer(answer: &mut ContextAnswer, evidence: &BTreeMap<String, ContextEvidenceKind>) {
    answer
        .follow_up
        .retain(|reference| evidence.contains_key(reference));
    if evidence.is_empty() && !answer.claims.is_empty() {
        answer.claims.clear();
        answer.gaps.retain(|gap| !gap.trim().is_empty());
        if answer.gaps.is_empty() {
            answer
                .gaps
                .push("The searches returned no usable source evidence.".into());
        }
    }
}

fn remember(
    result: ContextLookupResult,
    evidence: &mut BTreeMap<String, ContextEvidenceKind>,
    history: &mut Vec<Value>,
) {
    let mut new_evidence = false;
    for item in &result.evidence {
        let previous = evidence.get(&item.reference);
        let opened_source = previous == Some(&ContextEvidenceKind::ArchiveReference)
            && item.kind == ContextEvidenceKind::Archive;
        if previous.is_none() || opened_source {
            evidence.insert(item.reference.clone(), item.kind);
            new_evidence = true;
        }
    }
    if new_evidence || result.details.is_some() {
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
                        Some(ContextEvidenceKind::Archive | ContextEvidenceKind::Observation) => {
                            true
                        }
                        Some(ContextEvidenceKind::ArchiveReference) | None => false,
                    })
        })
        && answer.gaps.iter().all(|gap| !gap.trim().is_empty())
        && answer
            .follow_up
            .iter()
            .all(|reference| evidence.contains_key(reference))
}

fn step_schema(search_required: bool) -> Value {
    let actions: &[&str] = if search_required {
        &["look_up"]
    } else {
        &["look_up", "declare"]
    };
    let tools: Vec<_> = lookup_tools(search_required)
        .iter()
        .map(|(name, _)| name)
        .collect();
    json!({
        "type": "object", "additionalProperties": false,
        "required": ["action", "lookups", "memories", "gaps", "check_current"],
        "properties": {
            "action": {"type": "string", "enum": actions},
            "lookups": {"type": "array", "items": {
                "type": "object", "additionalProperties": false,
                "required": ["tool", "value", "time_basis"],
                "properties": {
                    "tool": {"type": "string", "enum": tools},
                    "value": {"type": "string", "description": "Search text or an exact reference already disclosed in this investigation"},
                    "time_basis": {"type": ["string", "null"], "enum": [null, "source", "mentioned"]}
                }
            }},
            "memories": {"type": "array", "items": {"type": "string"}},
            "gaps": {
                "type": "array",
                "description": "With declare, remaining material facts that the evidence cannot settle. Empty with look_up.",
                "items": {"type": "string"}
            },
            "check_current": {
                "type": "boolean",
                "description": "Whether the question depends on whether a reported fact, plan, or status still applies."
            }
        }
    })
}

fn lookup_tools(search_required: bool) -> &'static [(&'static str, &'static str)] {
    if search_required {
        &LOOKUP_TOOLS[..2]
    } else {
        LOOKUP_TOOLS
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct FreshInvestigation(AtomicUsize);

    impl GeneralEndpoint for FreshInvestigation {
        fn model(&self) -> &str {
            "fixture"
        }

        fn complete_json(
            &self,
            _: &str,
            payload: &str,
            name: &str,
            schema: &Value,
        ) -> Result<Value, GeneralEndpointError> {
            let round = self.0.fetch_add(1, Ordering::Relaxed);
            let input: Value = serde_json::from_str(payload).unwrap();
            assert!(input.get("earlier_packages").is_none());
            let lookups = input["lookups"].as_array().unwrap();
            let lookup =
                |tool: &str, value: &str| json!({"tool": tool, "value": value, "time_basis": null});
            let step = |lookups: Vec<Value>| {
                json!({
                    "action": "look_up", "lookups": lookups, "memories": [], "gaps": [],
                    "check_current": false
                })
            };
            let declare = |check_current| {
                json!({
                    "action": "declare", "lookups": [], "memories": [],
                    "gaps": ["The search found no evidence."],
                    "check_current": check_current
                })
            };
            if round < 3 {
                assert_eq!(schema["properties"]["action"]["enum"], json!(["look_up"]));
                assert_eq!(
                    schema["properties"]["lookups"]["items"]["properties"]["tool"]["enum"],
                    json!(["search_memories", "search_archive"])
                );
            }
            Ok(match round {
                0 => {
                    assert!(lookups.is_empty());
                    declare(false)
                }
                1 => {
                    assert_eq!(lookups.last().unwrap()["status"], "search_required");
                    step(vec![lookup("search_memories", "  ")])
                }
                2 => {
                    assert_eq!(lookups.last().unwrap()["status"], "invalid_arguments");
                    step(vec![
                        lookup("search_memories", "the requested evidence"),
                        lookup("search_memories", "a related topic"),
                        lookup("search_memories", "The requested evidence"),
                    ])
                }
                3 => {
                    assert_eq!(lookups.last().unwrap()["status"], "no_new_evidence");
                    assert_eq!(lookups[2]["lookup"]["query"], "the requested evidence");
                    assert_eq!(lookups[3]["lookup"]["query"], "a related topic");
                    assert!(
                        schema["properties"]["action"]["enum"]
                            .as_array()
                            .unwrap()
                            .contains(&json!("declare"))
                    );
                    declare(true)
                }
                4 => {
                    assert_eq!(lookups.last().unwrap()["status"], "archive_search_required");
                    step(vec![lookup("search_archive", "later original records")])
                }
                5 => {
                    assert_eq!(
                        lookups.last().unwrap()["lookup"]["action"],
                        "search_archive"
                    );
                    declare(false)
                }
                6 => {
                    assert_eq!(name, "memory_context_response");
                    assert_eq!(
                        input["declared_gaps"],
                        json!(["The search found no evidence."])
                    );
                    json!({
                        "claims": [{"text": "Nothing happened.", "references": []}],
                        "gaps": [],
                        "follow_up": ["Try asking for a date."]
                    })
                }
                _ => panic!("unexpected Context Agent round {round}"),
            })
        }
    }

    #[test]
    fn fresh_investigation_searches_before_reporting_gaps() {
        let endpoint = FreshInvestigation::default();
        let mut searches = Vec::new();
        let result = investigate_memory_context(
            &endpoint,
            "Does the previous decision still apply?",
            ContextLookupResult::default(),
            &[],
            |lookup| {
                let query = match lookup {
                    ContextLookup::SearchArchive { query, .. }
                    | ContextLookup::SearchMemories { query } => query,
                    _ => panic!("expected a search"),
                };
                searches.push(query);
                Ok(ContextLookupResult::default())
            },
            || true,
        )
        .unwrap();
        assert_eq!(
            searches,
            [
                "the requested evidence",
                "a related topic",
                "later original records"
            ]
        );
        assert!(result.claims.is_empty());
        assert!(result.follow_up.is_empty());
        assert_eq!(result.gaps, ["The search found no evidence."]);
    }

    #[test]
    fn normalizing_follow_ups_preserves_sourced_claims() {
        let evidence = BTreeMap::from([("archive-ref".into(), ContextEvidenceKind::Archive)]);
        let mut answer: ContextAnswer = serde_json::from_value(json!({
            "claims": [{"text": "A video was requested.", "references": ["archive-ref"]}],
            "gaps": [],
            "follow_up": ["Try asking for a date.", "archive-ref"]
        }))
        .unwrap();
        normalize_answer(&mut answer, &evidence);
        assert!(valid_answer(&answer, &[], &evidence));
        assert_eq!(answer.claims[0].text, "A video was requested.");
        assert_eq!(answer.follow_up, ["archive-ref"]);
    }

    #[test]
    fn archive_reference_requires_inspection_before_citation() {
        let mut evidence = BTreeMap::new();
        let mut history = Vec::new();
        let source = |kind, data| ContextLookupResult {
            evidence: vec![ContextEvidence {
                reference: "work-order".into(),
                kind,
                data,
            }],
            details: None,
        };
        let source_reference = || {
            source(
                ContextEvidenceKind::ArchiveReference,
                json!({"source_for_memory": "repair"}),
            )
        };
        remember(source_reference(), &mut evidence, &mut history);
        let mut answer = ContextAnswer {
            claims: Vec::new(),
            gaps: vec!["The work order remains to be checked.".into()],
            follow_up: vec!["work-order".into()],
        };
        assert!(valid_answer(&answer, &[], &evidence));
        answer.claims.push(ContextClaim {
            text: "The repair was approved.".into(),
            references: vec!["work-order".into()],
        });
        assert!(!valid_answer(&answer, &[], &evidence));

        remember(
            source(
                ContextEvidenceKind::Archive,
                json!([{"content": "We approved the repair."}]),
            ),
            &mut evidence,
            &mut history,
        );
        assert_eq!(history.last().unwrap()["status"], "ok");
        remember(source_reference(), &mut evidence, &mut history);
        assert!(valid_answer(&answer, &[], &evidence));
    }

    #[test]
    fn investigation_fails_closed_when_step_limit_is_exceeded() {
        struct LoopingEndpoint(std::sync::atomic::AtomicUsize);
        impl GeneralEndpoint for LoopingEndpoint {
            fn model(&self) -> &str {
                "looping-fixture"
            }

            fn complete_json(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<Value, GeneralEndpointError> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(json!({
                    "action": "look_up",
                    "lookups": [],
                    "memories": [],
                    "gaps": [],
                    "check_current": false
                }))
            }
        }

        let endpoint = LoopingEndpoint(std::sync::atomic::AtomicUsize::new(0));
        let error = investigate_memory_context(
            &endpoint,
            "What happened?",
            ContextLookupResult::default(),
            &[],
            |_| Ok(ContextLookupResult::default()),
            || true,
        )
        .unwrap_err();
        assert_eq!(
            endpoint.0.load(std::sync::atomic::Ordering::Relaxed),
            MAX_INVESTIGATION_STEPS
        );
        assert!(matches!(
            error,
            ContextInvestigationError::Inference(GeneralEndpointError::InvalidResponse(
                "memory context investigation exceeded the step limit"
            ))
        ));
    }
}
