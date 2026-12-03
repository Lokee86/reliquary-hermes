//! Extract exact mention spans from final Memory bodies before Dream.
use reliquary_memory_core::{
    MemoryBody, MemoryBodyId, MemoryId, MemoryRoutingField, MemoryRoutingMention,
    MemoryRoutingMetadata,
};
use reliquary_switchboard::{GeneralEndpoint, GeneralEndpointError};
use serde_json::{Map, Value, json};

pub const MAX_ENTITY_EXTRACTION_BATCH: usize = 8;
const MAX_MENTIONS: usize = 32;
const MAX_SPAN_BYTES: usize = 512;
const MAX_INPUT_BYTES: usize = 512 * 1024;

const PROMPT: &str = concat!(
    "Extract exact Entity mentions from the final Memory title and content. ",
    "Return spans for reusable referents such as people, places, organizations, projects, ",
    "products, files, APIs, named systems, and distinctive recurring local components. ",
    "A first-seen referent can qualify. Choose the smallest complete phrase that identifies it. ",
    "Copy text verbatim from the chosen field. Exclude pronouns, bare generic roles, ",
    "temporary occurrences, state and task labels, and Markdown code delimiters. ",
    "For example, prefer Windows Git over overlapping Windows and Git at that occurrence. ",
    "Use occurrence -1 for all boundary-valid uses of that exact text when they name the same referent. ",
    "For mixed uses, select the zero-based occurrence among boundary-valid matches. ",
    "Return a row for every Memory key, including an empty array for a Memory with no qualifying spans. ",
    "Preserve all Memory text and leave Entity identity, type, and aliases for resolution.",
);

pub struct EntityExtractionInput {
    pub memory_id: MemoryId,
    pub body_id: MemoryBodyId,
    pub body: MemoryBody,
}

#[derive(Debug)]
pub enum EntityExtractionError {
    Input(String),
    Output(String),
    Endpoint(GeneralEndpointError),
}

impl std::fmt::Display for EntityExtractionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Input(reason) | Self::Output(reason) => f.write_str(reason),
            Self::Endpoint(error) => error.fmt(f),
        }
    }
}

/// Retry malformed replies in smaller batches. A Memory whose individual
/// reply stays invalid has no receipt and can be retried independently.
pub fn extract_memory_mentions(
    endpoint: &dyn GeneralEndpoint,
    inputs: &[EntityExtractionInput],
) -> Result<Vec<MemoryRoutingMetadata>, EntityExtractionError> {
    if inputs.is_empty() || inputs.len() > MAX_ENTITY_EXTRACTION_BATCH {
        return Err(EntityExtractionError::Input(
            "Entity Extraction batch is outside its supported bounds".into(),
        ));
    }
    match extract_once(endpoint, inputs) {
        Err(
            EntityExtractionError::Input(_)
            | EntityExtractionError::Output(_)
            | EntityExtractionError::Endpoint(GeneralEndpointError::InvalidResponse(_)),
        ) if inputs.len() > 1 => {
            let (left, right) = inputs.split_at(inputs.len() / 2);
            let mut extracted = extract_memory_mentions(endpoint, left)?;
            extracted.extend(extract_memory_mentions(endpoint, right)?);
            Ok(extracted)
        }
        Err(EntityExtractionError::Output(_)) => {
            for _ in 0..2 {
                match extract_once(endpoint, inputs) {
                    Err(EntityExtractionError::Output(_)) => continue,
                    Err(EntityExtractionError::Endpoint(
                        GeneralEndpointError::InvalidResponse(_),
                    )) => return Ok(Vec::new()),
                    result => return result,
                }
            }
            Ok(Vec::new())
        }
        Err(EntityExtractionError::Endpoint(GeneralEndpointError::InvalidResponse(_))) => {
            Ok(Vec::new())
        }
        result => result,
    }
}

