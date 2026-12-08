use super::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Mutex;

#[path = "configured_tests.rs"]
mod configured;

fn mock_server(
    status: &str,
    headers: &str,
    body: &str,
) -> (String, std::thread::JoinHandle<Vec<u8>>) {
    let (url, steps) = mock_steps(vec![(
        status.to_owned(),
        headers.to_owned(),
        body.to_owned(),
    )]);
    (
        url,
        std::thread::spawn(move || steps.join().unwrap().pop().unwrap()),
    )
}

fn mock_steps(
    steps: Vec<(String, String, String)>,
) -> (String, std::thread::JoinHandle<Vec<Vec<u8>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/completion", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        steps
            .into_iter()
            .map(|(status, headers, body)| {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut request = Vec::new();
                let header_end = loop {
                    let mut chunk = [0_u8; 2048];
                    let count = stream.read(&mut chunk).unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&chunk[..count]);
                    if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        break index + 4;
                    }
                };
                let header_text = String::from_utf8_lossy(&request[..header_end]);
                let content_length = header_text
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|value| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap();
                while request.len() < header_end + content_length {
                    let mut chunk = [0_u8; 2048];
                    let count = stream.read(&mut chunk).unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&chunk[..count]);
                }
                write!(
            stream,
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
                request
            })
            .collect()
    });
    (url, server)
}

fn credential_store(id: &str, token: &str) -> CredentialsConfig {
    let mut credentials = CredentialsConfig::default();
    credentials
        .insert_api_key(CredentialId::new(id).unwrap(), token)
        .unwrap();
    credentials
}

struct GeneralStub {
    response: Value,
    observed: Mutex<Option<(String, String, String, Value)>>,
}

impl GeneralEndpoint for GeneralStub {
    fn model(&self) -> &str {
        "general-model"
    }

    fn complete_json(
        &self,
        prompt: &str,
        payload: &str,
        schema_name: &str,
        schema: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        *self.observed.lock().unwrap() = Some((
            prompt.to_owned(),
            payload.to_owned(),
            schema_name.to_owned(),
            schema.clone(),
        ));
        Ok(self.response.clone())
    }
}

fn general(response: Value) -> Arc<GeneralStub> {
    Arc::new(GeneralStub {
        response,
        observed: Mutex::new(None),
    })
}

fn choice_questions() -> Value {
    json!({
        "resolution": {
            "type": "choice",
            "instructions": "Resolve only the supplied mention.",
            "criteria": {
                "candidate_0": "The mention matches candidate zero.",
                "unresolved": "Evidence is ambiguous."
            }
        }
    })
}

#[test]
fn decision_route_precedence_is_specific_then_shared_then_general() {
    let mut config = ModelSwitchboardConfig::default();
    assert_eq!(
        select_decision_route(&config, DecisionConsumer::Chronos),
        DecisionRouteSelection::Unavailable
    );
    config.general = Some(GeneralModelEndpoint {
        provider: ModelProvider::OpenAiReady,
        model: "general".into(),
        url: "https://example.test/v1/chat/completions".into(),
        credential_id: CredentialId::new("general").unwrap(),
    });
    assert!(matches!(
        select_decision_route(&config, DecisionConsumer::Chronos),
        DecisionRouteSelection::General(route) if route.model == "general"
    ));
    config.general_decision = Some(DecisionModelEndpoint {
        model: "shared".into(),
        url: "https://example.test/decision".into(),
        credential_id: CredentialId::new("shared").unwrap(),
    });
    assert!(matches!(
        select_decision_route(&config, DecisionConsumer::Chronos),
        DecisionRouteSelection::Shared(route) if route.model == "shared"
    ));
    config.entity_resolution_decision = Some(DecisionModelEndpoint {
        model: "entity".into(),
        url: "https://example.test/entity".into(),
        credential_id: CredentialId::new("entity").unwrap(),
    });
    assert!(matches!(
        select_decision_route(&config, DecisionConsumer::EntityResolution),
        DecisionRouteSelection::Dedicated(route) if route.model == "entity"
    ));
}

#[test]
fn general_fallback_builds_constrained_choice_schema_and_validates_answers() {
    let endpoint = general(json!({
        "answers": {"resolution": {"type": "choice", "choice": "unresolved"}}
    }));
    let adapter = GeneralDecisionEndpoint::new(endpoint.clone());
    let result = adapter
        .evaluate(&json!({"mention": "Ada"}), &choice_questions())
        .unwrap();
    assert_eq!(result["answers"]["resolution"]["choice"], "unresolved");
    let observed = endpoint.observed.lock().unwrap();
    let (prompt, payload, schema_name, schema) = observed.as_ref().unwrap();
    assert!(prompt.contains("Resolve only the supplied mention."));
    assert_eq!(schema_name, "decision_answers");
    assert_eq!(
        serde_json::from_str::<Value>(payload).unwrap()["state"]["mention"],
        "Ada"
    );
    assert_eq!(
        schema["properties"]["answers"]["properties"]["resolution"]["properties"]["choice"]["enum"],
        json!(["candidate_0", "unresolved"])
    );
}

