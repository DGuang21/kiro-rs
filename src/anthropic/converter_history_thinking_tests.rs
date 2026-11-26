use super::*;
use serde_json::{Value, json};

fn tool_history() -> Value {
    json!({
        "model": "claude-opus-5.5", "max_tokens": 1024,
        "thinking": {"type":"adaptive"}, "output_config":{"effort":"high"},
        "tools":[{"name":"run_code", "description":"Run code", "input_schema":{"type":"object", "properties":{"code":{"type":"string"}}}}],
        "messages":[
            {"role":"user", "content":"earlier task"},
            {"role":"assistant", "content":[
                {"type":"thinking", "thinking":"HISTORY_PLAN_158_OLD", "signature":"HISTORY_SIGNATURE_158"},
                {"type":"text", "text":"earlier answer"}
            ]},
            {"role":"user", "content":"current task"},
            {"role":"assistant", "content":[
                {"type":"thinking", "thinking":"HISTORY_PLAN_158_CURRENT", "signature":"HISTORY_SIGNATURE_158"},
                {"type":"text", "text":"running code"},
                {"type":"redacted_thinking", "data":"HISTORY_REDACTED_158"},
                {"type":"tool_use", "id":"toolu_158", "name":"run_code", "input":{"code":"print(42)"}}
            ]},
            {"role":"user", "content":[{"type":"tool_result", "tool_use_id":"toolu_158", "content":"result 42"}]}
        ]
    })
}

#[test]
fn issue158_all_models_and_tool_modes_preserve_conversation_without_thinking_replay() {
    for model in [
        "claude-opus-5.5",
        "claude-opus-4.6",
        "claude-sonnet-4.5",
        "gpt-5.6-sol",
    ] {
        for mode in [
            ToolCompatibilityMode::Raw,
            ToolCompatibilityMode::ClaudeCode,
        ] {
            for purpose in [
                ConversionPurpose::Generate,
                ConversionPurpose::Compact,
                ConversionPurpose::CompactFallback,
            ] {
                let mut payload = tool_history();
                payload["model"] = json!(model);
                let request: MessagesRequest = serde_json::from_value(payload).unwrap();
                let converted = convert_request_with_purpose(&request, mode, purpose).unwrap();
                let wire = serde_json::to_value(&converted.conversation_state).unwrap();
                let serialized = wire.to_string();
                for forbidden in [
                    "HISTORY_PLAN_158",
                    "HISTORY_SIGNATURE_158",
                    "HISTORY_REDACTED_158",
                    "<thinking>",
                ] {
                    assert!(
                        !serialized.contains(forbidden),
                        "{model}/{mode:?}/{purpose:?}: {wire}"
                    );
                }
                for retained in [
                    "earlier task",
                    "earlier answer",
                    "current task",
                    "running code",
                    "print(42)",
                    "result 42",
                ] {
                    assert!(serialized.contains(retained), "lost {retained}: {wire}");
                }
                let last = wire["history"].as_array().unwrap().last().unwrap();
                assert_eq!(
                    last["assistantResponseMessage"]["toolUses"][0]["toolUseId"],
                    "toolu_158"
                );
                assert_eq!(
                    last["assistantResponseMessage"]["toolUses"][0]["input"],
                    json!({"code":"print(42)"})
                );
                let current =
                    &wire["currentMessage"]["userInputMessage"]["userInputMessageContext"];
                assert_eq!(current["toolResults"][0]["toolUseId"], "toolu_158");
                assert_eq!(
                    serialized.contains("<thinking_mode>adaptive</thinking_mode>"),
                    !model_supports_native_reasoning(model)
                );
                if model_supports_native_reasoning(model) {
                    let fields =
                        serde_json::to_value(converted.additional_model_request_fields.unwrap())
                            .unwrap();
                    assert_eq!(
                        fields[if model.starts_with("gpt-") {
                            "reasoning"
                        } else {
                            "output_config"
                        }]["effort"],
                        "high"
                    );
                } else {
                    assert!(converted.additional_model_request_fields.is_none());
                }
                assert!(
                    request.messages[1]
                        .content
                        .to_string()
                        .contains("HISTORY_PLAN_158_OLD")
                );
            }
        }
    }
}

#[test]
fn issue158_thinking_only_and_consecutive_assistants_keep_nonempty_history() {
    let request: MessagesRequest = serde_json::from_value(json!({
        "model":"claude-opus-5.5", "max_tokens":64,
        "messages":[
            {"role":"user", "content":"task"},
            {"role":"assistant", "content":[{"type":"thinking", "thinking":"HISTORY_PLAN_158_ONLY"}]},
            {"role":"assistant", "content":[{"type":"redacted_thinking", "data":"HISTORY_REDACTED_158_ONLY"}]},
            {"role":"user", "content":"continue"}
        ]
    })).unwrap();
    let converted = convert_request_with_mode(&request, ToolCompatibilityMode::Raw).unwrap();
    let wire = serde_json::to_value(converted.conversation_state).unwrap();
    assert_eq!(
        wire["history"][1]["assistantResponseMessage"]["content"],
        " "
    );
    assert!(!wire.to_string().contains("HISTORY_"));
    assert_eq!(
        wire["currentMessage"]["userInputMessage"]["content"],
        "continue"
    );
}

#[test]
fn issue158_ordinary_text_and_tool_arguments_with_literal_tags_are_preserved() {
    let literal = "Example: <thinking>literal markup</thinking>";
    let mut payload = tool_history();
    payload["messages"][1]["content"][1]["text"] = json!(literal);
    payload["messages"][3]["content"][3]["input"]["code"] = json!(literal);
    let request: MessagesRequest = serde_json::from_value(payload).unwrap();
    let converted = convert_request_with_mode(&request, ToolCompatibilityMode::Raw).unwrap();
    let wire = serde_json::to_value(converted.conversation_state).unwrap();
    let assistants: Vec<_> = wire["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m.get("assistantResponseMessage"))
        .collect();
    assert!(assistants.iter().any(|assistant| assistant["content"] == literal));
    assert_eq!(
        assistants.last().unwrap()["toolUses"][0]["input"]["code"],
        literal
    );
    assert!(!wire.to_string().contains("HISTORY_PLAN_158"));
}
