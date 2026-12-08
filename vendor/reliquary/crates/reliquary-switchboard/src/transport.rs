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
            .connect_timeout(REQUEST_TIMEOUT)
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
const MAX_UNLIMITED_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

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
    let take = u64::try_from(limit)
        .ok()
        .and_then(|limit| limit.checked_add(1))
        .ok_or_else(|| "provider response read limit overflowed".to_owned())?;
    let mut bytes = Vec::new();
    response
        .take(take)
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
    parse_terminal(&parse_codex_text(stream)?)
}

fn extract_codex_text(items: &[Value], delta_text: String) -> String {
    let mut saw_message = false;
    for item in items.iter().rev() {
        if item["type"] != "message" {
            continue;
        }
        saw_message = true;
        if item["phase"] == "commentary" {
            continue;
        }
        let final_text: String = item["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|content| content["type"] == "output_text")
            .filter_map(|content| content["text"].as_str())
            .collect();
        if !final_text.is_empty() {
            return final_text;
        }
    }
    if saw_message {
        String::new()
    } else {
        delta_text
    }
}

fn parse_codex_text(stream: &str) -> Result<String, GeneralEndpointError> {
    let (text, items) = parse_codex_turn(stream)?;
    Ok(extract_codex_text(&items, text))
}

fn codex_event_data(stream: &str) -> impl Iterator<Item = String> + '_ {
    let mut event_data = String::new();
    stream
        .lines()
        .chain(std::iter::once(""))
        .filter_map(move |line| {
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                let data = std::mem::take(&mut event_data);
                return (!data.is_empty() && data != "[DONE]").then_some(data);
            }
            if let Some(value) = line.strip_prefix("data:") {
                if !event_data.is_empty() {
                    event_data.push('\n');
                }
                event_data.push_str(value.trim_start());
            }
            None
        })
}