#[test]
fn general_fallback_rejects_unknown_or_invalid_choices() {
    for response in [
        json!({}),
        json!({"answers": {}}),
        json!({"answers": {"resolution": {"type": "choice", "choice": "invented"}}}),
        json!({"answers": {"resolution": {"type": "choice", "choice": "candidate_0", "confidence": 1.0}}}),
    ] {
        let adapter = GeneralDecisionEndpoint::new(general(response));
        assert!(matches!(
            adapter.evaluate(&json!({}), &choice_questions()),
            Err(DecisionEndpointError::InvalidResponse(_))
        ));
    }
}

#[test]
fn general_fallback_preserves_explicit_json_schema_requests() {
    let schema = json!({"type": "object", "required": ["approved"]});
    let response = json!({"approved": ["id-1"]});
    let endpoint = general(response.clone());
    let adapter = GeneralDecisionEndpoint::new(endpoint.clone());
    assert_eq!(
        adapter
            .evaluate(
                &json!({"operation": "retrieval"}),
                &json!({"instruction": "Choose from supplied IDs.", "schema": schema})
            )
            .unwrap(),
        response
    );
    assert_eq!(
        endpoint.observed.lock().unwrap().as_ref().unwrap().2,
        "decision_response"
    );
}

#[test]
fn general_fallback_normalizes_const_for_strict_provider_schemas() {
    let endpoint = general(json!({"version": 1}));
    let adapter = GeneralDecisionEndpoint::new(endpoint.clone());
    let response = adapter
        .evaluate(
            &json!({"operation": "retrieval"}),
            &json!({
                "instruction": "Return version one.",
                "schema": {
                    "type": "object",
                    "required": ["version"],
                    "additionalProperties": false,
                    "properties": {"version": {"const": 1}}
                }
            }),
        )
        .unwrap();
    assert_eq!(response, json!({"version": 1}));
    let observed = endpoint.observed.lock().unwrap();
    let schema = &observed.as_ref().unwrap().3;
    assert!(schema["properties"]["version"].get("const").is_none());
    assert_eq!(schema["properties"]["version"]["type"], "integer");
    assert_eq!(schema["properties"]["version"]["enum"], json!([1]));
}

