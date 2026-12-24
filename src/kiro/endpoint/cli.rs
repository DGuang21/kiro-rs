//! Kiro CLI 端点（Amazon Q for CLI）
//!
//! 对应 Kiro CLI / Amazon Q for CLI 使用的 AWS JSON 协议端点：
//! - URL: `https://{host}/`（根路径 + x-amz-target 头），`host` 由 `config.apiDomain` 决定
//! - Content-Type: `application/x-amz-json-1.0`
//! - User-Agent: aws-sdk-rust 格式
//! - 请求体 origin: `KIRO_CLI`
//!
//! 适用于使用 `ksk_` 前缀 API Key 的凭据。

use reqwest::RequestBuilder;

use super::{KiroEndpoint, RequestContext};
use crate::model::config::Config;

pub(crate) fn cli_user_agent(config: &Config, api: &str, api_version: &str) -> String {
    format!(
        "aws-sdk-rust/1.6.0 ua/2.1 api/{api}/{api_version} os/{} lang/rust/1.94.1 md/appVersion-{} app/AmazonQ-For-CLI",
        config.system_version, config.cli_version,
    )
}

pub(crate) fn cli_x_amz_user_agent(config: &Config, api: &str, api_version: &str) -> String {
    let client = (api == "kirocontrolplanebearer")
        .then_some(",C")
        .unwrap_or_default();
    format!(
        "aws-sdk-rust/1.6.0 ua/2.1 api/{api}/{api_version} os/{} lang/rust/1.94.1 m/F{client} app/AmazonQ-For-CLI",
        config.system_version,
    )
}

pub const CLI_ENDPOINT_NAME: &str = "cli";

pub struct CliEndpoint;

impl CliEndpoint {
    pub fn new() -> Self {
        Self
    }

    fn host(&self, ctx: &RequestContext<'_>) -> String {
        ctx.runtime_host()
    }

    fn user_agent(&self, ctx: &RequestContext<'_>) -> String {
        cli_user_agent(ctx.config, "codewhispererstreaming", "0.1.19636")
    }

    fn x_amz_user_agent(&self, ctx: &RequestContext<'_>) -> String {
        cli_x_amz_user_agent(ctx.config, "codewhispererstreaming", "0.1.19636")
    }
}

impl Default for CliEndpoint {
    fn default() -> Self {
        Self::new()
    }
}

impl KiroEndpoint for CliEndpoint {
    fn name(&self) -> &'static str {
        CLI_ENDPOINT_NAME
    }

    fn content_type(&self) -> &'static str {
        "application/x-amz-json-1.0"
    }

    fn api_url(&self, ctx: &RequestContext<'_>) -> String {
        format!("https://{}/", self.host(ctx))
    }

    fn mcp_url(&self, ctx: &RequestContext<'_>) -> String {
        format!("https://{}/", self.host(ctx))
    }

    fn decorate_api(&self, req: RequestBuilder, ctx: &RequestContext<'_>) -> RequestBuilder {
        let mut req = req
            .header(
                "x-amz-target",
                "AmazonCodeWhispererStreamingService.GenerateAssistantResponse",
            )
            .header("content-length", ctx.body_len)
            .header("user-agent", self.user_agent(ctx))
            .header("x-amz-user-agent", self.x_amz_user_agent(ctx))
            .header("x-amzn-codewhisperer-optout", "false");

        if let Some(token_type) = ctx.credentials.token_type_header() {
            req = req.header("tokentype", token_type);
        }
        req = req.header(
            "x-amzn-kiro-attempt",
            format!("{};max={}", ctx.attempt, ctx.max_attempts),
        );
        if ctx.has_conversation_history {
            req = req.header("x-amzn-kiro-fallback", "0;max=0");
        }
        req.header("Authorization", format!("Bearer {}", ctx.token))
            .header("amz-sdk-request", ctx.sdk_request_header())
            .header("amz-sdk-invocation-id", ctx.invocation_id)
            .header("accept", "*/*")
            .header("accept-encoding", "gzip")
            .header("host", self.host(ctx))
    }

    fn decorate_mcp(&self, req: RequestBuilder, ctx: &RequestContext<'_>) -> RequestBuilder {
        let mut req = req
            .header(
                "x-amz-target",
                "AmazonCodeWhispererStreamingService.InvokeMCP",
            )
            .header("content-length", ctx.body_len)
            .header("user-agent", self.user_agent(ctx))
            .header("x-amz-user-agent", self.x_amz_user_agent(ctx));

        if let Some(token_type) = ctx.credentials.token_type_header() {
            req = req.header("tokentype", token_type);
        }
        // 上游 MCP 同样强制要求 profileArn（缺失 → 400 profileArn is required），
        // 与对话请求一致：BuilderID 占位符账号也要带上占位符
        if let Some(arn) = ctx.credentials.streaming_profile_arn() {
            req = req.header("x-amzn-kiro-profile-arn", arn);
        }
        req.header(
            "x-amzn-kiro-attempt",
            format!("{};max={}", ctx.attempt, ctx.max_attempts),
        )
        .header("Authorization", format!("Bearer {}", ctx.token))
        .header("amz-sdk-request", ctx.sdk_request_header())
        .header("amz-sdk-invocation-id", ctx.invocation_id)
        .header("accept", "*/*")
        .header("accept-encoding", "gzip")
        .header("host", self.host(ctx))
    }

    fn transform_mcp_body(&self, body: &str, ctx: &RequestContext<'_>) -> String {
        let Some(arn) = ctx.credentials.streaming_profile_arn() else {
            return body.to_string();
        };
        let Ok(mut json) = serde_json::from_str::<serde_json::Value>(body) else {
            return body.to_string();
        };
        let Some(object) = json.as_object_mut() else {
            return body.to_string();
        };
        let mut ordered = serde_json::Map::new();
        ordered.insert("profileArn".to_string(), serde_json::Value::String(arn));
        for (key, value) in std::mem::take(object) {
            if key != "profileArn" {
                ordered.insert(key, value);
            }
        }
        *object = ordered;
        serde_json::to_string(&json).unwrap_or_else(|_| body.to_string())
    }

    fn transform_api_body(&self, body: &str, ctx: &RequestContext<'_>) -> String {
        // OAuth 凭据走 CLI 协议时上游要求 profileArn；API Key 凭据 streaming_profile_arn() 为 None，不注入
        set_origin_kiro_cli(&super::ide::inject_profile_arn(
            body,
            ctx.credentials.streaming_profile_arn().as_deref(),
        ))
    }
}