fn parse_codex_turn(stream: &str) -> Result<(String, Vec<Value>), GeneralEndpointError> {
    let mut output = String::new();
    let mut completed = false;
    let mut items = Vec::new();
    for data in codex_event_data(stream) {
        let event: Value = serde_json::from_str(&data).map_err(|_| {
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
                if let Some(output) = event.pointer("/response/output").and_then(Value::as_array) {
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
    }
    if !completed {
        return Err(GeneralEndpointError::InvalidResponse(
            "provider stream ended before completion",
        ));
    }
    Ok((output, items))
}

fn response_token_counts(bytes: &[u8], codex: bool) -> Option<(u64, u64)> {
    if codex {
        let stream = String::from_utf8_lossy(bytes);
        codex_event_data(&stream)
            .filter(|data| {
                data.contains("response.completed")
                    || data.contains("response.incomplete")
                    || data.contains("response.failed")
            })
            .filter_map(|data| serde_json::from_str::<Value>(&data).ok())
            .find_map(|event| match event["type"].as_str() {
                Some("response.completed" | "response.incomplete" | "response.failed") => {
                    let usage = event.pointer("/response/usage")?;
                    Some((
                        usage["input_tokens"].as_u64()?,
                        usage["output_tokens"].as_u64()?,
                    ))
                }
                _ => None,
            })
    } else {
        let response: Value = serde_json::from_slice(bytes).ok()?;
        let usage = response.get("usage")?;
        Some((
            usage["prompt_tokens"].as_u64()?,
            usage["completion_tokens"].as_u64()?,
        ))
    }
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
            .connect_timeout(REQUEST_TIMEOUT)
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
    fn uses_responses_lite(&self) -> bool {
        self.model.starts_with("gpt-5.6-")
            || self.model.starts_with("gpt-6-")
            || self.model.starts_with("gpt-6.")
    }

    fn completion_body(
        &self,
        system_prompt: &str,
        user_payload: &str,
    ) -> Result<(Value, bool), GeneralEndpointError> {
        let (mut body, codex) = match self.provider {
            ModelProvider::OpenAiReady => (
                json!({
                    "model": self.model,
                    "temperature": 0,
                    "messages": [
                        {"role": "system", "content": system_prompt},
                        {"role": "user", "content": user_payload}
                    ]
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
                        "text": {"verbosity": "low"}
                    }),
                    true,
                )
            }
        };
        if !codex && let Some(effort) = self.reasoning_effort {
            body["reasoning_effort"] = json!(effort);
        }
        let responses_lite = codex && self.uses_responses_lite();
        if responses_lite {
            body["service_tier"] = json!("priority");
            body["reasoning"]["context"] = json!("all_turns");
        }
        Ok((body, codex))
    }

    fn structured_body(
        &self,
        system_prompt: &str,
        user_payload: &str,
        schema_name: &str,
        schema: &Value,
    ) -> Result<(Value, bool), GeneralEndpointError> {
        let (mut body, codex) = self.completion_body(system_prompt, user_payload)?;
        if codex {
            body["text"]["format"] = json!({"type": "json_schema", "name": schema_name,
                                             "strict": true, "schema": schema});
        } else {
            body["response_format"] = json!({"type": "json_schema", "json_schema": {
                "name": schema_name, "strict": true, "schema": schema
            }});
        }
        Ok((body, codex))
    }

    fn request_body(&self, body: &Value, codex: bool) -> Result<Vec<u8>, GeneralEndpointError> {
        let payload = serde_json::to_vec(body).map_err(|_| {
            GeneralEndpointError::InvalidConfiguration("provider request serialization failed")
        })?;
        self.request_json_bytes(payload, codex)
    }

    fn request_json_bytes(
        &self,
        payload: Vec<u8>,
        codex: bool,
    ) -> Result<Vec<u8>, GeneralEndpointError> {
        let responses_lite = codex && self.uses_responses_lite();
        let compatibility_version = if self.model.starts_with("gpt-6.") {
            "0.173.0-alpha.4.1"
        } else {
            CODEX_COMPAT_VERSION
        };
        let auth = SecretString::new(format!("Bearer {}", self.api_key.0))
            .expect("API key was validated as non-empty");
        let response = self
            .client
            .post(self.url.clone())
            .header(reqwest::header::AUTHORIZATION, auth.0.as_str())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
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
                .header("version", compatibility_version)
                .header(
                    reqwest::header::USER_AGENT,
                    format!("codex_cli_rs/{compatibility_version}"),
                )
        } else {
            response
        };
        if responses_lite {
            request = request.header("x-openai-internal-codex-responses-lite", "true");
        }
        let response = request
            .body(payload)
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
            let bytes = read_response_bytes(response, MAX_UNLIMITED_RESPONSE_BYTES)
                .map_err(GeneralEndpointError::Failure)?;
            if bytes.len() > MAX_UNLIMITED_RESPONSE_BYTES {
                return Err(GeneralEndpointError::Failure(
                    "provider response exceeded the 64 MiB safety ceiling".into(),
                ));
            }
            Ok(bytes)
        }
    }
}

impl GeneralEndpoint for ConfiguredGeneralEndpoint {
    fn model(&self) -> &str {
        &self.model
    }

    fn complete_text(
        &self,
        system_prompt: &str,
        user_payload: &str,
    ) -> Result<String, GeneralEndpointError> {
        self.complete_plain_text(system_prompt, user_payload, None)
    }

    fn complete_text_with_usage(
        &self,
        system_prompt: &str,
        user_payload: &str,
        observe: &mut CompletionUsageObserver<'_>,
    ) -> Result<String, GeneralEndpointError> {
        self.complete_plain_text(system_prompt, user_payload, Some(observe))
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
        self.complete_tool_turns(
            system_prompt,
            user_payload,
            schema_name,
            schema,
            tool,
            None,
            run,
            None,
        )
    }

    fn complete_json_with_required_tool(
        &self,
        system_prompt: &str,
        user_payload: &str,
        schema_name: &str,
        schema: &Value,
        tool: GeneralTool<'_>,
        description: &str,
        run: &mut dyn FnMut(Value) -> Result<Value, GeneralEndpointError>,
    ) -> Result<Value, GeneralEndpointError> {
        self.complete_tool_turns(
            system_prompt,
            user_payload,
            schema_name,
            schema,
            tool,
            Some(description),
            run,
            None,
        )
    }

    fn complete_json_with_required_tool_and_usage(
        &self,
        system_prompt: &str,
        user_payload: &str,
        schema_name: &str,
        schema: &Value,
        tool: GeneralTool<'_>,
        description: &str,
        run: &mut dyn FnMut(Value) -> Result<Value, GeneralEndpointError>,
        observe: &mut CompletionUsageObserver<'_>,
    ) -> Result<Value, GeneralEndpointError> {
        self.complete_tool_turns(
            system_prompt,
            user_payload,
            schema_name,
            schema,
            tool,
            Some(description),
            run,
            Some(observe),
        )
    }