#[test]
fn endpoint_resolution_uses_selected_binding_and_reports_unavailable() {
    struct DecisionStub;
    impl DecisionEndpoint for DecisionStub {
        fn model(&self) -> &str {
            "dedicated-model"
        }
        fn evaluate(
            &self,
            _state: &Value,
            _questions: &Value,
        ) -> Result<Value, DecisionEndpointError> {
            Ok(json!({"selected": "dedicated"}))
        }
    }

    let dedicated: Arc<dyn DecisionEndpoint> = Arc::new(DecisionStub);
    let config = ModelSwitchboardConfig {
        entity_resolution_decision: Some(DecisionModelEndpoint {
            model: "dedicated-model".into(),
            url: "https://example.test/entity".into(),
            credential_id: CredentialId::new("entity").unwrap(),
        }),
        ..Default::default()
    };
    let endpoint = resolve_decision_endpoint(
        &config,
        DecisionConsumer::EntityResolution,
        Some(dedicated),
        None,
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(endpoint.model(), "dedicated-model");

    assert!(
        resolve_decision_endpoint(
            &ModelSwitchboardConfig::default(),
            DecisionConsumer::Chronos,
            None,
            None,
            None,
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn configured_general_http_sends_structured_request_with_api_key() {
    let (url, server) = mock_server(
        "200 OK",
        "Content-Type: application/json\r\n",
        r#"{"choices":[{"message":{"content":"{\"ok\":true}"}}]}"#,
    );
    let route = GeneralModelEndpoint {
        provider: ModelProvider::OpenAiReady,
        model: "mock-model".into(),
        url,
        credential_id: CredentialId::new("general").unwrap(),
    };
    let endpoint =
        ConfiguredGeneralEndpoint::from_route(&route, &credential_store("general", "secret-value"))
            .unwrap();
    assert_eq!(
        endpoint
            .complete_json("system", "payload", "answer", &json!({"type":"object"}))
            .unwrap(),
        json!({"ok": true})
    );
    let request = String::from_utf8(server.join().unwrap()).unwrap();
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer secret-value")
    );
    let request_body: Value =
        serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(request_body["model"], "mock-model");
    assert_eq!(
        request_body["response_format"]["json_schema"]["name"],
        "answer"
    );
}

#[test]
fn configured_general_without_completion_limits_accepts_large_answers() {
    let answer = json!({"answer": "a".repeat(1024 * 1024 + 1)});
    let response = json!({"choices": [{"message": {"content": answer.to_string()}}]});
    let (url, server) = mock_server(
        "200 OK",
        "Content-Type: application/json\r\n",
        &response.to_string(),
    );
    let route = GeneralModelEndpoint {
        provider: ModelProvider::OpenAiReady,
        model: "mock-model".into(),
        url,
        credential_id: CredentialId::new("general").unwrap(),
    };
    let endpoint = ConfiguredGeneralEndpoint::from_route_with_completion_limits(
        &route,
        &credential_store("general", "secret-value"),
        None,
        false,
    )
    .unwrap();
    assert_eq!(
        endpoint
            .complete_json("system", "payload", "answer", &json!({"type": "object"}))
            .unwrap(),
        answer
    );
    server.join().unwrap();
}

#[test]
fn configured_general_chat_continues_local_tokenizer_job_with_bound_call_id() {
    let tool_call = json!({"choices":[{"message":{
        "role":"assistant","content":null,"tool_calls":[
            {"id":"call_1","type":"function","function":{"name":"measure_summary_tokens","arguments":"{\"text\":\"exact\"}"}}
        ]
    }}]});
    let terminal = json!({"choices":[{"message":{"content":"{\"ok\":true}"}}]});
    let (url, server) = mock_steps(
        vec![tool_call, terminal]
            .into_iter()
            .map(|step| {
                (
                    "200 OK".into(),
                    "Content-Type: application/json\r\n".into(),
                    step.to_string(),
                )
            })
            .collect(),
    );
    let route = GeneralModelEndpoint {
        provider: ModelProvider::OpenAiReady,
        model: "mock-model".into(),
        url,
        credential_id: CredentialId::new("general").unwrap(),
    };
    let endpoint =
        ConfiguredGeneralEndpoint::from_route(&route, &credential_store("general", "scripted"))
            .unwrap();
    let schema = json!({"type":"object"});
    let mut count = 0;
    let actual = endpoint
        .complete_json_with_tool(
            "system",
            "payload",
            "answer",
            &schema,
            GeneralTool {
                name: "measure_summary_tokens",
                schema: &schema,
                max_results: 1,
                max_input_bytes: 4096,
            },
            &mut |arguments| {
                count += 1;
                assert_eq!(arguments, json!({"text":"exact"}));
                Ok(json!({"tokens":1}))
            },
        )
        .unwrap();
    assert_eq!(actual, json!({"ok":true}));
    assert_eq!(count, 1);
    let requests = server.join().unwrap();
    let request = String::from_utf8(requests[1].clone()).unwrap();
    let body: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(
        body["tools"][0]["function"]["name"],
        "measure_summary_tokens"
    );
    assert_eq!(body["messages"][2]["tool_calls"][0]["id"], "call_1");
    assert_eq!(
        body["messages"][3],
        json!({"role":"tool","tool_call_id":"call_1","content":"{\"tokens\":1}"})
    );
}

#[test]
fn configured_general_rejects_an_answer_before_the_required_tool() {
    let (url, server) = mock_server(
        "200 OK",
        "Content-Type: application/json\r\n",
        r#"{"choices":[{"message":{"content":"{\"answer\":\"guess\"}"}}]}"#,
    );
    let route = GeneralModelEndpoint {
        provider: ModelProvider::OpenAiReady,
        model: "mock-model".into(),
        url,
        credential_id: CredentialId::new("general").unwrap(),
    };
    let endpoint =
        ConfiguredGeneralEndpoint::from_route(&route, &credential_store("general", "scripted"))
            .unwrap();
    let schema = json!({"type":"object"});
    let result = endpoint.complete_json_with_required_tool(
        "system",
        "payload",
        "answer",
        &schema,
        GeneralTool {
            name: "memory_context_retrieval",
            schema: &schema,
            max_results: 1,
            max_input_bytes: 4096,
        },
        "Retrieve conversation evidence",
        &mut |_| panic!("the provider did not request a tool call"),
    );
    assert!(matches!(
        result,
        Err(GeneralEndpointError::InvalidResponse(_))
    ));
    let request = String::from_utf8(server.join().unwrap()).unwrap();
    let (_, body) = request.split_once("\r\n\r\n").unwrap();
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["tool_choice"], "required");
    assert_eq!(
        body["tools"][0]["function"]["description"],
        "Retrieve conversation evidence"
    );
}

#[test]
fn configured_decision_http_redacts_backpressure_body_and_keeps_retry_after() {
    let (url, server) = mock_server(
        "429 Too Many Requests",
        "Retry-After: 7\r\n",
        r#"{"error":"secret-value"}"#,
    );
    let route = DecisionModelEndpoint {
        model: "decision-model".into(),
        url,
        credential_id: CredentialId::new("decision").unwrap(),
    };
    let endpoint = ConfiguredDecisionEndpoint::from_route(
        &route,
        &credential_store("decision", "secret-value"),
    )
    .unwrap();
    match endpoint.evaluate(&json!({"state":1}), &json!({"q":2})) {
        Err(DecisionEndpointError::Backpressure {
            message,
            retry_after,
        }) => {
            assert!(!message.contains("secret-value"));
            assert_eq!(message, "provider returned HTTP 429");
            assert_eq!(retry_after, Some(Duration::from_secs(7)));
        }
        result => panic!("unexpected result: {result:?}"),
    }
    let request = String::from_utf8(server.join().unwrap()).unwrap();
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer secret-value")
    );
}

#[test]
fn codex_http_uses_oauth_account_and_completed_event_stream() {
    let body = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"{\\\"ok\\\":true}\"}\n\n",
        "data: {\"type\":\"response.completed\"}\n\n",
        "data: [DONE]\n\n"
    );
    let (url, server) = mock_server("200 OK", "Content-Type: text/event-stream\r\n", body);
    let id = CredentialId::new("codex").unwrap();
    let route = GeneralModelEndpoint {
        provider: ModelProvider::OpenAiCodex,
        model: "gpt-5.6-test".into(),
        url,
        credential_id: id.clone(),
    };
    let mut credentials = CredentialsConfig::default();
    credentials
        .insert_codex_oauth(id, "oauth-secret", "account-42")
        .unwrap();
    let endpoint = ConfiguredGeneralEndpoint::from_route(&route, &credentials).unwrap();
    assert_eq!(
        endpoint
            .complete_json("system", "payload", "answer", &json!({"type":"object"}))
            .unwrap(),
        json!({"ok": true})
    );
    let request = String::from_utf8(server.join().unwrap()).unwrap();
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer oauth-secret")
    );
    assert!(
        request
            .to_ascii_lowercase()
            .contains("chatgpt-account-id: account-42")
    );
    assert!(request.to_ascii_lowercase().contains("version: 0.156.0"));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("x-openai-internal-codex-responses-lite: true")
    );
    let request_body: Value =
        serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(request_body["store"], false);
    assert_eq!(request_body["stream"], true);
    assert_eq!(request_body["service_tier"], "priority");
    assert_eq!(request_body["reasoning"]["context"], "all_turns");
}

