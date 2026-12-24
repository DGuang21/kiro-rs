use std::collections::{HashSet, VecDeque};
use std::pin::Pin;

use anyhow::Context;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use serde_json::{Map, Value};

use super::endpoint::RequestContext;

pub const CREATE_RESPONSE_FEATURE_KEY: &str =
    "8242f5d7e306898aef7ec21ccbe97fd8e9150efbe8f093b12c8dc8b7d46fb604";
pub const CREATE_RESPONSE_AUXILIARY_FEATURE_KEY: &str =
    "d569f7177d4ed245e41336ec6eb9bdd58d6fb56e4c4701f71ea809c9b8ffaa8e";

pub const KIRO_AGENT_VERSION: &str = "0.66.172";

pub fn feature_configuration_url(host: &str) -> String {
    format!("https://{host}/")
}

pub fn feature_configuration_body(version: &str, profile_arn: Option<&str>) -> String {
    let mut body = Map::new();
    body.insert("origin".into(), Value::String("AI_EDITOR".into()));
    body.insert("version".into(), Value::String(version.into()));
    if let Some(profile_arn) = profile_arn {
        body.insert("profileArn".into(), Value::String(profile_arn.into()));
    }
    Value::Object(body).to_string()
}

pub fn response_user_agent(version: &str, machine_id: &str) -> String {
    format!("KiroIDE {version} {machine_id} KAS/{KIRO_AGENT_VERSION} acp-client/kiro-ide")
}

pub fn create_response_enabled(value: &Value) -> bool {
    match value {
        Value::Object(object) => object.iter().any(|(key, value)| {
            (matches!(
                key.as_str(),
                CREATE_RESPONSE_FEATURE_KEY | CREATE_RESPONSE_AUXILIARY_FEATURE_KEY
            ) && value
                .as_str()
                .is_some_and(|value| value == "create_response"))
                || create_response_enabled(value)
        }),
        Value::Array(values) => values.iter().any(create_response_enabled),
        _ => false,
    }
}

pub fn request_url(host: &str) -> String {
    format!("https://{host}/v1/responses")
}

fn tool_result_output(content: &[Value]) -> String {
    content
        .iter()
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

fn document_content(document: &Value) -> Option<Value> {
    let extension = document.get("format")?.as_str()?.to_ascii_lowercase();
    let mime = match extension.as_str() {
        "pdf" => "application/pdf",
        "csv" => "text/csv",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "html" => "text/html",
        "txt" => "text/plain",
        "md" => "text/markdown",
        _ => "application/octet-stream",
    };
    let bytes = document.pointer("/source/bytes")?.as_str()?;
    let name = document.get("name")?.as_str()?;
    Some(serde_json::json!({
        "type": "input_file",
        "filename": format!("{name}.{extension}"),
        "file_data": format!("data:{mime};base64,{bytes}"),
    }))
}

fn append_user_items(message: &Value, input: &mut Vec<Value>) {
    let Some(user) = message.get("userInputMessage") else {
        return;
    };
    if let Some(results) = user
        .pointer("/userInputMessageContext/toolResults")
        .and_then(Value::as_array)
    {
        for result in results {
            let Some(call_id) = result.get("toolUseId").and_then(Value::as_str) else {
                continue;
            };
            input.push(serde_json::json!({
                "type": "function_call_output",
                "call_id": call_id,
                "output": tool_result_output(result.get("content").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])),
            }));
        }
    }

    let text = user
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let has_images = user
        .get("images")
        .and_then(Value::as_array)
        .is_some_and(|images| !images.is_empty());
    let has_documents = user
        .get("documents")
        .and_then(Value::as_array)
        .is_some_and(|documents| !documents.is_empty());
    let mut content = Vec::new();
    if !text.is_empty() {
        content.push(serde_json::json!({"type": "input_text", "text": text}));
    }
    if let Some(images) = user.get("images").and_then(Value::as_array) {
        for image in images {
            let Some(format) = image.get("format").and_then(Value::as_str) else {
                continue;
            };
            let Some(bytes) = image.pointer("/source/bytes").and_then(Value::as_str) else {
                continue;
            };
            content.push(serde_json::json!({
                "type": "input_image",
                "image_url": format!("data:image/{};base64,{bytes}", format.to_ascii_lowercase()),
            }));
        }
    }
    if let Some(documents) = user.get("documents").and_then(Value::as_array) {
        content.extend(documents.iter().filter_map(document_content));
    }
    if !content.is_empty() {
        let content = if !has_images && !has_documents && content.len() == 1 {
            Value::String(text.to_string())
        } else {
            Value::Array(content)
        };
        input.push(serde_json::json!({"role": "user", "content": content}));
    }
}

