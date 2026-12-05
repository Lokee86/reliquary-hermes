use super::*;
use std::io::Read;

const CODEX_COMPAT_VERSION: &str = "0.156.0";
const MAX_EMBEDDING_REQUEST_INPUTS: usize = 16;

/// OpenAI-compatible embedding provider configured from an explicit route.
#[derive(Clone)]
pub struct ConfiguredEmbeddingEndpoint {
    client: reqwest::blocking::Client,
    url: reqwest::Url,
    model: String,
    dimensions: u32,
    normalization: EmbeddingNormalization,
    api_key: SecretString,
    completion_limited: bool,
}

impl ConfiguredEmbeddingEndpoint {
    pub fn from_route(
        route: &EmbeddingModelEndpoint,
        credentials: &CredentialsConfig,
    ) -> Result<Self, EmbeddingEndpointError> {
        Self::from_route_with_completion_limits(route, credentials, true)
    }

    pub(super) fn from_route_with_completion_limits(
        route: &EmbeddingModelEndpoint,
        credentials: &CredentialsConfig,
        completion_limited: bool,
    ) -> Result<Self, EmbeddingEndpointError> {
        if route.provider != ModelProvider::OpenAiReady {
            return Err(EmbeddingEndpointError::InvalidConfiguration(
                "embedding provider is unsupported",
            ));
        }
        if route.model.trim().is_empty() || route.dimensions == 0 {
            return Err(EmbeddingEndpointError::InvalidConfiguration(
                "embedding model and dimensions are required",
            ));
        }
        let url =
            validated_http_url(&route.url).map_err(EmbeddingEndpointError::InvalidConfiguration)?;
        let (secret, _) = credentials
            .auth(&route.credential_id, route.provider)
            .ok_or(EmbeddingEndpointError::InvalidConfiguration(
                "embedding credential is missing or has the wrong provider type",
            ))?;
        let client = reqwest::blocking::Client::builder()
            .timeout(completion_limited.then_some(REQUEST_TIMEOUT))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| EmbeddingEndpointError::Failure("provider client setup failed".into()))?;
        Ok(Self {
            client,
            url,
            model: route.model.clone(),
            dimensions: route.dimensions,
            normalization: route.normalization,
            api_key: secret.clone(),
            completion_limited,
        })
    }

    pub(super) fn provider_identity(&self) -> String {
        // OpenAI-compatible endpoints can expose different spaces under the same model name.
        // The protected API key and its credential ID are independent of this URL.
        let digest = ring::digest::digest(&ring::digest::SHA256, self.url.as_str().as_bytes());
        format!("openai_ready@{}", hex::encode(digest.as_ref()))
    }

    fn request(
        &self,
        mode: EmbeddingMode,
        inputs: &[String],
        limit: usize,
        timeout: Option<Duration>,
    ) -> Result<(Vec<Vec<f32>>, usize), EmbeddingEndpointError> {
        if inputs.is_empty() || inputs.len() > MAX_EMBEDDING_REQUEST_INPUTS || limit == 0 {
            return Err(EmbeddingEndpointError::InvalidConfiguration(
                "bounded request population",
            ));
        }
        let auth = SecretString::new(format!("Bearer {}", self.api_key.0))
            .expect("API key was validated as non-empty");
        let mut request = self.client.post(self.url.clone());
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        let response = request
            .header(reqwest::header::AUTHORIZATION, auth.0.as_str())
            .json(&json!({"model": self.model, "input": inputs, "dimensions": self.dimensions,
                "encoding_format": "float", "input_type": match mode { EmbeddingMode::Query => "search_query", EmbeddingMode::Document => "search_document" }}))
            .send().map_err(|_| EmbeddingEndpointError::Failure("provider request failed".into()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(EmbeddingEndpointError::HttpStatus(status.as_u16()));
        }
        let cap = u64::try_from(limit)
            .ok()
            .and_then(|n| n.checked_add(1))
            .ok_or(EmbeddingEndpointError::InvalidConfiguration(
                "response bound overflow",
            ))?;
        let mut bytes = Vec::new();
        response
            .take(cap)
            .read_to_end(&mut bytes)
            .map_err(|_| EmbeddingEndpointError::Failure("provider response read failed".into()))?;
        if bytes.len() > limit {
            return Err(EmbeddingEndpointError::InvalidResponse(
                "bounded response exceeded",
            ));
        }
        let vectors =
            decode_embedding_response(&bytes, inputs.len(), self.dimensions, self.normalization)?;
        Ok((vectors, bytes.len()))
    }

    fn embed_batches(
        &self,
        mode: EmbeddingMode,
        inputs: &[String],
        mut response_bytes_remaining: Option<usize>,
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        let deadline = self
            .completion_limited
            .then(|| std::time::Instant::now() + Duration::from_secs(60));
        let mut result = Vec::with_capacity(inputs.len());
        for batch in inputs.chunks(MAX_EMBEDDING_REQUEST_INPUTS) {
            let timeout = deadline.map(|deadline| {
                deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .min(REQUEST_TIMEOUT)
            });
            if timeout.is_some_and(|remaining| remaining.is_zero()) {
                return Err(EmbeddingEndpointError::Failure("embedding timeout".into()));
            }
            let limit = response_bytes_remaining.unwrap_or(MAX_RESPONSE_BYTES);
            if limit == 0 {
                return Err(EmbeddingEndpointError::InvalidResponse(
                    "bounded response exceeded",
                ));
            }
            let (vectors, response_bytes) = self.request(mode, batch, limit, timeout)?;
            if let Some(budget) = &mut response_bytes_remaining {
                *budget -= response_bytes;
            }
            result.extend(vectors);
        }
        Ok(result)
    }
}

