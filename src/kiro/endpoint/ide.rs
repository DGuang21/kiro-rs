//! Kiro IDE 端点
//!
//! 对应 Kiro IDE 客户端目前使用的 AWS CodeWhisperer 端点：
//! - API: `https://{host}/generateAssistantResponse`
//! - MCP: `https://{host}/mcp`
//!
//! `host` 由 `config.apiDomain` 决定：`q.{api_region}.amazonaws.com`（默认）或
//! `runtime.{api_region}.kiro.dev`。
//!
//! 请求头使用 aws-sdk-js User-Agent 标识。请求体会在根对象上注入 `profileArn`。

use reqwest::RequestBuilder;

use super::{KiroEndpoint, RequestContext};
use crate::kiro::kiro_version;

/// Kiro IDE 端点名称
pub const IDE_ENDPOINT_NAME: &str = "ide";

/// Kiro IDE 端点
pub struct IdeEndpoint;

impl IdeEndpoint {
    pub fn new() -> Self {
        Self
    }

    fn host(&self, ctx: &RequestContext<'_>) -> String {
        ctx.runtime_host()
    }

    fn x_amz_user_agent(&self, ctx: &RequestContext<'_>) -> String {
        format!(
            "aws-sdk-js/1.0.39 KiroIDE-{}-{}",
            kiro_version::effective(&ctx.config.kiro_version),
            ctx.machine_id
        )
    }

    fn user_agent(&self, ctx: &RequestContext<'_>, metrics: &str) -> String {
        format!(
            "aws-sdk-js/1.0.39 ua/2.1 os/{} lang/js md/nodejs#{} api/codewhispererstreaming#1.0.39 m/{metrics} KiroIDE-{}-{}",
            crate::kiro::token_manager::ide_os_version(ctx.config),
            ctx.config.node_version,
            kiro_version::effective(&ctx.config.kiro_version),
            ctx.machine_id
        )
    }
}

impl Default for IdeEndpoint {
    fn default() -> Self {
        Self::new()
    }
}

impl KiroEndpoint for IdeEndpoint {
    fn name(&self) -> &'static str {
        IDE_ENDPOINT_NAME
    }

    fn api_url(&self, ctx: &RequestContext<'_>) -> String {
        format!("https://{}/generateAssistantResponse", self.host(ctx))
    }

    fn mcp_url(&self, ctx: &RequestContext<'_>) -> String {
        format!("https://{}/mcp", self.host(ctx))
    }

    fn decorate_api(&self, req: RequestBuilder, ctx: &RequestContext<'_>) -> RequestBuilder {
        let mut req = req
            .header("x-amzn-codewhisperer-optout", "true")
            .header("x-amzn-kiro-agent-mode", "vibe")
            .header("x-amz-user-agent", self.x_amz_user_agent(ctx))
            .header("user-agent", self.user_agent(ctx, "E"))
            .header("host", self.host(ctx))
            .header("amz-sdk-invocation-id", ctx.invocation_id)
            .header("amz-sdk-request", ctx.sdk_request_header())
            .header("Authorization", format!("Bearer {}", ctx.token));

        if let Some(token_type) = ctx.credentials.ide_token_type_header() {
            req = req.header("tokentype", token_type);
        }
        req
    }

    fn decorate_mcp(&self, req: RequestBuilder, ctx: &RequestContext<'_>) -> RequestBuilder {
        let mut req = req.header("content-length", ctx.body_len);
        if let Some(token_type) = ctx.credentials.ide_token_type_header() {
            req = req.header("tokentype", token_type);
        }
        req.header("x-amz-user-agent", self.x_amz_user_agent(ctx))
            .header("user-agent", self.user_agent(ctx, "N"))
            .header("host", self.host(ctx))
            .header("amz-sdk-invocation-id", ctx.invocation_id)
            .header("amz-sdk-request", ctx.sdk_request_header())
            .header("Authorization", format!("Bearer {}", ctx.token))
            .header("connection", "close")
    }

    fn transform_api_body(&self, body: &str, ctx: &RequestContext<'_>) -> String {
        inject_profile_arn(body, ctx.credentials.streaming_profile_arn().as_deref())
    }
}

pub(crate) fn add_mcp_profile(
    request: RequestBuilder,
    ctx: &RequestContext<'_>,
) -> RequestBuilder {
    match ctx.credentials.streaming_profile_arn() {
        Some(arn) => request.header("x-amzn-kiro-profile-arn", arn),
        None => request,
    }
}

/// 将 profile_arn 注入到请求体 JSON 根对象
pub(super) fn inject_profile_arn(request_body: &str, profile_arn: Option<&str>) -> String {
    let Some(arn) = profile_arn else {
        return request_body.to_string();
    };
    // Fast path for serialized KiroRequest without an existing profileArn:
    // avoids deserializing & re-serializing multi-megabyte conversation JSON.
    let trimmed = request_body.trim();
    if trimmed.starts_with("{\"conversationState\":")
        && trimmed.ends_with('}')
        && !trimmed.contains("\"profileArn\":")
    {
        if let Ok(arn_json) = serde_json::to_string(arn) {
            let mut out = String::with_capacity(trimmed.len() + arn_json.len() + 14);
            out.push_str(&trimmed[..trimmed.len() - 1]);
            out.push_str(",\"profileArn\":");
            out.push_str(&arn_json);
            out.push('}');
            return out;
        }
    }
    if let Ok(mut json) = serde_json::from_str::<serde_json::Value>(request_body) {
        json["profileArn"] = serde_json::Value::String(arn.to_string());
        if let Ok(body) = serde_json::to_string(&json) {
            return body;
        }
    }
    request_body.to_string()
}

#[cfg(test)]
mod tests {
    use super::inject_profile_arn;
    use serde_json::Value;

    #[test]
    fn test_inject_profile_arn_with_some() {
        let body = r#"{"conversationState":{"conversationId":"c1"}}"#;
        let arn = Some("arn:aws:codewhisperer:us-east-1:123:profile/ABC".to_string());
        let result = inject_profile_arn(body, arn.as_deref());
        let json: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(
            json["profileArn"],
            "arn:aws:codewhisperer:us-east-1:123:profile/ABC"
        );
        assert_eq!(json["conversationState"]["conversationId"], "c1");
    }

    #[test]
    fn test_inject_profile_arn_with_none() {
        let body = r#"{"conversationState":{"conversationId":"c1"}}"#;
        let result = inject_profile_arn(body, None);
        let json: Value = serde_json::from_str(&result).unwrap();
        assert!(json.get("profileArn").is_none());
        assert_eq!(json["conversationState"]["conversationId"], "c1");
    }

    #[test]
    fn test_inject_profile_arn_overwrites_existing() {
        let body = r#"{"conversationState":{},"profileArn":"old-arn"}"#;
        let arn = Some("new-arn".to_string());
        let result = inject_profile_arn(body, arn.as_deref());
        let json: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(json["profileArn"], "new-arn");
    }

    #[test]
    fn test_inject_profile_arn_invalid_json() {
        let body = "not-valid-json";
        let arn = Some("arn:test".to_string());
        let result = inject_profile_arn(body, arn.as_deref());
        assert_eq!(result, "not-valid-json");
    }
}