fn append_assistant_items(message: &Value, input: &mut Vec<Value>) {
    let Some(assistant) = message.get("assistantResponseMessage") else {
        return;
    };
    if let Some(reasoning) = assistant.get("reasoningContent") {
        input.push(serde_json::json!({
            "type": "reasoning",
            "summary": [],
            "encrypted_content": reasoning.to_string(),
        }));
    }
    if let Some(content) = assistant
        .get("content")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        input.push(serde_json::json!({"role": "assistant", "content": content}));
    }
    if let Some(tools) = assistant.get("toolUses").and_then(Value::as_array) {
        for tool in tools {
            let Some(call_id) = tool.get("toolUseId").and_then(Value::as_str) else {
                continue;
            };
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            let input_value = tool
                .get("input")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            let arguments = input_value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| input_value.to_string());
            input.push(serde_json::json!({
                "type": "function_call",
                "call_id": call_id,
                "name": name,
                "arguments": arguments,
            }));
        }
    }
}

fn response_tools(state: &Value) -> Option<Vec<Value>> {
    let tools = state
        .pointer("/currentMessage/userInputMessage/userInputMessageContext/tools")
        .and_then(Value::as_array)?;
    let converted = tools
        .iter()
        .filter_map(|tool| {
            let specification = tool.get("toolSpecification")?;
            let name = specification.get("name")?.as_str()?;
            Some(serde_json::json!({
                "type": "function",
                "name": name,
                "description": specification.get("description").cloned().unwrap_or_default(),
                "parameters": specification.pointer("/inputSchema/json").cloned().unwrap_or_else(|| serde_json::json!({"type": "object", "properties": {}})),
            }))
        })
        .collect::<Vec<_>>();
    (!converted.is_empty()).then_some(converted)
}

fn response_reasoning(fields: Option<&Value>) -> Option<Value> {
    let fields = fields?;
    let effort = fields
        .pointer("/output_config/effort")
        .or_else(|| fields.pointer("/reasoning/effort"))
        .and_then(Value::as_str);
    let thinking_type = fields.pointer("/thinking/type").and_then(Value::as_str);
    let summary = fields.pointer("/thinking/display").and_then(Value::as_str);
    let mut reasoning = Map::new();
    if let Some(value) = thinking_type {
        reasoning.insert("type".into(), Value::String(value.to_string()));
    }
    if let Some(value) = effort {
        reasoning.insert("effort".into(), Value::String(value.to_string()));
    }
    if let Some(value) = summary {
        reasoning.insert("summary".into(), Value::String(value.to_string()));
    }
    (!reasoning.is_empty()).then_some(Value::Object(reasoning))
}