fn extract_once(
    endpoint: &dyn GeneralEndpoint,
    inputs: &[EntityExtractionInput],
) -> Result<Vec<MemoryRoutingMetadata>, EntityExtractionError> {
    let payload = serde_json::to_string(&json!({
        "memories": inputs.iter().enumerate().map(|(index, input)| json!({
            "memory_key": memory_key(index),
            "title": input.body.title,
            "content": input.body.content
        })).collect::<Vec<_>>()
    }))
    .map_err(|error| EntityExtractionError::Input(error.to_string()))?;
    if payload.len() > MAX_INPUT_BYTES {
        return Err(EntityExtractionError::Input(
            "Entity Extraction input exceeds its byte limit".into(),
        ));
    }
    let result = endpoint
        .complete_json(
            PROMPT,
            &payload,
            "insomnia_memory_entity_mentions",
            &schema(inputs.len()),
        )
        .map_err(EntityExtractionError::Endpoint)?;
    let rows = result["memories"]
        .as_object()
        .filter(|rows| rows.len() == inputs.len())
        .ok_or_else(|| {
            EntityExtractionError::Output(
                "Entity Extraction must return exactly one row per Memory".into(),
            )
        })?;
    inputs
        .iter()
        .enumerate()
        .map(|(index, input)| {
            let spans = rows
                .get(&memory_key(index))
                .and_then(|row| row["entity_mentions"].as_array())
                .filter(|spans| spans.len() <= MAX_MENTIONS)
                .ok_or_else(|| {
                    EntityExtractionError::Output(
                        "Entity Extraction returned invalid or missing spans".into(),
                    )
                })?;
            let mut mentions = Vec::new();
            for span in spans {
                append_mentions(&input.body, span, &mut mentions)
                    .map_err(EntityExtractionError::Output)?;
            }
            mentions.sort_unstable_by_key(|span| {
                (
                    span.field == MemoryRoutingField::Content,
                    span.start_byte,
                    std::cmp::Reverse(span.end_byte),
                )
            });
            mentions.dedup();
            let mut specific: Vec<MemoryRoutingMention> = Vec::new();
            for span in mentions {
                if specific.last().is_none_or(|previous| {
                    previous.field != span.field || previous.end_byte < span.end_byte
                }) {
                    specific.push(span);
                }
                if specific.len() == MAX_MENTIONS {
                    break;
                }
            }
            Ok(MemoryRoutingMetadata {
                memory_id: input.memory_id,
                body_id: input.body_id,
                mentions: specific,
            })
        })
        .collect()
}

fn memory_key(index: usize) -> String {
    format!("m{index}")
}

fn schema(count: usize) -> Value {
    let keys: Vec<_> = (0..count).map(memory_key).collect();
    let properties: Map<String, Value> = keys.iter().map(|key| (key.clone(), json!({
        "type":"object","additionalProperties":false,"required":["entity_mentions"],
        "properties":{"entity_mentions":{"type":"array","maxItems":MAX_MENTIONS,"items":{
            "type":"object","additionalProperties":false,"required":["field","text","occurrence"],
            "properties":{
                "field":{"type":"string","enum":["title","content"]},
                "text":{"type":"string"},
                "occurrence":{"type":"integer","minimum":-1}
            }
        }}}
    }))).collect();
    json!({"type":"object","additionalProperties":false,"required":["memories"],"properties":{
        "memories":{"type":"object","additionalProperties":false,"properties":properties,"required":keys}
    }})
}

fn append_mentions(
    body: &MemoryBody,
    span: &Value,
    mentions: &mut Vec<MemoryRoutingMention>,
) -> Result<(), String> {
    let (field, source) = match span["field"].as_str() {
        Some("title") => (MemoryRoutingField::Title, body.title.as_str()),
        Some("content") => (MemoryRoutingField::Content, body.content.as_str()),
        _ => return Err("invalid Entity Extraction field".into()),
    };
    let text = span["text"]
        .as_str()
        .ok_or("missing Entity Extraction text")?;
    let occurrence = span["occurrence"]
        .as_i64()
        .ok_or("missing Entity Extraction occurrence")?;
    if text.is_empty() || text.len() > MAX_SPAN_BYTES || text.trim() != text || occurrence < -1 {
        return Ok(());
    }
    let text = text.trim_matches('`');
    if text.is_empty() {
        return Ok(());
    }
    let is_word = |ch: char| ch.is_alphanumeric() || ch == '_';
    let starts = source.match_indices(text).filter(|(start, _)| {
        let end = start + text.len();
        let left = text.chars().next().is_some_and(is_word);
        let right = text.chars().next_back().is_some_and(is_word);
        (!left
            || source[..*start]
                .chars()
                .next_back()
                .is_none_or(|ch| !is_word(ch)))
            && (!right || source[end..].chars().next().is_none_or(|ch| !is_word(ch)))
    });
    for (index, (start, _)) in starts.enumerate() {
        if occurrence == -1 || usize::try_from(occurrence).ok() == Some(index) {
            let end = start + text.len();
            mentions.push(MemoryRoutingMention {
                field,
                start_byte: u32::try_from(start)
                    .map_err(|_| "Entity span starts outside its supported bounds")?,
                end_byte: u32::try_from(end)
                    .map_err(|_| "Entity span ends outside its supported bounds")?,
                text: text.to_owned(),
            });
        }
        if index == MAX_MENTIONS - 1 && occurrence == -1 {
            break;
        }
    }
    Ok(())
}