fn order_object(object: &mut serde_json::Map<String, serde_json::Value>, keys: &[&str]) {
    let mut remaining = std::mem::take(object);
    for key in keys {
        if let Some(value) = remaining.remove(*key) {
            object.insert((*key).to_string(), value);
        }
    }
    object.extend(remaining);
}

fn order_context(context: &mut serde_json::Map<String, serde_json::Value>) {
    if let Some(results) = context
        .get_mut("toolResults")
        .and_then(|value| value.as_array_mut())
    {
        for result in results.iter_mut().filter_map(|value| value.as_object_mut()) {
            order_object(result, &["toolUseId", "content", "status"]);
        }
    }
    if let Some(tools) = context
        .get_mut("tools")
        .and_then(|value| value.as_array_mut())
    {
        for tool in tools.iter_mut() {
            if let Some(specification) = tool
                .get_mut("toolSpecification")
                .and_then(|value| value.as_object_mut())
            {
                order_object(specification, &["inputSchema", "name", "description"]);
            }
        }
    }
    order_object(context, &["envState", "toolResults", "tools"]);
}

fn order_v2_json(json: &mut serde_json::Value) {
    let Some(root) = json.as_object_mut() else {
        return;
    };
    if let Some(state) = root
        .get_mut("conversationState")
        .and_then(|value| value.as_object_mut())
    {
        if let Some(user) = state
            .get_mut("currentMessage")
            .and_then(|value| value.get_mut("userInputMessage"))
            .and_then(|value| value.as_object_mut())
        {
            if let Some(context) = user
                .get_mut("userInputMessageContext")
                .and_then(|value| value.as_object_mut())
            {
                order_context(context);
            }
            order_object(
                user,
                &[
                    "content",
                    "userInputMessageContext",
                    "origin",
                    "images",
                    "modelId",
                ],
            );
        }
        if let Some(history) = state
            .get_mut("history")
            .and_then(|value| value.as_array_mut())
        {
            for message in history {
                if let Some(user) = message
                    .get_mut("userInputMessage")
                    .and_then(|value| value.as_object_mut())
                {
                    if let Some(context) = user
                        .get_mut("userInputMessageContext")
                        .and_then(|value| value.as_object_mut())
                    {
                        order_context(context);
                    }
                    order_object(
                        user,
                        &["content", "userInputMessageContext", "origin", "images"],
                    );
                }
                if let Some(assistant) = message
                    .get_mut("assistantResponseMessage")
                    .and_then(|value| value.as_object_mut())
                {
                    order_object(
                        assistant,
                        &["messageId", "content", "toolUses", "reasoningContent"],
                    );
                }
            }
        }
        order_object(
            state,
            &[
                "conversationId",
                "rootConversationId",
                "history",
                "currentMessage",
                "chatTriggerType",
                "agentTaskType",
            ],
        );
    }
    order_object(
        root,
        &[
            "conversationState",
            "profileArn",
            "additionalModelRequestFields",
        ],
    );
}