pub fn convert_request(body: &str, ctx: &RequestContext<'_>) -> anyhow::Result<String> {
    let value: Value = serde_json::from_str(body).context("解析 conversationState 失败")?;
    let state = value
        .get("conversationState")
        .context("缺少 conversationState")?;
    let current = state.get("currentMessage").context("缺少 currentMessage")?;
    let model = current
        .pointer("/userInputMessage/modelId")
        .and_then(Value::as_str)
        .context("缺少 modelId")?;
    let mut input = Vec::new();
    if let Some(history) = state.get("history").and_then(Value::as_array) {
        for message in history {
            append_user_items(message, &mut input);
            append_assistant_items(message, &mut input);
        }
    }
    append_user_items(current, &mut input);

    let mut request = Map::new();
    request.insert("model".into(), Value::String(model.to_string()));
    request.insert("input".into(), Value::Array(input));
    if let Some(system) = value
        .get("systemPrompt")
        .or_else(|| state.get("systemPrompt"))
    {
        request.insert("instructions".into(), system.clone());
    }
    if let Some(tools) = response_tools(state) {
        request.insert("tools".into(), Value::Array(tools));
    }
    request.insert("stream".into(), Value::Bool(true));
    request.insert("origin".into(), Value::String("AI_EDITOR".into()));
    if let Some(profile) = ctx.credentials.streaming_profile_arn() {
        request.insert("profileArn".into(), Value::String(profile));
    }

    let mut metadata = Map::new();
    let agent_mode = value
        .get("agentMode")
        .or_else(|| state.get("agentMode"))
        .and_then(Value::as_str)
        .unwrap_or("default-v2");
    let mode_identifier = value
        .get("modeIdentifier")
        .and_then(Value::as_str)
        .unwrap_or(agent_mode);
    metadata.insert("kiro:agent_mode".into(), Value::String(agent_mode.into()));
    metadata.insert(
        "kiro:mode_identifier".into(),
        Value::String(mode_identifier.into()),
    );
    if let Some(mode) = state.get("agentTaskType").and_then(Value::as_str) {
        if mode == "spectask" {
            metadata.insert("kiro:agent_task_type".into(), Value::String(mode.into()));
        }
    }
    let conversation_id = state.get("conversationId").and_then(Value::as_str);
    for (source, target) in [
        ("conversationId", "kiro:conversation_id"),
        ("rootConversationId", "kiro:root_conversation_id"),
        ("agentContinuationId", "kiro:agent_continuation_id"),
    ] {
        let id = if source == "agentContinuationId" && !ctx.invocation_id.is_empty() {
            Some(ctx.invocation_id)
        } else {
            state.get(source).and_then(Value::as_str).or_else(|| {
                (source == "rootConversationId")
                    .then_some(conversation_id)
                    .flatten()
            })
        };
        if let Some(id) = id {
            metadata.insert(target.into(), Value::String(id.into()));
        }
    }
    if !metadata.is_empty() {
        request.insert("metadata".into(), Value::Object(metadata));
    }
    if let Some(reasoning) = response_reasoning(value.get("additionalModelRequestFields")) {
        request.insert("reasoning".into(), reasoning);
    }
    serde_json::to_string(&Value::Object(request)).context("序列化 Responses 请求失败")
}

pub fn decorate_request(
    request: reqwest::RequestBuilder,
    ctx: &RequestContext<'_>,
) -> reqwest::RequestBuilder {
    let version = super::kiro_version::effective(&ctx.config.kiro_version);
    let mut request = request
        .header("x-amzn-kiro-origin", "AI_EDITOR")
        .header("x-amzn-codewhisperer-optout", "false")
        .header("Authorization", format!("Bearer {}", ctx.token));
    if let Some(arn) = ctx.credentials.streaming_profile_arn() {
        request = request.header("x-amzn-kiro-profile", arn);
    }
    request = request
        .header("user-agent", response_user_agent(&version, ctx.machine_id))
        .header(
            "x-amzn-kiro-attempt",
            format!(
                "{};max={}",
                ctx.attempt,
                ctx.max_attempts + ctx.attempt.saturating_sub(1)
            ),
        )
        .header("x-amzn-kiro-fallback", "0;max=0")
        .header("content-length", ctx.body_len)
        .header("host", ctx.runtime_host())
        .header("connection", "close");
    if let Some(token_type) = ctx.credentials.ide_token_type_header() {
        request = request.header("TokenType", token_type);
    }
    request
}

pub fn normalize_error_body(body: &str) -> String {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return body.to_string();
    };
    let Some(error) = value.get("error") else {
        return body.to_string();
    };
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Upstream request failed");
    let code = error
        .get("code")
        .or_else(|| error.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let reason = match code {
        "rate_limit_exceeded" | "too_many_requests" => "USER_REQUEST_RATE_EXCEEDED".to_string(),
        "server_is_overloaded" => "MODEL_TEMPORARILY_UNAVAILABLE".to_string(),
        "context_length_exceeded" => "CONTENT_LENGTH_EXCEEDS_THRESHOLD".to_string(),
        "model_not_found" => "INVALID_MODEL_ID".to_string(),
        "credit_balance_exhausted" => "OVERAGE_REQUEST_LIMIT_EXCEEDED".to_string(),
        other => other
            .strip_prefix("kiro:")
            .unwrap_or(other)
            .replace('-', "_")
            .to_ascii_uppercase(),
    };
    let mut output = serde_json::json!({"message": message, "reason": reason});
    if let Some(retry_after) = value.get("retryAfterMilliseconds") {
        output["retryAfterMilliseconds"] = retry_after.clone();
    }
    output.to_string()
}

type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>;

struct ResponseStreamState {
    stream: ByteStream,
    buffer: Vec<u8>,
    output: VecDeque<Bytes>,
    finished: bool,
    refusal_delta: bool,
    refusal: String,
    open_tools: VecDeque<String>,
    argument_deltas: HashSet<String>,
}