#[test]
fn configured_embedding_http_is_authenticated_bounded_and_decodes_indices() {
    let body = r#"{"data":[{"index":1,"embedding":[0.0,1.0]},{"index":0,"embedding":[3.0,4.0]}]}"#;
    let (url, server) = mock_server("200 OK", "Content-Type: application/json\r\n", body);
    let id = CredentialId::new("embed-key").unwrap();
    let route = EmbeddingModelEndpoint {
        provider: ModelProvider::OpenAiReady,
        model: "embed-model".into(),
        url,
        credential_id: id.clone(),
        dimensions: 2,
        normalization: EmbeddingNormalization::L2,
    };
    let endpoint = ConfiguredEmbeddingEndpoint::from_route(
        &route,
        &credential_store("embed-key", "secret-token"),
    )
    .unwrap();
    let vectors = endpoint
        .embed_bounded(
            EmbeddingMode::Query,
            &["first".into(), "second".into()],
            256,
        )
        .unwrap();
    assert_eq!(vectors, vec![vec![0.6, 0.8], vec![0.0, 1.0]]);
    let request = String::from_utf8(server.join().unwrap()).unwrap();
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer secret-token")
    );
    let body: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(body["input_type"], "search_query");
    assert_eq!(body["dimensions"], 2);

    let (url, server) = mock_server(
        "200 OK",
        "Content-Type: application/json\r\n",
        body_string_oversize(),
    );
    let route = EmbeddingModelEndpoint { url, ..route };
    let endpoint = ConfiguredEmbeddingEndpoint::from_route(
        &route,
        &credential_store("embed-key", "secret-token"),
    )
    .unwrap();
    assert!(matches!(
        endpoint.embed_bounded(EmbeddingMode::Document, &["x".into()], 8),
        Err(EmbeddingEndpointError::InvalidResponse(
            "bounded response exceeded"
        ))
    ));
    server.join().unwrap();
}

#[test]
fn configured_embedding_http_batches_bounded_requests_with_a_shared_budget() {
    let inputs: Vec<_> = (0..33).map(|i| format!("memory-{i}")).collect();
    let expected: Vec<_> = (0..33).map(|i| vec![i as f32]).collect();
    let responses: Vec<_> = expected
        .chunks(16)
        .map(|batch| {
            let data: Vec<_> = batch
                .iter()
                .enumerate()
                .rev()
                .map(|(index, embedding)| json!({"index": index, "embedding": embedding}))
                .collect();
            json!({"data": data}).to_string()
        })
        .collect();
    let response_bytes: usize = responses.iter().map(String::len).sum();

    for limit in [response_bytes, response_bytes - 1] {
        let (url, server) = mock_steps(
            responses
                .iter()
                .map(|body| {
                    (
                        "200 OK".into(),
                        "Content-Type: application/json\r\n".into(),
                        body.clone(),
                    )
                })
                .collect(),
        );
        let route = EmbeddingModelEndpoint {
            provider: ModelProvider::OpenAiReady,
            model: "embed-model".into(),
            url,
            credential_id: CredentialId::new("embed-key").unwrap(),
            dimensions: 1,
            normalization: EmbeddingNormalization::None,
        };
        let endpoint = ConfiguredEmbeddingEndpoint::from_route(
            &route,
            &credential_store("embed-key", "secret-token"),
        )
        .unwrap();
        let result = endpoint.embed_bounded(EmbeddingMode::Document, &inputs, limit);
        if limit == response_bytes {
            assert_eq!(result.unwrap(), expected);
        } else {
            assert_eq!(
                result.unwrap_err(),
                EmbeddingEndpointError::InvalidResponse("bounded response exceeded")
            );
        }
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3);
        for (request, batch) in requests.iter().zip(inputs.chunks(16)) {
            let request = std::str::from_utf8(request).unwrap();
            let (_, body) = request.split_once("\r\n\r\n").unwrap();
            let body: Value = serde_json::from_str(body).unwrap();
            assert_eq!(body["input"], json!(batch));
            assert_eq!(body["input_type"], "search_document");
        }
    }
}

