//! 可用模型查询数据模型
//!
//! 包含 ListAvailableModels API 的响应类型定义。
//!
//! 上游接口：`POST https://management.{region}.kiro.dev/?origin=KIRO_CLI`，
//! target 为 `KiroControlPlaneBearerService.ListAvailableModels`。
//! 返回该凭据（按订阅等级）当前真实可用的模型列表。

use serde::Deserialize;

/// ListAvailableModels API 响应
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListAvailableModelsResponse {
    /// 可用模型列表
    #[serde(default, deserialize_with = "super::null_vec")]
    pub models: Vec<UpstreamModel>,

    /// 下一页 token
    #[serde(default)]
    pub next_token: Option<String>,

    /// 上游默认模型
    #[serde(default)]
    pub default_model: Option<UpstreamModel>,
}

/// 单个上游模型
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamModel {
    /// 模型 ID（如 "claude-sonnet-4.5"）
    pub model_id: String,

    /// 模型展示名（可能不存在）
    #[serde(default)]
    pub model_name: Option<String>,

    /// 模型描述（可能不存在）
    #[serde(default)]
    pub description: Option<String>,

    /// Token 限额信息（可能不存在）
    #[serde(default)]
    pub token_limits: Option<TokenLimits>,

    /// 当前账号和模型支持的附加请求字段 Schema。
    #[serde(default)]
    pub additional_model_request_fields_schema: Option<serde_json::Value>,
}

/// 模型 Token 限额
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenLimits {
    /// 最大输入 Token 数
    #[serde(default)]
    pub max_input_tokens: Option<i64>,

    /// 最大输出 Token 数。部分上游响应不提供该字段。
    #[serde(default)]
    pub max_output_tokens: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_deserialize_full_response() {
        let json = r#"{
            "models": [
                {
                    "modelId": "claude-sonnet-4.5",
                    "modelName": "Claude Sonnet 4.5",
                    "description": "balanced model",
                    "tokenLimits": {
                        "maxInputTokens": 200000,
                        "maxOutputTokens": 64000
                    },
                    "additionalModelRequestFieldsSchema": {
                        "properties": {
                            "output_config": {
                                "properties": {
                                    "effort": {"enum": ["low", "high"], "default": "high"}
                                }
                            }
                        }
                    }
                },
                {
                    "modelId": "claude-opus-4.6"
                }
            ],
            "nextToken": "page-2",
            "defaultModel": {
                "modelId": "claude-sonnet-4.5",
                "modelName": "Claude Sonnet 4.5"
            }
        }"#;
        let resp: ListAvailableModelsResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.models.len(), 2);
        assert_eq!(resp.next_token.as_deref(), Some("page-2"));
        assert_eq!(resp.default_model.as_ref().unwrap().model_id, "claude-sonnet-4.5");

        let first = &resp.models[0];
        assert_eq!(first.model_id, "claude-sonnet-4.5");
        assert_eq!(first.model_name.as_deref(), Some("Claude Sonnet 4.5"));
        assert_eq!(
            first.token_limits.as_ref().unwrap().max_input_tokens,
            Some(200000)
        );
        assert_eq!(
            first.token_limits.as_ref().unwrap().max_output_tokens,
            Some(64000)
        );
        assert_eq!(
            first.additional_model_request_fields_schema.as_ref().unwrap().pointer("/properties/output_config/properties/effort/default").and_then(|value| value.as_str()),
            Some("high")
        );

        // 仅 modelId 的最小对象：其余字段缺省为 None
        let second = &resp.models[1];
        assert_eq!(second.model_id, "claude-opus-4.6");
        assert!(second.model_name.is_none());
        assert!(second.token_limits.is_none());
    }

    #[test]
    fn test_deserialize_empty_models() {
        let resp: ListAvailableModelsResponse =
            serde_json::from_str(r#"{"models":[]}"#).unwrap();
        assert!(resp.models.is_empty());
    }

    #[test]
    fn test_deserialize_missing_models_field() {
        // 缺少 models 字段时回退为空数组
        let resp: ListAvailableModelsResponse = serde_json::from_str(r#"{}"#).unwrap();
        assert!(resp.models.is_empty());
    }
}