fn encode_header(output: &mut Vec<u8>, name: &str, value: &str) {
    output.push(name.len() as u8);
    output.extend_from_slice(name.as_bytes());
    output.push(7);
    output.extend_from_slice(&(value.len() as u16).to_be_bytes());
    output.extend_from_slice(value.as_bytes());
}

fn encode_frame(event_type: &str, payload: Value) -> Bytes {
    let payload = payload.to_string();
    let mut headers = Vec::new();
    encode_header(&mut headers, ":message-type", "event");
    encode_header(&mut headers, ":event-type", event_type);
    encode_header(&mut headers, ":content-type", "application/json");
    encode_raw_frame(headers, payload.into_bytes())
}

fn encode_raw_frame(headers: Vec<u8>, payload: Vec<u8>) -> Bytes {
    let total = 12 + headers.len() + payload.len() + 4;
    let mut output = Vec::with_capacity(total);
    output.extend_from_slice(&(total as u32).to_be_bytes());
    output.extend_from_slice(&(headers.len() as u32).to_be_bytes());
    let prelude_crc = super::parser::crc::crc32(&output);
    output.extend_from_slice(&prelude_crc.to_be_bytes());
    output.extend_from_slice(&headers);
    output.extend_from_slice(&payload);
    let message_crc = super::parser::crc::crc32(&output);
    output.extend_from_slice(&message_crc.to_be_bytes());
    Bytes::from(output)
}

fn encode_error(code: &str, message: &str) -> Bytes {
    let mut headers = Vec::new();
    encode_header(&mut headers, ":message-type", "error");
    encode_header(&mut headers, ":error-code", code);
    encode_raw_frame(headers, message.as_bytes().to_vec())
}

impl ResponseStreamState {
    fn new(response: reqwest::Response) -> Self {
        Self {
            stream: Box::pin(response.bytes_stream()),
            buffer: Vec::new(),
            output: VecDeque::new(),
            finished: false,
            refusal_delta: false,
            refusal: String::new(),
            open_tools: VecDeque::new(),
            argument_deltas: HashSet::new(),
        }
    }

    fn push(&mut self, event: &str, payload: Value) {
        self.output.push_back(encode_frame(event, payload));
    }

    fn close_tools(&mut self) {
        while let Some(call_id) = self.open_tools.pop_front() {
            self.push(
                "toolUseEvent",
                serde_json::json!({
                    "toolUseId": call_id,
                    "name": "",
                    "input": "",
                    "stop": true,
                }),
            );
        }
        self.argument_deltas.clear();
    }