fn body_string_oversize() -> &'static str {
    "01234567890123456789"
}

#[test]
fn codex_stream_rejects_failed_incomplete_and_truncated_responses() {
    for (body, provider_failed) in [
        (
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"{\\\"ok\\\":true}\"}\n\ndata: {\"type\":\"response.failed\"}\n\n",
            true,
        ),
        ("data: {\"type\":\"response.incomplete\"}\n\n", true),
        (
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"{\\\"ok\\\":true}\"}\n\n",
            false,
        ),
    ] {
        let (url, server) = mock_server("200 OK", "Content-Type: text/event-stream\r\n", body);
        let credential = CredentialId::new("codex-failure").unwrap();
        let route = GeneralModelEndpoint {
            provider: ModelProvider::OpenAiCodex,
            model: "codex-model".into(),
            url,
            credential_id: credential.clone(),
        };
        let mut credentials = CredentialsConfig::default();
        credentials
            .insert_codex_oauth(credential, "oauth-secret", "account-42")
            .unwrap();
        let endpoint = ConfiguredGeneralEndpoint::from_route(&route, &credentials).unwrap();
        let result =
            endpoint.complete_json("system", "payload", "answer", &json!({"type":"object"}));
        if provider_failed {
            assert!(matches!(result, Err(GeneralEndpointError::Failure(_))));
        } else {
            assert!(matches!(
                result,
                Err(GeneralEndpointError::InvalidResponse(_))
            ));
        }
        server.join().unwrap();
    }
}

#[test]
fn codex_structured_completion_uses_the_final_response_item() {
    let terminal = json!({"type":"response.completed","response":{"output":[
        {"type":"message","phase":"final_answer","content":[
            {"type":"output_text","text":"{\"ok\":true}"}
        ]}
    ]}});
    let stream = format!("data: {terminal}\n\n");
    let (url, server) = mock_server("200 OK", "Content-Type: text/event-stream\r\n", &stream);
    let id = CredentialId::new("codex-completed-item").unwrap();
    let mut credentials = CredentialsConfig::default();
    credentials
        .insert_codex_oauth(id.clone(), "scripted", "account-42")
        .unwrap();
    let route = GeneralModelEndpoint {
        provider: ModelProvider::OpenAiCodex,
        model: "gpt-6.2-sol".into(),
        url,
        credential_id: id,
    };
    let endpoint = ConfiguredGeneralEndpoint::from_route(&route, &credentials).unwrap();
    assert_eq!(
        endpoint
            .complete_json("system", "payload", "answer", &json!({"type":"object"}))
            .unwrap(),
        json!({"ok": true})
    );
    let request = String::from_utf8(server.join().unwrap()).unwrap();
    let request = request.to_ascii_lowercase();
    assert!(request.contains("x-openai-internal-codex-responses-lite: true"));
    assert!(request.contains("version: 0.173.0-alpha.4.1"));
}

#[test]
fn codex_text_completion_preserves_the_judges_messages() {
    let response = json!({"type":"response.completed","response":{"output":[
        {"type":"message","phase":"final_answer","content":[{"type":"output_text","text":"YES"}]}
    ]}});
    let stream = format!("data: {response}\n\n");
    let (url, server) = mock_server("200 OK", "Content-Type: text/event-stream\r\n", &stream);
    let id = CredentialId::new("codex-plain-text").unwrap();
    let mut credentials = CredentialsConfig::default();
    credentials
        .insert_codex_oauth(id.clone(), "scripted", "account-42")
        .unwrap();
    let endpoint = ConfiguredGeneralEndpoint::from_route(
        &GeneralModelEndpoint {
            provider: ModelProvider::OpenAiCodex,
            model: "gpt-5.6-luna".into(),
            url,
            credential_id: id,
        },
        &credentials,
    )
    .unwrap();
    assert_eq!(
        endpoint
            .complete_text("Binary judge", "Compare two events")
            .unwrap(),
        "YES"
    );
    let request = String::from_utf8(server.join().unwrap()).unwrap();
    let (_, body) = request.split_once("\r\n\r\n").unwrap();
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["instructions"], "Binary judge");
    assert_eq!(body["input"][0]["content"][0]["text"], "Compare two events");
    assert!(body["text"].get("format").is_none());
}