impl EmbeddingEndpoint for ConfiguredEmbeddingEndpoint {
    fn model(&self) -> Option<&str> {
        Some(&self.model)
    }
    fn dimensions(&self) -> u32 {
        self.dimensions
    }
    fn normalization(&self) -> EmbeddingNormalization {
        self.normalization
    }
    fn supports_bounded_embedding(&self) -> bool {
        true
    }
    fn embed_bounded(
        &self,
        mode: EmbeddingMode,
        inputs: &[String],
        max_response_bytes: usize,
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        if inputs.is_empty() || max_response_bytes == 0 {
            return Err(EmbeddingEndpointError::InvalidConfiguration(
                "bounded request population",
            ));
        }
        self.embed_batches(mode, inputs, Some(max_response_bytes))
    }
    fn embed(
        &self,
        mode: EmbeddingMode,
        inputs: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        self.embed_batches(mode, inputs, None)
    }
}

fn decode_embedding_response(
    bytes: &[u8],
    expected: usize,
    dimensions: u32,
    normalization: EmbeddingNormalization,
) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|_| EmbeddingEndpointError::InvalidResponse("invalid JSON response"))?;
    let data = value.get("data").and_then(Value::as_array).ok_or(
        EmbeddingEndpointError::InvalidResponse("missing embedding data"),
    )?;
    if data.len() != expected {
        return Err(EmbeddingEndpointError::InvalidResponse(
            "embedding count mismatch",
        ));
    }
    let mut output = vec![None; expected];
    for item in data {
        let index = item
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .filter(|i| *i < expected)
            .ok_or(EmbeddingEndpointError::InvalidResponse(
                "invalid embedding index",
            ))?;
        if output[index].is_some() {
            return Err(EmbeddingEndpointError::InvalidResponse(
                "duplicate embedding index",
            ));
        }
        let values = item.get("embedding").and_then(Value::as_array).ok_or(
            EmbeddingEndpointError::InvalidResponse("missing embedding vector"),
        )?;
        if values.len() != dimensions as usize {
            return Err(EmbeddingEndpointError::InvalidResponse(
                "embedding dimension mismatch",
            ));
        }
        let mut vector = Vec::with_capacity(values.len());
        for value in values {
            let number = value.as_f64().filter(|n| n.is_finite()).ok_or(
                EmbeddingEndpointError::InvalidResponse("non-finite embedding value"),
            )?;
            let number = number as f32;
            if !number.is_finite() {
                return Err(EmbeddingEndpointError::InvalidResponse(
                    "non-finite embedding value",
                ));
            }
            vector.push(number);
        }
        if normalization == EmbeddingNormalization::L2 {
            let norm = vector
                .iter()
                .map(|v| (*v as f64) * (*v as f64))
                .sum::<f64>()
                .sqrt();
            if norm == 0.0 || !norm.is_finite() {
                return Err(EmbeddingEndpointError::InvalidResponse(
                    "zero embedding vector",
                ));
            }
            for value in &mut vector {
                *value = (*value as f64 / norm) as f32;
            }
        }
        output[index] = Some(vector);
    }
    output
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or(EmbeddingEndpointError::InvalidResponse(
            "missing indexed embedding",
        ))
}

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