    fn complete_json_with_tool_session(
        &self,
        system_prompt: &str,
        user_payload: &str,
        schema_name: &str,
        schema: &Value,
        session: &mut dyn GeneralToolSession,
        observe: Option<&mut CompletionUsageObserver<'_>>,
    ) -> Result<Value, GeneralEndpointError> {
        let bounds = (session.max_results(), session.max_input_bytes());
        self.complete_tool_session(
            system_prompt,
            user_payload,
            schema_name,
            schema,
            session,
            bounds,
            observe,
        )
    }
}

struct SingleToolSession<'a, 'b> {
    tool: [GeneralToolDefinition<'a>; 1],
    required: bool,
    run: &'b mut dyn FnMut(Value) -> Result<Value, GeneralEndpointError>,
}

impl GeneralToolSession for SingleToolSession<'_, '_> {
    fn tools(&self) -> &[GeneralToolDefinition<'_>] {
        &self.tool
    }

    fn requires_tool(&self) -> bool {
        self.required
    }

    fn invoke(&mut self, _: &str, arguments: Value) -> Result<Value, GeneralEndpointError> {
        let result = (self.run)(arguments)?;
        self.required = false;
        Ok(result)
    }
}

impl ConfiguredGeneralEndpoint {
    fn request_with_usage(
        &self,
        body: &Value,
        codex: bool,
        observe: &mut Option<&mut CompletionUsageObserver<'_>>,
    ) -> Result<Vec<u8>, GeneralEndpointError> {
        let payload = serde_json::to_vec(body).map_err(|_| {
            GeneralEndpointError::InvalidConfiguration("provider request serialization failed")
        })?;
        self.request_json_with_usage(payload, codex, observe)
    }

    fn request_json_with_usage(
        &self,
        payload: Vec<u8>,
        codex: bool,
        observe: &mut Option<&mut CompletionUsageObserver<'_>>,
    ) -> Result<Vec<u8>, GeneralEndpointError> {
        let response = self.request_json_bytes(payload, codex);
        if let Some(observe) = observe {
            let counts = response
                .as_ref()
                .ok()
                .and_then(|bytes| response_token_counts(bytes, codex));
            let http_error_status = match &response {
                Err(GeneralEndpointError::HttpStatus(status)) => Some(*status),
                Err(GeneralEndpointError::Backpressure { .. }) => Some(429),
                _ => None,
            };
            observe(CompletionUsage {
                input_tokens: counts.map(|(input, _)| input),
                output_tokens: counts.map(|(_, output)| output),
                response_received: response.is_ok(),
                http_error_status,
            })?;
        }
        response
    }