#[test]
fn configured_general_codex_continues_tool_job_with_response_items() {
    let response = |items: Value| {
        let event = json!({"type":"response.completed","response":{"output":items}});
        (
            "200 OK".into(),
            "Content-Type: text/event-stream\r\n".into(),
            format!("data: {event}\n\n"),
        )
    };
    let tool = json!([{"type":"function_call","name":"measure_summary_tokens","arguments":"{\"text\":\"exact\"}","call_id":"call_1"}]);
    let terminal =
        json!([{"type":"message","content":[{"type":"output_text","text":"{\"ok\":true}"}]}]);
    let (url, server) = mock_steps(vec![response(tool), response(terminal)]);
    let id = CredentialId::new("codex-tool").unwrap();
    let route = GeneralModelEndpoint {
        provider: ModelProvider::OpenAiCodex,
        model: "codex-model".into(),
        url,
        credential_id: id.clone(),
    };
    let mut credentials = CredentialsConfig::default();
    credentials
        .insert_codex_oauth(id, "scripted", "account-42")
        .unwrap();
    let endpoint = ConfiguredGeneralEndpoint::from_route(&route, &credentials).unwrap();
    let schema = json!({"type":"object"});
    let result = endpoint
        .complete_json_with_tool(
            "system",
            "payload",
            "answer",
            &schema,
            GeneralTool {
                name: "measure_summary_tokens",
                schema: &schema,
                max_results: 1,
                max_input_bytes: 4096,
            },
            &mut |args| {
                assert_eq!(args, json!({"text":"exact"}));
                Ok(json!({"tokens":1}))
            },
        )
        .unwrap();
    assert_eq!(result, json!({"ok":true}));
    let requests = server.join().unwrap();
    let request = String::from_utf8(requests[1].clone()).unwrap();
    let body: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(body["tools"][0]["name"], "measure_summary_tokens");
    assert_eq!(body["input"][1]["call_id"], "call_1");
    assert_eq!(
        body["input"][2],
        json!({"type":"function_call_output","call_id":"call_1","output":"{\"tokens\":1}"})
    );
}

#[test]
fn codex_usage_records_tool_continuations_and_excludes_nested_completion() {
    let reply = |items: Value, input_tokens: u64, output_tokens: u64| {
        let event = json!({"type":"response.completed","response":{
            "output":items, "usage":{"input_tokens":input_tokens,"output_tokens":output_tokens}
        }});
        (
            "200 OK".into(),
            "Content-Type: text/event-stream\r\n".into(),
            format!("data: {event}\n\n"),
        )
    };
    let answer =
        |text: &str| json!([{"type":"message","content":[{"type":"output_text","text":text}]}]);
    let (url, server) = mock_steps(vec![
        reply(
            json!([{"type":"function_call","name":"recall","arguments":"{}","call_id":"recall_1"}]),
            20,
            5,
        ),
        reply(answer("tool's nested completion"), 100, 50),
        reply(answer("{\"answer\":\"done\"}"), 40, 10),
        reply(answer("YES"), 60, 2),
        (
            "429 Too Many Requests".into(),
            "Retry-After: 1\r\n".into(),
            "".into(),
        ),
    ]);
    let id = CredentialId::new("codex-usage").unwrap();
    let mut credentials = CredentialsConfig::default();
    credentials
        .insert_codex_oauth(id.clone(), "scripted", "account-42")
        .unwrap();
    let endpoint = ConfiguredGeneralEndpoint::from_route(
        &GeneralModelEndpoint {
            provider: ModelProvider::OpenAiCodex,
            model: "gpt-5.6-luna".into(),
            url,
            credential_id: id,
        },
        &credentials,
    )
    .unwrap();
    let mut receipts = Vec::new();
    let mut observe = |usage| {
        receipts.push(usage);
        Ok(())
    };
    let schema = json!({"type":"object"});
    let result = endpoint
        .complete_json_with_required_tool_and_usage(
            "system",
            "question",
            "answer",
            &schema,
            GeneralTool {
                name: "recall",
                schema: &schema,
                max_results: 2,
                max_input_bytes: 4096,
            },
            "Find memory",
            &mut |_| {
                let nested = endpoint.complete_text("separate", "tool work")?;
                Ok(json!({"tool_result":nested}))
            },
            &mut observe,
        )
        .unwrap();
    assert_eq!(result, json!({"answer":"done"}));
    assert_eq!(
        endpoint
            .complete_text_with_usage("judge", "rubric", &mut observe)
            .unwrap(),
        "YES"
    );
    assert!(
        endpoint
            .complete_text_with_usage("judge", "retry", &mut observe)
            .unwrap_err()
            .is_backpressure()
    );
    assert_eq!(
        receipts
            .iter()
            .map(|r| (r.input_tokens, r.output_tokens))
            .collect::<Vec<_>>(),
        [
            (Some(20), Some(5)),
            (Some(40), Some(10)),
            (Some(60), Some(2)),
            (None, None)
        ]
    );
    assert_eq!(receipts[3].http_error_status, Some(429));
    assert!(!receipts[3].response_received);
    assert_eq!(server.join().unwrap().len(), 5);
}