pub(super) fn validated_http_url(value: &str) -> Result<reqwest::Url, &'static str> {
    let url = reqwest::Url::parse(value).map_err(|_| "route URL is invalid")?;
    let local_http = url.scheme() == "http"
        && matches!(
            url.host_str(),
            Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
        );
    if !matches!(url.scheme(), "http" | "https")
        || (url.scheme() == "http" && !local_http)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "route URL must use HTTPS (or loopback HTTP) without embedded credentials or fragments",
        );
    }
    Ok(url)
}

fn response_bytes(response: reqwest::blocking::Response) -> Result<Vec<u8>, String> {
    let bytes = read_response_bytes(response, MAX_RESPONSE_BYTES)?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err("provider response exceeded the 1 MiB limit".into());
    }
    Ok(bytes)
}

fn read_response_bytes(
    response: reqwest::blocking::Response,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    response
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| "provider response read failed".to_owned())?;
    Ok(bytes)
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

fn parse_codex_stream(stream: &str) -> Result<Value, GeneralEndpointError> {
    let (text, _) = parse_codex_turn(stream)?;
    parse_terminal(&text)
}

fn parse_codex_turn(stream: &str) -> Result<(String, Vec<Value>), GeneralEndpointError> {
    let mut event_data = String::new();
    let mut output = String::new();
    let mut completed = false;
    let mut items = Vec::new();
    for line in stream.lines().chain(std::iter::once("")) {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            if event_data == "[DONE]" {
                event_data.clear();
                continue;
            }
            if !event_data.is_empty() {
                let event: Value = serde_json::from_str(&event_data).map_err(|_| {
                    GeneralEndpointError::InvalidResponse("provider stream event is invalid")
                })?;
                match event.get("type").and_then(Value::as_str) {
                    Some("response.output_text.delta") => {
                        if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                            output.push_str(delta);
                        }
                    }
                    Some("response.output_item.done") => {
                        if let Some(item) = event.get("item") {
                            items.push(item.clone());
                        }
                    }
                    Some("response.completed") => {
                        completed = true;
                        if let Some(output) =
                            event.pointer("/response/output").and_then(Value::as_array)
                        {
                            items.clone_from(output);
                        }
                    }
                    Some("response.failed" | "response.incomplete") => {
                        return Err(GeneralEndpointError::Failure(
                            "provider stream did not complete successfully".into(),
                        ));
                    }
                    _ => {}
                }
                event_data.clear();
            }
            continue;
        }
        if let Some(value) = line.strip_prefix("data:") {
            if !event_data.is_empty() {
                event_data.push('\n');
            }
            event_data.push_str(value.trim_start());
        }
    }
    if !completed {
        return Err(GeneralEndpointError::InvalidResponse(
            "provider stream ended before completion",
        ));
    }
    Ok((output, items))
}

fn parse_terminal(text: &str) -> Result<Value, GeneralEndpointError> {
    serde_json::from_str(text.trim())
        .map_err(|_| GeneralEndpointError::InvalidResponse("provider structured output is invalid"))
}