    fn complete_plain_text(
        &self,
        system_prompt: &str,
        user_payload: &str,
        mut observe: Option<&mut CompletionUsageObserver<'_>>,
    ) -> Result<String, GeneralEndpointError> {
        let (body, codex) = self.completion_body(system_prompt, user_payload)?;
        let bytes = self.request_with_usage(&body, codex, &mut observe)?;
        let text = if codex {
            parse_codex_text(&String::from_utf8_lossy(&bytes))?
        } else {
            chat_message(&bytes)?["content"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        };
        if text.trim().is_empty() {
            return Err(GeneralEndpointError::InvalidResponse(
                "provider returned no completion text",
            ));
        }
        Ok(text)
    }

    #[allow(clippy::too_many_arguments)]
    fn complete_tool_turns(
        &self,
        system_prompt: &str,
        user_payload: &str,
        schema_name: &str,
        schema: &Value,
        tool: GeneralTool<'_>,
        required_tool_description: Option<&str>,
        run: &mut dyn FnMut(Value) -> Result<Value, GeneralEndpointError>,
        observe: Option<&mut CompletionUsageObserver<'_>>,
    ) -> Result<Value, GeneralEndpointError> {
        let mut session = SingleToolSession {
            tool: [GeneralToolDefinition {
                name: tool.name,
                description: required_tool_description.unwrap_or(
                    "Measure the supplied candidate text with the fixed local tokenizer.",
                ),
                schema: tool.schema,
            }],
            required: required_tool_description.is_some(),
            run,
        };
        self.complete_tool_session(
            system_prompt,
            user_payload,
            schema_name,
            schema,
            &mut session,
            (tool.max_results, tool.max_input_bytes),
            observe,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn complete_tool_session(
        &self,
        system_prompt: &str,
        user_payload: &str,
        schema_name: &str,
        schema: &Value,
        session: &mut dyn GeneralToolSession,
        (max_results, max_input_bytes): (usize, usize),
        mut observe: Option<&mut CompletionUsageObserver<'_>>,
    ) -> Result<Value, GeneralEndpointError> {
        if max_results == 0 || max_input_bytes == 0 {
            return Err(GeneralEndpointError::InvalidConfiguration(
                "invalid structured tool bounds",
            ));
        }
        let (mut body, codex) =
            self.structured_body(system_prompt, user_payload, schema_name, schema)?;
        body["parallel_tool_calls"] = json!(false);
        if codex {
            body["include"] = json!(["reasoning.encrypted_content"]);
        }
        let mut seen = std::collections::BTreeSet::new();
        for completed in 0..=max_results {
            let required = session.requires_tool();
            let tools = session.tools();
            if tools.is_empty() || tools.iter().any(|tool| tool.name.is_empty()) {
                return Err(GeneralEndpointError::InvalidConfiguration(
                    "invalid structured tool list",
                ));
            }
            body["tools"] = Value::Array(
                tools
                    .iter()
                    .map(|tool| {
                        let mut function = json!({
                            "name": tool.name,
                            "description": tool.description,
                            "strict": true,
                            "parameters": tool.schema
                        });
                        if codex {
                            function["type"] = json!("function");
                            function
                        } else {
                            json!({"type": "function", "function": function})
                        }
                    })
                    .collect(),
            );
            if required {
                body["tool_choice"] = json!("required");
            } else if body.get("tool_choice").is_some() {
                body["tool_choice"] = json!("auto");
            }
            let payload = serde_json::to_vec(&body).map_err(|_| {
                GeneralEndpointError::InvalidConfiguration(
                    "structured tool request serialization failed",
                )
            })?;
            if payload.len() > max_input_bytes {
                return Err(GeneralEndpointError::InvalidConfiguration(
                    "structured tool input exceeded the byte limit",
                ));
            }
            let bytes = self.request_json_with_usage(payload, codex, &mut observe)?;
            let (text, turn, call) = if codex {
                let (text, items) = parse_codex_turn(&String::from_utf8_lossy(&bytes))?;
                let call = one_call(items.iter().filter(|item| item["type"] == "function_call"))?
                    .map(|item| parse_tool_call(&item["call_id"], item, tools))
                    .transpose()?;
                let text = extract_codex_text(&items, text);
                (text, items, call)
            } else {
                let message = chat_message(&bytes)?;
                let calls = message.get("tool_calls").and_then(Value::as_array);
                let call = one_call(calls.into_iter().flatten())?
                    .map(|item| parse_tool_call(&item["id"], &item["function"], tools))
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
            let Some((id, name, arguments)) = call else {
                if required {
                    return Err(GeneralEndpointError::InvalidResponse(
                        "provider answered before the required tool call",
                    ));
                }
                let answer = parse_terminal(&text)?;
                session.accept_response()?;
                return Ok(answer);
            };
            if completed == max_results || !seen.insert(id.clone()) || !text.trim().is_empty() {
                return Err(GeneralEndpointError::InvalidResponse(
                    "invalid structured tool continuation",
                ));
            }
            session.accept_response()?;
            let result = session.invoke(&name, arguments)?.to_string();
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
    tools: &[GeneralToolDefinition<'_>],
) -> Result<(String, String, Value), GeneralEndpointError> {
    let id = id.as_str().filter(|id| !id.is_empty());
    let name = function["name"].as_str();
    let arguments = function["arguments"]
        .as_str()
        .and_then(|input| serde_json::from_str(input).ok());
    match (id, name, arguments) {
        (Some(id), Some(name), Some(arguments)) if tools.iter().any(|tool| tool.name == name) => {
            Ok((id.to_owned(), name.to_owned(), arguments))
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
            .connect_timeout(REQUEST_TIMEOUT)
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