#[test]
fn codex_session_dispatches_exact_reads_from_each_delivered_package() {
    struct Session<'a> {
        tools: [GeneralToolDefinition<'a>; 2],
        pending: Option<String>,
        confirmed: std::collections::BTreeSet<String>,
        reads: Vec<String>,
    }

    impl GeneralToolSession for Session<'_> {
        fn tools(&self) -> &[GeneralToolDefinition<'_>] {
            if self.requires_tool() {
                &self.tools[..1]
            } else {
                &self.tools
            }
        }

        fn requires_tool(&self) -> bool {
            self.pending.is_none() && self.confirmed.is_empty()
        }

        fn accept_response(&mut self) -> Result<(), GeneralEndpointError> {
            if let Some(reference) = self.pending.take() {
                assert!(self.confirmed.insert(reference));
            }
            Ok(())
        }

        fn invoke(&mut self, name: &str, arguments: Value) -> Result<Value, GeneralEndpointError> {
            match name {
                "memory_context_retrieval" => {
                    assert!(self.pending.is_none());
                    let reference = arguments["question"].as_str().unwrap().to_owned();
                    self.pending = Some(reference.clone());
                    Ok(json!({"evidence":[{"reference":reference}]}))
                }
                "archive_read" => {
                    let reference = arguments["reference"].as_str().unwrap();
                    assert!(self.confirmed.contains(reference));
                    self.reads.push(reference.to_owned());
                    Ok(json!({"source":reference}))
                }
                _ => unreachable!(),
            }
        }
    }

    let reply = |items: Value| {
        let event = json!({"type":"response.completed","response":{"output":items}});
        (
            "200 OK".into(),
            "Content-Type: text/event-stream\r\n".into(),
            format!("data: {event}\n\n"),
        )
    };
    let call = |name: &str, id: &str, arguments: Value| {
        reply(
            json!([{"type":"function_call","name":name,"call_id":id,"arguments":arguments.to_string()}]),
        )
    };
    let (url, server) = mock_steps(vec![
        call(
            "memory_context_retrieval",
            "package-one",
            json!({"question":"first"}),
        ),
        call(
            "memory_context_retrieval",
            "package-two",
            json!({"question":"second"}),
        ),
        call("archive_read", "read-two", json!({"reference":"second"})),
        call("archive_read", "read-one", json!({"reference":"first"})),
        reply(
            json!([{"type":"message","content":[{"type":"output_text","text":"{\"answer\":\"done\"}"}]}]),
        ),
    ]);
    let id = CredentialId::new("scripted-context-followups").unwrap();
    let mut credentials = CredentialsConfig::default();
    credentials
        .insert_codex_oauth(id.clone(), "scripted", "account-42")
        .unwrap();
    let endpoint = ConfiguredGeneralEndpoint::from_route(
        &GeneralModelEndpoint {
            provider: ModelProvider::OpenAiCodex,
            model: "scripted".into(),
            url,
            credential_id: id,
        },
        &credentials,
    )
    .unwrap();
    let schema = json!({"type":"object"});
    let mut session = Session {
        tools: [
            GeneralToolDefinition {
                name: "memory_context_retrieval",
                description: "Recall",
                schema: &schema,
            },
            GeneralToolDefinition {
                name: "archive_read",
                description: "Exact source",
                schema: &schema,
            },
        ],
        pending: None,
        confirmed: Default::default(),
        reads: Vec::new(),
    };
    let answer = endpoint
        .complete_json_with_tool_session(
            "system",
            "question",
            "answer",
            &schema,
            &mut session,
            None,
        )
        .unwrap();
    assert_eq!(answer, json!({"answer":"done"}));
    assert_eq!(session.reads, ["second", "first"]);
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 5);
    for (i, request) in requests.into_iter().enumerate() {
        let request = String::from_utf8(request).unwrap();
        let body: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let tools: Vec<_> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        if i == 0 {
            assert_eq!(body["tool_choice"], "required");
            assert_eq!(tools, ["memory_context_retrieval"]);
        } else {
            assert_eq!(body["tool_choice"], "auto");
            assert_eq!(tools, ["memory_context_retrieval", "archive_read"]);
        }
    }
}