/// Configured OpenAI-compatible structured-output provider endpoint.
#[derive(Clone)]
pub struct ConfiguredGeneralEndpoint {
    client: reqwest::blocking::Client,
    url: reqwest::Url,
    model: String,
    api_key: SecretString,
    provider: ModelProvider,
    account_id: Option<String>,
    reasoning_effort: Option<&'static str>,
    completion_limited: bool,
}

impl ConfiguredGeneralEndpoint {
    pub fn from_route(
        route: &GeneralModelEndpoint,
        credentials: &CredentialsConfig,
    ) -> Result<Self, GeneralEndpointError> {
        Self::from_route_with_reasoning_effort(route, credentials, None)
    }

    pub(super) fn from_route_with_reasoning_effort(
        route: &GeneralModelEndpoint,
        credentials: &CredentialsConfig,
        reasoning_effort: Option<&'static str>,
    ) -> Result<Self, GeneralEndpointError> {
        Self::from_route_with_completion_limits(route, credentials, reasoning_effort, true)
    }

    pub(super) fn from_route_with_completion_limits(
        route: &GeneralModelEndpoint,
        credentials: &CredentialsConfig,
        reasoning_effort: Option<&'static str>,
        completion_limited: bool,
    ) -> Result<Self, GeneralEndpointError> {
        if route.model.trim().is_empty() {
            return Err(GeneralEndpointError::InvalidConfiguration(
                "general model is empty",
            ));
        }
        let url =
            validated_http_url(&route.url).map_err(GeneralEndpointError::InvalidConfiguration)?;
        let (secret, account_id) = credentials
            .auth(&route.credential_id, route.provider)
            .ok_or(GeneralEndpointError::InvalidConfiguration(
                "general route credential is missing or has the wrong provider type",
            ))?;
        let api_key = secret.clone();
        let account_id = account_id.map(str::to_owned);
        let client = reqwest::blocking::Client::builder()
            .timeout(completion_limited.then_some(REQUEST_TIMEOUT))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| GeneralEndpointError::Failure("provider client setup failed".into()))?;
        Ok(Self {
            client,
            url,
            model: route.model.clone(),
            api_key,
            provider: route.provider,
            account_id,
            reasoning_effort,
            completion_limited,
        })
    }
}

impl ConfiguredGeneralEndpoint {
    fn structured_body(
        &self,
        system_prompt: &str,
        user_payload: &str,
        schema_name: &str,
        schema: &Value,
    ) -> Result<(Value, bool), GeneralEndpointError> {
        let (mut body, codex) = match self.provider {
            ModelProvider::OpenAiReady => (
                json!({
                    "model": self.model,
                    "temperature": 0,
                    "messages": [
                        {"role": "system", "content": system_prompt},
                        {"role": "user", "content": user_payload}
                    ],
                    "response_format": {
                        "type": "json_schema",
                        "json_schema": {
                            "name": schema_name,
                            "strict": true,
                            "schema": schema
                        }
                    }
                }),
                false,
            ),
            ModelProvider::OpenAiCodex => {
                self.account_id
                    .as_deref()
                    .ok_or(GeneralEndpointError::InvalidConfiguration(
                        "provider account ID is missing",
                    ))?;
                (
                    json!({
                        "model": self.model,
                        "instructions": system_prompt,
                        "input": [{"role": "user", "content": [{"type": "input_text", "text": user_payload}]}],
                        "parallel_tool_calls": false,
                        "reasoning": {"effort": self.reasoning_effort.unwrap_or("low"), "summary": "auto"},
                        "store": false,
                        "stream": true,
                        "include": [],
                        "text": {"verbosity": "low", "format": {
                            "type": "json_schema", "name": schema_name, "strict": true, "schema": schema
                        }}
                    }),
                    true,
                )
            }
        };
        if !codex && let Some(effort) = self.reasoning_effort {
            body["reasoning_effort"] = json!(effort);
        }
        let responses_lite =
            codex && (self.model.starts_with("gpt-5.6-") || self.model.starts_with("gpt-6-"));
        if responses_lite {
            body["service_tier"] = json!("priority");
            body["reasoning"]["context"] = json!("all_turns");
        }
        Ok((body, codex))
    }