    fn process(&mut self, value: Value) {
        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match event_type {
            "response.output_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    self.push(
                        "assistantResponseEvent",
                        serde_json::json!({"content": delta}),
                    );
                }
            }
            "response.reasoning_text.delta" | "response.reasoning.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    self.push("reasoningContentEvent", serde_json::json!({"text": delta}));
                }
            }
            "response.refusal.delta" => {
                self.refusal_delta = true;
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    self.refusal.push_str(delta);
                    self.push(
                        "assistantResponseEvent",
                        serde_json::json!({"content": delta}),
                    );
                }
            }
            "response.refusal.done" => {
                if let Some(refusal) = value.get("refusal").and_then(Value::as_str) {
                    if self.refusal.is_empty() {
                        self.refusal = refusal.to_string();
                    }
                    if !self.refusal_delta {
                        self.push(
                            "assistantResponseEvent",
                            serde_json::json!({"content": refusal}),
                        );
                    }
                }
            }
            "response.output_item.added" => {
                let item = value.get("item").cloned().unwrap_or(Value::Null);
                if item.get("type").and_then(Value::as_str) != Some("function_call") {
                    return;
                }
                let call_id = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if call_id.is_empty() {
                    return;
                }
                self.open_tools.push_back(call_id.clone());
                self.push(
                    "toolUseEvent",
                    serde_json::json!({
                        "toolUseId": call_id,
                        "name": item.get("name").and_then(Value::as_str).unwrap_or_default(),
                        "input": item.get("arguments").and_then(Value::as_str).unwrap_or_default(),
                        "stop": false,
                    }),
                );
            }
            "response.function_call_arguments.delta" => {
                let Some(call_id) = value
                    .get("call_id")
                    .or_else(|| value.get("item_id"))
                    .and_then(Value::as_str)
                else {
                    return;
                };
                self.argument_deltas.insert(call_id.to_string());
                self.push(
                    "toolUseEvent",
                    serde_json::json!({
                        "toolUseId": call_id,
                        "name": "",
                        "input": value.get("delta").and_then(Value::as_str).unwrap_or_default(),
                        "stop": false,
                    }),
                );
            }
            "response.function_call_arguments.done" => {
                if let Some(call_id) = value
                    .get("call_id")
                    .or_else(|| value.get("item_id"))
                    .and_then(Value::as_str)
                {
                    self.open_tools.retain(|open| open != call_id);
                    self.argument_deltas.remove(call_id);
                    self.push(
                        "toolUseEvent",
                        serde_json::json!({
                            "toolUseId": call_id,
                            "name": "",
                            "input": "",
                            "stop": true,
                        }),
                    );
                }
            }
            "response.output_item.done" => {
                let item = value.get("item").cloned().unwrap_or(Value::Null);
                match item.get("type").and_then(Value::as_str) {
                    Some("reasoning") => {
                        let Some(envelope) = item.get("encrypted_content").and_then(Value::as_str)
                        else {
                            return;
                        };
                        let Ok(envelope) = serde_json::from_str::<Value>(envelope) else {
                            return;
                        };
                        if let Some(content) = envelope.get("redactedContent") {
                            self.push(
                                "reasoningContentEvent",
                                serde_json::json!({"redactedContent": content}),
                            );
                        } else if let Some(reasoning) = envelope.get("reasoningText") {
                            self.push("reasoningContentEvent", serde_json::json!({
                                "text": reasoning.get("text").cloned().unwrap_or(Value::Null),
                                "signature": reasoning.get("signature").cloned().unwrap_or(Value::Null),
                            }));
                        }
                    }
                    Some("function_call") => {
                        let Some(call_id) = item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(Value::as_str)
                        else {
                            return;
                        };
                        if !self.open_tools.contains(&call_id.to_string()) {
                            return;
                        }
                        self.open_tools.retain(|open| open != call_id);
                        let had_deltas = self.argument_deltas.remove(call_id);
                        self.push("toolUseEvent", serde_json::json!({
                            "toolUseId": call_id,
                            "name": item.get("name").and_then(Value::as_str).unwrap_or_default(),
                            "input": if had_deltas { "" } else { item.get("arguments").and_then(Value::as_str).unwrap_or_default() },
                            "stop": true,
                        }));
                    }
                    _ => {}
                }
            }
            "response.completed" | "response.incomplete" => {
                self.close_tools();
                let response = value.get("response").cloned().unwrap_or(Value::Null);
                let incomplete_reason = response
                    .pointer("/incomplete_details/reason")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        (event_type == "response.incomplete")
                            .then(|| response.get("status").and_then(Value::as_str))
                            .flatten()
                    });
                let mut stop_reason = match incomplete_reason {
                    Some("max_output_tokens") => "MAX_TOKENS",
                    Some("content_filter") => "CONTENT_FILTERED",
                    Some("compaction_required_for_model_handoff") => {
                        "COMPACTION_REQUIRED_FOR_MODEL_HANDOFF"
                    }
                    _ => "END_TURN",
                };
                if !self.refusal.is_empty() {
                    stop_reason = "CONTENT_FILTERED";
                }
                let usage = response.get("usage").cloned().unwrap_or(Value::Null);
                let mut token_usage = Map::new();
                if let Some(output) = usage.get("output_tokens").and_then(Value::as_i64) {
                    token_usage.insert("outputTokens".into(), Value::from(output));
                }
                if let Some(input) = usage.get("input_tokens").and_then(Value::as_i64) {
                    let cached = usage
                        .pointer("/input_tokens_details/cached_tokens")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    token_usage.insert(
                        "uncachedInputTokens".into(),
                        Value::from((input - cached).max(0)),
                    );
                    token_usage.insert("cacheReadInputTokens".into(), Value::from(cached));
                }
                let mut metadata = serde_json::json!({"stopReason": stop_reason});
                if !self.refusal.is_empty() {
                    metadata["stopDetails"] = serde_json::json!({
                        "refusal": {"explanation": self.refusal.clone()}
                    });
                }
                if !token_usage.is_empty() {
                    metadata["tokenUsage"] = Value::Object(token_usage);
                }
                self.push("metadataEvent", metadata);
                if let Some(percentage) = usage
                    .get("kiro:context_usage_percentage")
                    .and_then(Value::as_f64)
                {
                    self.push(
                        "contextUsageEvent",
                        serde_json::json!({"contextUsagePercentage": percentage}),
                    );
                }
                if let Some(credits) = usage.get("kiro:credits") {
                    self.push("meteringEvent", serde_json::json!({
                        "usage": credits.get("value").cloned().unwrap_or(Value::from(0)),
                        "unit": credits.get("unit").cloned().unwrap_or(Value::String("credit".into())),
                        "unitPlural": credits.get("unit_plural").cloned().unwrap_or(Value::String("credits".into())),
                    }));
                }
            }
            "error" | "response.failed" => {
                let error = value.get("error").unwrap_or(&value);
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Upstream response failed");
                let code = error
                    .get("code")
                    .or_else(|| error.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("UpstreamError");
                self.output.push_back(encode_error(code, message));
            }
            _ => {}
        }
    }

    fn consume_line(&mut self, line: &[u8]) -> anyhow::Result<()> {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() || !line.starts_with(b"data:") {
            return Ok(());
        }
        let data = line[5..].strip_prefix(b" ").unwrap_or(&line[5..]);
        if data == b"[DONE]" || data.is_empty() {
            return Ok(());
        }
        let value = serde_json::from_slice(data).context("解析 Responses SSE 数据失败")?;
        self.process(value);
        Ok(())
    }

    fn next_chunk(&mut self) -> anyhow::Result<Option<Bytes>> {
        if let Some(output) = self.output.pop_front() {
            return Ok(Some(output));
        }
        while let Some(position) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let line = self.buffer.drain(..=position).collect::<Vec<_>>();
            self.consume_line(&line[..line.len() - 1])?;
            if let Some(output) = self.output.pop_front() {
                return Ok(Some(output));
            }
        }
        if self.finished && !self.buffer.is_empty() {
            let line = std::mem::take(&mut self.buffer);
            self.consume_line(&line)?;
            return Ok(self.output.pop_front());
        }
        Ok(None)
    }
}