#[test]
fn codex_session_ignores_commentary_on_tool_and_final_turns() {
    struct Session<'a> {
        tools: [GeneralToolDefinition<'a>; 1],
        called: bool,
    }

    impl GeneralToolSession for Session<'_> {
        fn tools(&self) -> &[GeneralToolDefinition<'_>] {
            &self.tools
        }

        fn requires_tool(&self) -> bool {
            !self.called
        }

        fn invoke(&mut self, name: &str, arguments: Value) -> Result<Value, GeneralEndpointError> {
            assert_eq!(name, "recall");
            assert_eq!(arguments, json!({"q":"topic"}));
            self.called = true;
            Ok(json!({"hit":"fact"}))
        }
    }

    let tool_stream = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"type":"response.output_text.delta","delta":"Searching history..."}),
        json!({"type":"response.completed","response":{"output":[
            {"type":"message","phase":"commentary","content":[{"type":"output_text","text":"Searching history..."}]},
            {"type":"function_call","name":"recall","call_id":"call_1","arguments":"{\"q\":\"topic\"}"}
        ]}})
    );
    let final_stream = format!(
        "data: {}\n\ndata: {}\n\ndata: {}\n\n",
        json!({"type":"response.output_text.delta","delta":"Wrapping up."}),
        json!({"type":"response.output_text.delta","delta":"{\"answer\":\"done\"}"}),
        json!({"type":"response.completed","response":{"output":[
            {"type":"message","phase":"commentary","content":[{"type":"output_text","text":"Wrapping up."}]},
            {"type":"message","phase":"final_answer","content":[{"type":"output_text","text":"{\"answer\":\"done\"}"}]}
        ]}})
    );
    let (url, server) = mock_steps(vec![
        (
            "200 OK".into(),
            "Content-Type: text/event-stream\r\n".into(),
            tool_stream,
        ),
        (
            "200 OK".into(),
            "Content-Type: text/event-stream\r\n".into(),
            final_stream,
        ),
    ]);
    let id = CredentialId::new("codex-commentary-session").unwrap();
    let mut credentials = CredentialsConfig::default();
    credentials
        .insert_codex_oauth(id.clone(), "scripted", "account-42")
        .unwrap();
    let endpoint = ConfiguredGeneralEndpoint::from_route(
        &GeneralModelEndpoint {
            provider: ModelProvider::OpenAiCodex,
            model: "gpt-5.6-luna".into(),
            url,
            credential_id: id,
        },
        &credentials,
    )
    .unwrap();
    let schema = json!({"type":"object"});
    let mut session = Session {
        tools: [GeneralToolDefinition {
            name: "recall",
            description: "Find fact",
            schema: &schema,
        }],
        called: false,
    };
    let answer = endpoint
        .complete_json_with_tool_session(
            "system",
            "question",
            "answer",
            &schema,
            &mut session,
            None,
        )
        .unwrap();
    assert!(session.called);
    assert_eq!(answer, json!({"answer":"done"}));
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
fn codex_session_enforces_turn_and_input_byte_bounds() {
    struct BoundedSession<'a> {
        tools: [GeneralToolDefinition<'a>; 1],
        max_results: usize,
        max_input_bytes: usize,
    }

    impl GeneralToolSession for BoundedSession<'_> {
        fn tools(&self) -> &[GeneralToolDefinition<'_>] {
            &self.tools
        }

        fn requires_tool(&self) -> bool {
            false
        }

        fn max_results(&self) -> usize {
            self.max_results
        }

        fn max_input_bytes(&self) -> usize {
            self.max_input_bytes
        }

        fn invoke(&mut self, _: &str, _: Value) -> Result<Value, GeneralEndpointError> {
            Ok(json!({"ok":true}))
        }
    }

    let call = |id: &str| {
        let event = json!({"type":"response.completed","response":{"output":[
            {"type":"function_call","name":"recall","call_id":id,"arguments":"{}"}
        ]}});
        (
            "200 OK".into(),
            "Content-Type: text/event-stream\r\n".into(),
            format!("data: {event}\n\n"),
        )
    };
    let (url, server) = mock_steps(vec![call("call_1"), call("call_2")]);
    let id = CredentialId::new("codex-bounded-session").unwrap();
    let mut credentials = CredentialsConfig::default();
    credentials
        .insert_codex_oauth(id.clone(), "scripted", "account-42")
        .unwrap();
    let endpoint = ConfiguredGeneralEndpoint::from_route(
        &GeneralModelEndpoint {
            provider: ModelProvider::OpenAiCodex,
            model: "scripted".into(),
            url,
            credential_id: id,
        },
        &credentials,
    )
    .unwrap();
    let schema = json!({"type":"object"});
    let mut turn_bounded = BoundedSession {
        tools: [GeneralToolDefinition {
            name: "recall",
            description: "Find fact",
            schema: &schema,
        }],
        max_results: 1,
        max_input_bytes: 16 * 1024,
    };
    let error = endpoint
        .complete_json_with_tool_session(
            "system",
            "question",
            "answer",
            &schema,
            &mut turn_bounded,
            None,
        )
        .unwrap_err();
    assert!(matches!(
        error,
        GeneralEndpointError::InvalidResponse("invalid structured tool continuation")
    ));
    assert_eq!(server.join().unwrap().len(), 2);

    let mut byte_bounded = BoundedSession {
        tools: [GeneralToolDefinition {
            name: "recall",
            description: "Find fact",
            schema: &schema,
        }],
        max_results: 2,
        max_input_bytes: 16,
    };
    let error = endpoint
        .complete_json_with_tool_session(
            "system",
            "question",
            "answer",
            &schema,
            &mut byte_bounded,
            None,
        )
        .unwrap_err();
    assert!(matches!(
        error,
        GeneralEndpointError::InvalidConfiguration("structured tool input exceeded the byte limit")
    ));
}