    fn request_body(&self, body: &Value, codex: bool) -> Result<Vec<u8>, GeneralEndpointError> {
        let responses_lite =
            codex && (self.model.starts_with("gpt-5.6-") || self.model.starts_with("gpt-6-"));
        let auth = SecretString::new(format!("Bearer {}", self.api_key.0))
            .expect("API key was validated as non-empty");
        let response = self
            .client
            .post(self.url.clone())
            .header(reqwest::header::AUTHORIZATION, auth.0.as_str())
            .header(
                reqwest::header::ACCEPT,
                if codex {
                    "text/event-stream"
                } else {
                    "application/json"
                },
            );
        let mut request = if codex {
            response
                .header(
                    "ChatGPT-Account-ID",
                    self.account_id.as_deref().unwrap_or_default(),
                )
                .header("originator", "codex_cli_rs")
                .header("version", CODEX_COMPAT_VERSION)
                .header(
                    reqwest::header::USER_AGENT,
                    format!("codex_cli_rs/{CODEX_COMPAT_VERSION}"),
                )
                .header(reqwest::header::CONTENT_TYPE, "application/json")
        } else {
            response
        };
        if responses_lite {
            request = request.header("x-openai-internal-codex-responses-lite", "true");
        }
        let response = request
            .json(body)
            .send()
            .map_err(|_error| GeneralEndpointError::Failure("provider request failed".into()))?;
        let status = response.status();
        let retry_after = retry_after(response.headers());
        if status.as_u16() == 429 {
            return Err(GeneralEndpointError::Backpressure {
                message: "provider returned HTTP 429".into(),
                retry_after,
            });
        }
        if !status.is_success() {
            return Err(GeneralEndpointError::HttpStatus(status.as_u16()));
        }
        if self.completion_limited {
            response_bytes(response).map_err(GeneralEndpointError::Failure)
        } else {
            let mut response = response;
            let mut bytes = Vec::new();
            response.read_to_end(&mut bytes).map_err(|_| {
                GeneralEndpointError::Failure("provider response read failed".into())
            })?;
            Ok(bytes)
        }
    }
}

impl GeneralEndpoint for ConfiguredGeneralEndpoint {
    fn model(&self) -> &str {
        &self.model
    }

    fn complete_json(
        &self,
        system_prompt: &str,
        user_payload: &str,
        schema_name: &str,
        schema: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        let (body, codex) =
            self.structured_body(system_prompt, user_payload, schema_name, schema)?;
        let bytes = self.request_body(&body, codex)?;
        if codex {
            parse_codex_stream(&String::from_utf8_lossy(&bytes))
        } else {
            let message = chat_message(&bytes)?;
            parse_terminal(message.get("content").and_then(Value::as_str).ok_or(
                GeneralEndpointError::InvalidResponse(
                    "provider response is missing structured content",
                ),
            )?)
        }
    }

