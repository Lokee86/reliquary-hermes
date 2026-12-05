use crate::{DecisionEndpoint, DecisionEndpointError, DecisionModelEndpoint, invalid};
use serde_json::{Map, Value, json};
use std::sync::Arc;

/// Adapts the ordinary retrieval selection contract to Jev's typed choices.
pub(super) struct JevRetrieval {
    pub(super) decision: Arc<dyn DecisionEndpoint>,
    pub(super) rewrite: Option<Arc<dyn DecisionEndpoint>>,
}

pub(super) fn uses_jev(route: &DecisionModelEndpoint) -> bool {
    route.model.starts_with("typesafe/jev-") || route.model == "~typesafe/jev-latest"
}

impl DecisionEndpoint for JevRetrieval {
    fn model(&self) -> &str {
        self.decision.model()
    }

    fn evaluate(&self, state: &Value, questions: &Value) -> Result<Value, DecisionEndpointError> {
        if questions.get("schema").is_none() {
            return self.decision.evaluate(state, questions);
        }
        match state["operation"].as_str() {
            Some("refine_query_rewrite") => self
                .rewrite
                .as_ref()
                .ok_or(DecisionEndpointError::InvalidConfiguration(
                    "Jev query refinement requires a General completion route",
                ))?
                .evaluate(state, questions),
            Some("memory_query" | "refine_query" | "traverse_graph") => {
                self.select(state, questions)
            }
            _ => self.decision.evaluate(state, questions),
        }
    }
}

impl JevRetrieval {
    fn select(&self, state: &Value, questions: &Value) -> Result<Value, DecisionEndpointError> {
        let candidates = state["candidates"]
            .as_array()
            .ok_or(invalid("retrieval candidates are missing"))?;
        let instruction = questions["instruction"]
            .as_str()
            .ok_or(invalid("retrieval relevance instruction is missing"))?;
        // The caller's final sentence describes its generative JSON envelope.
        let relevance = instruction
            .split_once("Return exactly version and approved")
            .map_or(instruction, |(relevance, _)| relevance)
            .trim();
        let mut keyed = Map::new();
        let mut choices = Map::new();
        for (index, candidate) in candidates.iter().enumerate() {
            let id = format!("candidate_{index}");
            keyed.insert(id.clone(), candidate.clone());
            choices.insert(
                id.clone(),
                json!({
                    "type": "choice",
                    "instructions": format!("Evaluate only {id} in candidates against the supplied query. {relevance}"),
                    "criteria": {
                        "approve": "This candidate meets the relevance instruction.",
                        "reject": "This candidate does not meet the relevance instruction."
                    }
                }),
            );
        }
        let mut native_state = state.clone();
        native_state["candidates"] = Value::Object(keyed);
        let response = self
            .decision
            .evaluate(&native_state, &Value::Object(choices))?;
        let answers = response["answers"]
            .as_object()
            .filter(|answers| answers.len() == candidates.len())
            .ok_or(invalid("Jev returned missing or extra retrieval choices"))?;

        let mut approved = Vec::new();
        for (index, candidate) in candidates.iter().enumerate() {
            let answer = answers
                .get(&format!("candidate_{index}"))
                .filter(|answer| answer["type"] == "choice")
                .ok_or(invalid("Jev returned an invalid retrieval choice"))?;
            match answer["choice"].as_str() {
                Some("approve") => approved.push(&candidate["memory"]),
                Some("reject") => {}
                _ => return Err(invalid("Jev selected an unknown retrieval choice")),
            }
        }
        Ok(json!({"version": 1, "approved": approved}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Recorder {
        calls: Mutex<Vec<(Value, Value)>>,
        response: Value,
    }

    impl DecisionEndpoint for Recorder {
        fn model(&self) -> &str {
            "typesafe/jev-1.13"
        }

        fn evaluate(
            &self,
            state: &Value,
            questions: &Value,
        ) -> Result<Value, DecisionEndpointError> {
            self.calls
                .lock()
                .unwrap()
                .push((state.clone(), questions.clone()));
            Ok(self.response.clone())
        }
    }

    #[test]
    fn jev_approvals_preserve_offered_identities_and_check_every_choice() {
        let native = Arc::new(Recorder {
            calls: Mutex::default(),
            response: json!({"answers": {
                "candidate_0": {"type":"choice", "choice":"reject"},
                "candidate_1": {"type":"choice", "choice":"approve", "probabilities":{"approve":0.9,"reject":0.1}}
            }}),
        });
        let route = JevRetrieval {
            decision: native.clone(),
            rewrite: None,
        };
        let a = json!({"owner_id":"rel", "memory_id":"one"});
        let b = json!({"owner_id":"phy", "memory_id":"two"});
        let state = json!({
            "version":1, "operation":"traverse_graph", "query":"confirmed launch date",
            "candidates":[{"memory":a,"title":"Other"}, {"memory":b,"title":"Launch"}]
        });
        let questions = json!({"schema": {}, "instruction":
            "Approve concrete evidence. Return exactly version and approved."});
        assert_eq!(
            route.evaluate(&state, &questions).unwrap(),
            json!({"version":1,"approved":[b]})
        );
        let calls = native.calls.lock().unwrap();
        assert_eq!(calls[0].0["candidates"]["candidate_1"]["memory"], b);
        assert_eq!(calls[0].1["candidate_1"]["type"], "choice");
        assert!(
            calls[0].1["candidate_1"]["instructions"]
                .as_str()
                .unwrap()
                .ends_with("Approve concrete evidence.")
        );
        drop(calls);

        let malformed = JevRetrieval {
            decision: Arc::new(Recorder {
                calls: Mutex::default(),
                response: json!({"answers":{"candidate_1":{"type":"choice","choice":"approve"}}}),
            }),
            rewrite: None,
        };
        assert!(malformed.evaluate(&state, &questions).is_err());
    }

    #[test]
    fn refinement_uses_general_rewrite_and_passes_native_probes_through() {
        let native = Arc::new(Recorder {
            calls: Mutex::default(),
            response: json!({"answers":{}}),
        });
        let rewrite = Arc::new(Recorder {
            calls: Mutex::default(),
            response: json!({"version":1,"query":"updated"}),
        });
        let route = JevRetrieval {
            decision: native.clone(),
            rewrite: Some(rewrite.clone()),
        };
        let state = json!({"operation":"refine_query_rewrite"});
        let questions = json!({"schema":{}});
        assert_eq!(
            route.evaluate(&state, &questions).unwrap()["query"],
            "updated"
        );
        assert_eq!(*rewrite.calls.lock().unwrap(), vec![(state, questions)]);
        assert!(native.calls.lock().unwrap().is_empty());
        let probe = json!({"operation":"readiness_probe"});
        let probe_questions = json!({"ready":{"type":"choice"}});
        assert_eq!(
            route.evaluate(&probe, &probe_questions).unwrap(),
            native.response
        );
        assert_eq!(
            *native.calls.lock().unwrap(),
            vec![(probe, probe_questions)]
        );
    }
}