/// 将请求体转换为 KIRO_CLI 格式：
/// 1. 所有 "AI_EDITOR" origin 替换为 "KIRO_CLI"
/// 2. 移除 conversationState.agentContinuationId（Kiro CLI 不发送此字段）
/// 3. 移除 history 中用户消息的 modelId（Kiro CLI V2 不在历史消息里发送此字段）
/// 4. 按官方 V2 的 Smithy 序列化顺序排列已知字段
fn set_origin_kiro_cli(body: &str) -> String {
    let body = body.replace("\"origin\":\"AI_EDITOR\"", "\"origin\":\"KIRO_CLI\"");

    let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&body) else {
        return body;
    };

    if let Some(state) = json
        .get_mut("conversationState")
        .and_then(|v| v.as_object_mut())
    {
        state.remove("agentContinuationId");

        if let Some(history) = state.get_mut("history").and_then(|v| v.as_array_mut()) {
            for msg in history.iter_mut() {
                if let Some(user_input) = msg
                    .get_mut("userInputMessage")
                    .and_then(|v| v.as_object_mut())
                {
                    user_input.remove("modelId");
                }
            }
        }
    }

    order_v2_json(&mut json);
    serde_json::to_string(&json).unwrap_or(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cli_headers_match_official_v2() {
        let credentials = crate::kiro::model::credentials::KiroCredentials {
            kiro_api_key: Some("ksk_test".into()),
            ..Default::default()
        };
        let mut config = crate::model::config::Config::default();
        config.system_version = "macos".into();
        let ctx = RequestContext {
            credentials: &credentials,
            token: "ksk_test",
            machine_id: "machine",
            config: &config,
            api_domain: config.api_domain,
            body_len: 0,
            invocation_id: "invocation",
            attempt: 2,
            max_attempts: 3,
            has_conversation_history: false,
        };
        let request = CliEndpoint::new()
            .decorate_api(
                reqwest::Client::new().post("https://runtime.us-east-1.kiro.dev/"),
                &ctx,
            )
            .build()
            .unwrap();
        assert_eq!(
            request.headers()["user-agent"],
            "aws-sdk-rust/1.6.0 ua/2.1 api/codewhispererstreaming/0.1.19636 os/macos lang/rust/1.94.1 md/appVersion-3.13.0 app/AmazonQ-For-CLI"
        );
        assert_eq!(request.headers()["amz-sdk-invocation-id"], "invocation");
        let request_metadata = request.headers()["amz-sdk-request"].to_str().unwrap();
        assert!(request_metadata.starts_with("ttl="));
        assert!(request_metadata.ends_with("; attempt=2; max=3"));
        assert_eq!(request.headers()["x-amzn-kiro-attempt"], "2;max=3");
        assert!(!request.headers().contains_key("x-amzn-kiro-fallback"));
    }

    #[tokio::test]
    async fn test_cli_wire_header_order_matches_official_v2() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            while !raw.windows(4).any(|window| window == b"\r\n\r\n") {
                let count = socket.read(&mut chunk).await.unwrap();
                assert!(count > 0);
                raw.extend_from_slice(&chunk[..count]);
            }
            socket
                .write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            String::from_utf8(raw).unwrap()
        });

        let credentials = crate::kiro::model::credentials::KiroCredentials {
            kiro_api_key: Some("ksk_test".into()),
            ..Default::default()
        };
        let mut config = crate::model::config::Config::default();
        config.system_version = "macos".into();
        let ctx = RequestContext {
            credentials: &credentials,
            token: "ksk_test",
            machine_id: "machine",
            config: &config,
            api_domain: config.api_domain,
            body_len: 2,
            invocation_id: "invocation",
            attempt: 1,
            max_attempts: 3,
            has_conversation_history: true,
        };
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let request = CliEndpoint::new()
            .decorate_api(
                client
                    .post(format!("http://{address}/"))
                    .header("content-type", "application/x-amz-json-1.0")
                    .body("{}"),
                &ctx,
            )
            .build()
            .unwrap();
        client.execute(request).await.unwrap();
        let raw = server.await.unwrap();
        let names: Vec<String> = raw
            .split("\r\n")
            .skip(1)
            .take_while(|line| !line.is_empty())
            .filter_map(|line| {
                line.split_once(':')
                    .map(|(name, _)| name.to_ascii_lowercase())
            })
            .collect();
        assert_eq!(
            names,
            [
                "content-type",
                "x-amz-target",
                "content-length",
                "user-agent",
                "x-amz-user-agent",
                "x-amzn-codewhisperer-optout",
                "tokentype",
                "x-amzn-kiro-attempt",
                "x-amzn-kiro-fallback",
                "authorization",
                "amz-sdk-request",
                "amz-sdk-invocation-id",
                "accept",
                "accept-encoding",
                "host",
            ]
        );
        assert!(raw.contains("content-length: 2\r\n"));
        assert!(raw.contains("x-amzn-kiro-fallback: 0;max=0\r\n"));
    }

    #[test]
    fn test_set_origin_kiro_cli_current_message() {
        let body = r#"{"conversationState":{"currentMessage":{"userInputMessage":{"content":"hi","origin":"AI_EDITOR"}}}}"#;
        let result = set_origin_kiro_cli(body);
        assert!(result.contains("\"origin\":\"KIRO_CLI\""));
        assert!(!result.contains("\"origin\":\"AI_EDITOR\""));
    }

    #[test]
    fn test_set_origin_kiro_cli_history() {
        let body = r#"{"conversationState":{"history":[{"userInputMessage":{"content":"hi","origin":"AI_EDITOR"}},{"userInputMessage":{"content":"hello","origin":"AI_EDITOR"}}],"currentMessage":{"userInputMessage":{"origin":"AI_EDITOR"}}}}"#;
        let result = set_origin_kiro_cli(body);
        assert!(!result.contains("\"origin\":\"AI_EDITOR\""));
        assert_eq!(result.matches("\"origin\":\"KIRO_CLI\"").count(), 3);
    }

    #[test]
    fn test_cli_synthetic_ack_does_not_get_message_id() {
        let body = r#"{"conversationState":{"conversationId":"c1","history":[{"assistantResponseMessage":{"content":"Understood. I will follow the client system prompt above."}},{"assistantResponseMessage":{"messageId":"existing-id","content":"real answer"}}],"currentMessage":{"userInputMessage":{"content":"next","origin":"AI_EDITOR"}}}}"#;
        let result = set_origin_kiro_cli(body);
        let value: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert!(
            value["conversationState"]["history"][0]["assistantResponseMessage"]
                .get("messageId")
                .is_none()
        );
        assert_eq!(
            value["conversationState"]["history"][1]["assistantResponseMessage"]["messageId"],
            "existing-id"
        );
    }

    #[test]
    fn test_cli_v2_field_order() {
        let body = r#"{"conversationState":{"agentTaskType":"vibe","currentMessage":{"userInputMessage":{"modelId":"m","origin":"AI_EDITOR","content":"hi"}},"chatTriggerType":"MANUAL","conversationId":"c1"}}"#;
        assert_eq!(
            set_origin_kiro_cli(body),
            r#"{"conversationState":{"conversationId":"c1","currentMessage":{"userInputMessage":{"content":"hi","origin":"KIRO_CLI","modelId":"m"}},"chatTriggerType":"MANUAL","agentTaskType":"vibe"}}"#
        );
    }

    #[test]
    fn test_set_origin_kiro_cli_no_origin() {
        let body = r#"{"conversationState":{}}"#;
        assert_eq!(set_origin_kiro_cli(body), r#"{"conversationState":{}}"#);
    }

    #[test]
    fn test_cli_v2_uses_captured_field_order() {
        let body = r#"{"conversationState":{"history":[],"rootConversationId":"root","agentTaskType":"vibe","chatTriggerType":"MANUAL","currentMessage":{"userInputMessage":{"content":"hi"}},"conversationId":"c1"},"additionalModelRequestFields":{"output_config":{"effort":"high"}},"profileArn":"arn:test"}"#;
        assert_eq!(
            set_origin_kiro_cli(body),
            r#"{"conversationState":{"conversationId":"c1","rootConversationId":"root","history":[],"currentMessage":{"userInputMessage":{"content":"hi"}},"chatTriggerType":"MANUAL","agentTaskType":"vibe"},"profileArn":"arn:test","additionalModelRequestFields":{"output_config":{"effort":"high"}}}"#
        );
    }
}