    fn complete_json_with_tool(
        &self,
        system_prompt: &str,
        user_payload: &str,
        schema_name: &str,
        schema: &Value,
        tool: GeneralTool<'_>,
        run: &mut dyn FnMut(Value) -> Result<Value, GeneralEndpointError>,
    ) -> Result<Value, GeneralEndpointError> {
        if tool.name.is_empty() || tool.max_results == 0 || tool.max_input_bytes == 0 {
            return Err(GeneralEndpointError::InvalidConfiguration(
                "invalid structured tool bounds",
            ));
        }
        let (mut body, codex) =
            self.structured_body(system_prompt, user_payload, schema_name, schema)?;
        let function = json!({
            "name": tool.name,
            "description": "Measure the supplied candidate text with the fixed local tokenizer.",
            "strict": true,
            "parameters": tool.schema
        });
        body["parallel_tool_calls"] = json!(false);
        if codex {
            let mut function = function;
            function["type"] = json!("function");
            body["tools"] = json!([function]);
            body["include"] = json!(["reasoning.encrypted_content"]);
        } else {
            body["tools"] = json!([{"type": "function", "function": function}]);
        }
        let mut seen = std::collections::BTreeSet::new();
        for completed in 0..=tool.max_results {
            if body.to_string().len() > tool.max_input_bytes {
                return Err(GeneralEndpointError::InvalidConfiguration(
                    "structured tool input exceeded the byte limit",
                ));
            }
            let bytes = self.request_body(&body, codex)?;
            let (text, turn, call) = if codex {
                let (text, items) = parse_codex_turn(&String::from_utf8_lossy(&bytes))?;
                let call = one_call(items.iter().filter(|item| item["type"] == "function_call"))?
                    .map(|item| parse_tool_call(&item["call_id"], item, tool.name))
                    .transpose()?;
                let text = if text.is_empty() {
                    items
                        .iter()
                        .filter_map(|item| item["content"].as_array())
                        .flatten()
                        .filter(|item| item["type"] == "output_text")
                        .filter_map(|item| item["text"].as_str())
                        .collect()
                } else {
                    text
                };
                (text, items, call)
            } else {
                let message = chat_message(&bytes)?;
                let calls = message.get("tool_calls").and_then(Value::as_array);
                let call = one_call(calls.into_iter().flatten())?
                    .map(|item| parse_tool_call(&item["id"], &item["function"], tool.name))
                    .transpose()?;
                let text = message
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let assistant = json!({
                    "role": "assistant", "content": message["content"], "tool_calls": message["tool_calls"]
                });
                (text, vec![assistant], call)
            };
            let Some((id, arguments)) = call else {
                return parse_terminal(&text);
            };
            if completed == tool.max_results || !seen.insert(id.clone()) || !text.trim().is_empty()
            {
                return Err(GeneralEndpointError::InvalidResponse(
                    "invalid structured tool continuation",
                ));
            }
            let result = run(arguments)?.to_string();
            if codex {
                let input = body["input"]
                    .as_array_mut()
                    .expect("structured Responses input");
                input.extend(turn);
                input
                    .push(json!({"type": "function_call_output", "call_id": id, "output": result}));
            } else {
                let messages = body["messages"]
                    .as_array_mut()
                    .expect("structured Chat input");
                messages.extend(turn);
                messages.push(json!({"role": "tool", "tool_call_id": id, "content": result}));
            }
        }
        unreachable!("the last turn cannot request another tool result")
    }
}

fn chat_message(bytes: &[u8]) -> Result<Value, GeneralEndpointError> {
    let envelope: Value = serde_json::from_slice(bytes)
        .map_err(|_| GeneralEndpointError::InvalidResponse("provider response is not JSON"))?;
    envelope
        .pointer("/choices/0/message")
        .filter(|message| message.is_object())
        .cloned()
        .ok_or(GeneralEndpointError::InvalidResponse(
            "provider response is missing structured content",
        ))
}

fn one_call<'a>(
    mut calls: impl Iterator<Item = &'a Value>,
) -> Result<Option<&'a Value>, GeneralEndpointError> {
    let first = calls.next();
    if calls.next().is_some() {
        return Err(GeneralEndpointError::InvalidResponse(
            "unexpected parallel tool calls",
        ));
    }
    Ok(first)
}

fn parse_tool_call(
    id: &Value,
    function: &Value,
    tool_name: &str,
) -> Result<(String, Value), GeneralEndpointError> {
    let id = id.as_str().filter(|id| !id.is_empty());
    let arguments = function["arguments"]
        .as_str()
        .and_then(|input| serde_json::from_str(input).ok());
    match (id, arguments) {
        (Some(id), Some(arguments)) if function["name"] == tool_name => {
            Ok((id.to_owned(), arguments))
        }
        _ => Err(GeneralEndpointError::InvalidResponse(
            "unexpected structured tool call",
        )),
    }
}

/// Configured direct decision route using an API-key JSON endpoint.
#[derive(Clone)]
pub struct ConfiguredDecisionEndpoint {
    client: reqwest::blocking::Client,
    url: reqwest::Url,
    model: String,
    api_key: SecretString,
}

