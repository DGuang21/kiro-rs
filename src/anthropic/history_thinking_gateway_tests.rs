use super::*;

#[tokio::test]
async fn issue158_gateway_drops_history_thinking_but_keeps_native_reasoning_and_output() {
    for enabled in [false, true] {
        for mode in [
            ToolCompatibilityMode::Raw,
            ToolCompatibilityMode::ClaudeCode,
        ] {
            for endpoint in ["messages", "cc"] {
                for streaming in [false, true] {
                    let mut config = Config::default();
                    config.tool_compatibility_mode = mode;
                    config.native_reasoning_history_enabled = enabled;
                    let mut f = fixture_with_config(
                        Mode::ReplyWithReasoning(&["The tool returned 42."]),
                        config,
                    )
                    .await;
                    f.state.extract_thinking = true;
                    let payload = json!({
                        "model":"claude-opus-5.5", "max_tokens":1024, "stream":streaming,
                        "thinking":{"type":"adaptive"}, "output_config":{"effort":"high"},
                        "tools":[{"name":"run_code","description":"Run code","input_schema":{"type":"object","properties":{"code":{"type":"string"}}}}],
                        "messages":[
                            {"role":"user","content":"first task"},
                            {"role":"assistant","content":[
                                {"type":"thinking","thinking":"HISTORY_158_OLD","signature":"HISTORY_158_SIGNATURE"},
                                {"type":"text","text":"first answer"}
                            ]},
                            {"role":"user","content":"run the next task"},
                            {"role":"assistant","content":[
                                {"type":"thinking","thinking":"HISTORY_158_CURRENT","signature":"HISTORY_158_SIGNATURE"},
                                {"type":"tool_use","id":"toolu_158","name":"run_code","input":{"code":"print(42)"}}
                            ]},
                            {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_158","content":"42"}]}
                        ]
                    });
                    let request = Json(serde_json::from_value(payload).unwrap());
                    let response = if endpoint == "cc" {
                        post_messages_cc(
                            axum::extract::State(f.state.clone()),
                            Extension(key()),
                            request,
                        )
                        .await
                    } else {
                        post_messages(
                            axum::extract::State(f.state.clone()),
                            Extension(key()),
                            request,
                        )
                        .await
                    };
                    assert_eq!(response.status(), StatusCode::OK);
                    let response_body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
                    let response_body = String::from_utf8(response_body.to_vec()).unwrap();
                    assert!(
                        response_body.contains("Let me think about the goal."),
                        "new reasoning must reach the client: {response_body}"
                    );
                    assert!(
                        response_body.contains("The tool returned 42."),
                        "{response_body}"
                    );
                    assert!(!response_body.contains("HISTORY_158_"));
                    if streaming {
                        assert!(response_body.contains("thinking_delta"));
                        assert!(response_body.contains("message_stop"));
                    } else {
                        let response: serde_json::Value =
                            serde_json::from_str(&response_body).unwrap();
                        assert!(
                            response["content"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .any(|b| b["type"] == "thinking")
                        );
                    }
                    let bodies = f.bodies.lock();
                    assert_eq!(bodies.len(), 1);
                    let wire = &bodies[0];
                    assert_eq!(wire.to_string().contains("HISTORY_158_"), enabled, "{wire}");
                    for entry in wire["conversationState"]["history"].as_array().unwrap() {
                        if let Some(assistant) = entry.get("assistantResponseMessage") {
                            assert!(
                                !assistant["content"]
                                    .as_str()
                                    .unwrap()
                                    .contains("HISTORY_158_")
                            );
                        }
                    }
                    assert!(!wire.to_string().contains("<thinking>"), "{wire}");
                    assert_eq!(
                        wire["additionalModelRequestFields"]["output_config"]["effort"],
                        "high"
                    );
                    let history = wire["conversationState"]["history"].as_array().unwrap();
                    assert!(
                        history
                            .iter()
                            .any(|m| m["assistantResponseMessage"]["content"] == "first answer")
                    );
                    assert_eq!(
                        history.last().unwrap()["assistantResponseMessage"]["toolUses"][0]["input"],
                        json!({"code":"print(42)"})
                    );
                    assert_eq!(
                        wire["conversationState"]["currentMessage"]["userInputMessage"]["userInputMessageContext"]
                            ["toolResults"][0]["toolUseId"],
                        "toolu_158"
                    );
                    f.task.abort();
                }
            }
        }
    }
}

#[tokio::test]
async fn native_history_request_snapshot_is_stable_across_runtime_updates() {
    let path = std::env::temp_dir().join(format!(
        "kiro-native-history-snapshot-{}.json",
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&path, "{}").unwrap();
    let config = Config::load(&path).unwrap();
    let f = fixture_with_config(Mode::Normal(Duration::ZERO), config).await;
    let captured = f.state.clone().snapshot_tool_compatibility_mode();
    let manager = f.state.kiro_provider.as_ref().unwrap().token_manager();
    manager.set_native_reasoning_history_enabled(true).unwrap();
    assert!(!captured.native_reasoning_history_enabled);
    assert!(
        f.state
            .clone()
            .snapshot_tool_compatibility_mode()
            .native_reasoning_history_enabled
    );
    manager.set_native_reasoning_history_enabled(false).unwrap();
    assert!(
        !f.state
            .clone()
            .snapshot_tool_compatibility_mode()
            .native_reasoning_history_enabled
    );
    f.task.abort();
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn refusal_fallback_preserves_native_history_switch_without_plaintext_replay() {
    use crate::model::refusal_fallback::{RefusalFallbackConfig, RefusalFallbackManager};

    for enabled in [false, true] {
        for mode in [
            ToolCompatibilityMode::Raw,
            ToolCompatibilityMode::ClaudeCode,
        ] {
            for endpoint in ["messages", "cc"] {
                for streaming in [false, true] {
                    let mut config = Config::default();
                    config.native_reasoning_history_enabled = enabled;
                    config.tool_compatibility_mode = mode;
                    let f = fixture_with_config(Mode::RefusalFallbackCyber, config).await;
                    let manager = RefusalFallbackManager::new(RefusalFallbackConfig {
                        enabled: true,
                        session_ttl_secs: 0,
                        ..Default::default()
                    });
                    let state = f.state.clone().with_refusal_fallback(Some(manager.clone()));
                    let payload = json!({
                        "model":"claude-opus-5.5", "max_tokens":512, "stream":streaming,
                        "thinking":{"type":"adaptive"},
                        "tools":[{"name":"run_code","input_schema":{"type":"object"}}],
                        "messages":[
                            {"role":"user","content":"run this"},
                            {"role":"assistant","content":[
                                {"type":"thinking","thinking":"HISTORY_FALLBACK_SECRET","signature":"valid-signed-history"},
                                {"type":"text","text":"I will run the tool."},
                                {"type":"tool_use","id":"toolu_call","name":"run_code","input":{}}
                            ]},
                            {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_call","content":"42"}]}
                        ]
                    });
                    let req = Json(serde_json::from_value(payload).unwrap());
                    let resp = if endpoint == "cc" {
                        post_messages_cc(axum::extract::State(state), Extension(key()), req).await
                    } else {
                        post_messages(axum::extract::State(state), Extension(key()), req).await
                    };
                    assert_eq!(resp.status(), StatusCode::OK);
                    let body = body_string(resp).await;
                    assert!(body.contains("Fallback answer from 4.8"), "{body}");
                    assert!(!body.contains("HISTORY_FALLBACK_SECRET"));
                    assert_eq!(manager.stats().fallback_triggered, 1);
                    let bodies = f.bodies.lock();
                    assert_eq!(bodies.len(), 2);
                    for wire in bodies.iter() {
                        let assistant =
                            &wire["conversationState"]["history"][1]["assistantResponseMessage"];
                        assert_eq!(assistant["content"], "I will run the tool.");
                        assert_eq!(
                            assistant.get("reasoningContent").is_some(),
                            enabled,
                            "{wire}"
                        );
                        if enabled {
                            assert_eq!(
                                assistant["reasoningContent"]["reasoningText"]["text"],
                                "HISTORY_FALLBACK_SECRET"
                            );
                        }
                        assert!(
                            !assistant["content"]
                                .as_str()
                                .unwrap()
                                .contains("<thinking>")
                        );
                    }
                }
            }
        }
    }
}