pub fn response_to_event_stream(response: reqwest::Response) -> reqwest::Response {
    let status = response.status();
    let conversation_id = response
        .headers()
        .get("x-amzn-kiro-conversation-id")
        .cloned();
    let state = ResponseStreamState::new(response);
    let stream = futures::stream::try_unfold(state, |mut state| async move {
        loop {
            if let Some(chunk) = state
                .next_chunk()
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?
            {
                return Ok(Some((chunk, state)));
            }
            if state.finished {
                return Ok(None);
            }
            match state.stream.next().await {
                Some(Ok(chunk)) => state.buffer.extend_from_slice(&chunk),
                Some(Err(error)) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        error,
                    ));
                }
                None => state.finished = true,
            }
            if state.buffer.len() > 4 * 1024 * 1024 && !state.buffer.contains(&b'\n') {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Responses SSE line exceeds 4 MiB",
                ));
            }
        }
    });
    let body = reqwest::Body::wrap_stream(stream);
    let mut builder = http::Response::builder()
        .status(status)
        .header("content-type", "application/vnd.amazon.eventstream");
    if let Some(conversation_id) = conversation_id {
        builder = builder.header("x-amzn-kiro-conversation-id", conversation_id);
    }
    builder
        .body(body)
        .expect("构造 EventStream 响应失败")
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kiro::model::credentials::KiroCredentials;
    use crate::kiro::parser::frame::parse_frame;
    use crate::model::config::{ApiDomain, Config};

    #[test]
    fn feature_flag_accepts_nested_wire_value() {
        assert!(create_response_enabled(&serde_json::json!({
            "features": {CREATE_RESPONSE_FEATURE_KEY: "create_response"}
        })));
        assert!(create_response_enabled(&serde_json::json!({
            "features": {CREATE_RESPONSE_AUXILIARY_FEATURE_KEY: "create_response"}
        })));
        assert!(!create_response_enabled(&serde_json::json!({
            "features": {CREATE_RESPONSE_FEATURE_KEY: "generate_assistant_response"}
        })));
    }

    #[test]
    fn feature_configuration_matches_the_captured_post_contract() {
        assert_eq!(
            feature_configuration_url("runtime.us-east-1.kiro.dev"),
            "https://runtime.us-east-1.kiro.dev/"
        );
        assert_eq!(
            feature_configuration_body("1.7.54", Some("arn:profile")),
            r#"{"origin":"AI_EDITOR","version":"1.7.54","profileArn":"arn:profile"}"#
        );
    }

    #[test]
    fn request_conversion_preserves_history_tools_and_reasoning() {
        let body = serde_json::json!({
            "conversationState": {
                "conversationId": "conversation-1",
                "rootConversationId": "root-1",
                "agentTaskType": "vibe",
                "history": [
                    {"userInputMessage": {"content": "old question"}},
                    {"assistantResponseMessage": {"content": "old answer", "toolUses": [{"toolUseId": "call-1", "name": "read", "input": {"path": "a.rs"}}]}}
                ],
                "currentMessage": {"userInputMessage": {
                    "modelId": "claude-sonnet-5.5",
                    "content": "next",
                    "images": [{"format": "png", "source": {"bytes": "aGVsbG8="}}],
                    "documents": [{"name": "notes", "format": "md", "source": {"bytes": "aGVsbG8="}}],
                    "userInputMessageContext": {
                        "toolResults": [{"toolUseId": "call-1", "content": [{"text": "contents"}]}],
                        "tools": [{"toolSpecification": {"name": "read", "description": "Read", "inputSchema": {"json": {"type": "object"}}}}]
                    }
                }}
            },
            "additionalModelRequestFields": {"output_config": {"effort": "high"}}
        }).to_string();
        let credentials = KiroCredentials::default();
        let config = Config::default();
        let ctx = RequestContext {
            credentials: &credentials,
            token: "token",
            machine_id: "machine",
            config: &config,
            api_domain: ApiDomain::Kiro,
            body_len: 0,
            invocation_id: "invocation",
            attempt: 1,
            max_attempts: 3,
            has_conversation_history: true,
        };
        let converted = convert_request(&body, &ctx).unwrap();
        let value: Value = serde_json::from_str(&converted).unwrap();
        assert_eq!(value["model"], "claude-sonnet-5.5");
        assert_eq!(value["origin"], "AI_EDITOR");
        assert_eq!(value["stream"], true);
        assert_eq!(value["reasoning"]["effort"], "high");
        assert_eq!(value["metadata"]["kiro:root_conversation_id"], "root-1");
        assert_eq!(value["metadata"]["kiro:agent_mode"], "default-v2");
        assert_eq!(value["metadata"]["kiro:mode_identifier"], "default-v2");
        assert_eq!(value["metadata"]["kiro:agent_continuation_id"], "invocation");
        let mut without_root: Value = serde_json::from_str(&body).unwrap();
        without_root["conversationState"].as_object_mut().unwrap().remove("rootConversationId");
        let converted_without_root = convert_request(&without_root.to_string(), &ctx).unwrap();
        let without_root_value: Value = serde_json::from_str(&converted_without_root).unwrap();
        assert_eq!(without_root_value["metadata"]["kiro:root_conversation_id"], "conversation-1");
        assert_eq!(value["tools"][0]["parameters"]["type"], "object");
        let input = value["input"].as_array().unwrap();
        assert!(input.iter().any(|item| item["type"] == "function_call"));
        assert!(
            input
                .iter()
                .any(|item| item["type"] == "function_call_output")
        );
        assert!(input.iter().any(|item| {
            item["content"]
                .as_array()
                .is_some_and(|content| content.iter().any(|block| block["type"] == "input_image"))
        }));
        assert!(
            input.iter().any(
                |item| item["content"]
                    .as_array()
                    .is_some_and(|content| content
                        .iter()
                        .any(|block| block["type"] == "input_file"
                            && block["filename"] == "notes.md"
                            && block["file_data"] == "data:text/markdown;base64,aGVsbG8="))
            )
        );

        let request = decorate_request(
            reqwest::Client::new()
                .post("https://runtime.us-east-1.kiro.dev/v1/responses")
                .body(converted),
            &ctx,
        )
        .build()
        .unwrap();
        assert_eq!(request.headers()["x-amzn-codewhisperer-optout"], "false");
        assert_eq!(request.headers()["x-amzn-kiro-attempt"], "1;max=3");
        assert_eq!(request.headers()["x-amzn-kiro-fallback"], "0;max=0");
        assert_eq!(request.headers()["connection"], "close");
        assert_eq!(request.headers()["host"], "runtime.us-east-1.kiro.dev");
        assert!(!request.headers().contains_key("x-kiro-attempt"));
        let user_agent = request.headers()["user-agent"].to_str().unwrap();
        assert!(user_agent.starts_with("KiroIDE "));
        assert!(user_agent.contains(" KAS/0.66.172 acp-client/kiro-ide"));
    }

    #[test]
    fn responses_errors_keep_existing_retry_reasons() {
        let normalized = normalize_error_body(
            r#"{"error":{"message":"slow down","type":"too_many_requests","code":"rate_limit_exceeded"}}"#,
        );
        let value: Value = serde_json::from_str(&normalized).unwrap();
        assert_eq!(value["reason"], "USER_REQUEST_RATE_EXCEEDED");
        assert_eq!(value["message"], "slow down");
    }

    #[tokio::test]
    async fn split_sse_chunks_become_valid_event_stream_frames() {
        let events = [
            serde_json::json!({"type": "response.output_text.delta", "delta": "hello"}),
            serde_json::json!({"type": "response.reasoning_text.delta", "delta": "think"}),
            serde_json::json!({"type": "response.output_item.added", "item": {"type": "function_call", "call_id": "call-1", "name": "read", "arguments": ""}}),
            serde_json::json!({"type": "response.function_call_arguments.delta", "call_id": "call-1", "delta": "{\"path\":\"a\"}"}),
            serde_json::json!({"type": "response.function_call_arguments.done", "call_id": "call-1"}),
            serde_json::json!({"type": "response.completed", "response": {"usage": {"input_tokens": 10, "output_tokens": 2, "kiro:context_usage_percentage": 3.5, "kiro:credits": {"value": 0.1, "unit": "credit", "unit_plural": "credits"}}}}),
        ];
        let payload = events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<String>();
        let midpoint = payload.len() / 2;
        let chunks = [
            Bytes::from(payload.as_bytes()[..midpoint].to_vec()),
            Bytes::from(payload.as_bytes()[midpoint..].to_vec()),
        ];
        let source = http::Response::new(reqwest::Body::wrap_stream(futures::stream::iter(
            chunks.into_iter().map(Ok::<Bytes, std::io::Error>),
        )));
        let source: reqwest::Response = source.into();
        let converted = response_to_event_stream(source);
        let bytes = converted.bytes().await.unwrap();
        let mut remaining = bytes.as_ref();
        let mut event_types = Vec::new();
        let mut metadata = None;
        while !remaining.is_empty() {
            let (frame, consumed) = parse_frame(remaining).unwrap().unwrap();
            event_types.push(frame.event_type().unwrap_or_default().to_string());
            if frame.event_type() == Some("metadataEvent") {
                metadata = Some(frame.payload_as_json::<Value>().unwrap());
            }
            remaining = &remaining[consumed..];
        }
        assert!(event_types.contains(&"assistantResponseEvent".to_string()));
        assert!(event_types.contains(&"reasoningContentEvent".to_string()));
        assert_eq!(
            event_types
                .iter()
                .filter(|event| *event == "toolUseEvent")
                .count(),
            3
        );
        assert!(event_types.contains(&"contextUsageEvent".to_string()));
        assert!(event_types.contains(&"meteringEvent".to_string()));
        assert_eq!(metadata.unwrap()["stopReason"], "END_TURN");
    }

    #[tokio::test]
    async fn access_refusal_preserves_existing_alert_metadata() {
        let text = "Your access to this model is restricted.";
        let payload = format!(
            "data: {}\n\ndata: {}\n\n",
            serde_json::json!({"type": "response.refusal.done", "refusal": text}),
            serde_json::json!({"type": "response.completed", "response": {}})
        );
        let source =
            http::Response::new(reqwest::Body::wrap_stream(futures::stream::iter([Ok::<
                Bytes,
                std::io::Error,
            >(
                Bytes::from(payload),
            )])));
        let source: reqwest::Response = source.into();
        let bytes = response_to_event_stream(source).bytes().await.unwrap();
        let mut remaining = bytes.as_ref();
        let mut refusal = None;
        while !remaining.is_empty() {
            let (frame, consumed) = parse_frame(remaining).unwrap().unwrap();
            if frame.event_type() == Some("metadataEvent") {
                refusal = Some(frame.payload_as_json::<Value>().unwrap());
            }
            remaining = &remaining[consumed..];
        }
        let refusal = refusal.unwrap();
        assert_eq!(refusal["stopReason"], "CONTENT_FILTERED");
        assert_eq!(refusal["stopDetails"]["refusal"]["explanation"], text);
    }
}