impl ConfiguredDecisionEndpoint {
    pub fn from_route(
        route: &DecisionModelEndpoint,
        credentials: &CredentialsConfig,
    ) -> Result<Self, DecisionEndpointError> {
        Self::from_route_with_completion_limits(route, credentials, true)
    }

    pub(super) fn from_route_with_completion_limits(
        route: &DecisionModelEndpoint,
        credentials: &CredentialsConfig,
        completion_limited: bool,
    ) -> Result<Self, DecisionEndpointError> {
        if route.model.trim().is_empty() {
            return Err(DecisionEndpointError::InvalidConfiguration(
                "decision model is empty",
            ));
        }
        let url =
            validated_http_url(&route.url).map_err(DecisionEndpointError::InvalidConfiguration)?;
        let (secret, _) = credentials
            .auth(&route.credential_id, ModelProvider::OpenAiReady)
            .ok_or(DecisionEndpointError::InvalidConfiguration(
                "decision route requires an API-key credential",
            ))?;
        Self::with_transport(url, route.model.clone(), secret.clone(), completion_limited)
    }

    /// Build the bounded native decision client with an in-memory host credential.
    pub fn native(url: &str, model: &str, api_key: &str) -> Result<Self, DecisionEndpointError> {
        if model.trim().is_empty() || model.chars().any(char::is_control) {
            return Err(DecisionEndpointError::InvalidConfiguration(
                "decision model is invalid",
            ));
        }
        let url = validated_http_url(url).map_err(DecisionEndpointError::InvalidConfiguration)?;
        reqwest::header::HeaderValue::from_str(api_key)
            .map_err(|_| DecisionEndpointError::InvalidConfiguration("invalid API key"))?;
        let api_key = SecretString::new(api_key)
            .map_err(|_| DecisionEndpointError::InvalidConfiguration("invalid API key"))?;
        Self::with_transport(url, model.to_owned(), api_key, true)
    }

    fn with_transport(
        url: reqwest::Url,
        model: String,
        api_key: SecretString,
        completion_limited: bool,
    ) -> Result<Self, DecisionEndpointError> {
        let client = reqwest::blocking::Client::builder()
            .timeout(completion_limited.then_some(REQUEST_TIMEOUT))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| DecisionEndpointError::Failure("provider client setup failed".into()))?;
        Ok(Self {
            client,
            url,
            model,
            api_key,
        })
    }
}

impl DecisionEndpoint for ConfiguredDecisionEndpoint {
    fn model(&self) -> &str {
        &self.model
    }

    fn evaluate(&self, state: &Value, questions: &Value) -> Result<Value, DecisionEndpointError> {
        self.evaluate_bounded(state, questions, MAX_RESPONSE_BYTES)
    }

    fn evaluate_bounded(
        &self,
        state: &Value,
        questions: &Value,
        max_response_bytes: usize,
    ) -> Result<Value, DecisionEndpointError> {
        let response = self
            .client
            .post(self.url.clone())
            .bearer_auth(self.api_key.0.as_str())
            .json(&json!({"model": self.model, "state": state, "questions": questions}))
            .send()
            .map_err(|_error| DecisionEndpointError::Failure("provider request failed".into()))?;
        let status = response.status();
        let retry_after = retry_after(response.headers());
        if status.as_u16() == 429 {
            return Err(DecisionEndpointError::Backpressure {
                message: "provider returned HTTP 429".into(),
                retry_after,
            });
        }
        if !status.is_success() {
            return Err(DecisionEndpointError::HttpStatus(status.as_u16()));
        }
        let bytes = if max_response_bytes < MAX_RESPONSE_BYTES {
            let bytes = read_response_bytes(response, max_response_bytes)
                .map_err(DecisionEndpointError::Failure)?;
            if bytes.len() > max_response_bytes {
                return Err(DecisionEndpointError::InvalidResponse(
                    "response exceeded the byte limit",
                ));
            }
            bytes
        } else {
            response_bytes(response).map_err(DecisionEndpointError::Failure)?
        };
        serde_json::from_slice(&bytes)
            .map_err(|_| DecisionEndpointError::InvalidResponse("provider response is not JSON"))
    }
}
