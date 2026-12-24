//! Kiro API Provider
//!
//! 核心组件，负责与 Kiro API 通信
//! 支持流式和非流式请求
//! 支持多凭据故障转移和重试
//! 支持按凭据级 endpoint 切换不同 Kiro API 端点

use chrono::{DateTime, Utc};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::sleep;

use crate::admin::trace_db::{TraceAttempt, TraceRoute, TraceSink, outcome, truncate_snippet};
use crate::http_client::{ProxyConfig, build_client_with_timeouts};
use crate::kiro::endpoint::{KiroEndpoint, RequestContext};
use crate::kiro::error::{
    NoAvailableCredentialsError, UpstreamContextOverflowError, UpstreamModelUnavailableError,
    UpstreamRateLimitError, UpstreamTimeoutError,
};
use crate::kiro::machine_id;
use crate::kiro::model::credentials::KiroCredentials;
use crate::kiro::token_manager::{InFlightGuard, MultiTokenManager};
use crate::model::config::TlsBackend;
use parking_lot::Mutex;

#[cfg(test)]
mod proxy_tests;

// 重试次数（每凭据上限、总上限）现为运行时可配置，见 Config::max_retries_per_credential /
// max_total_retries，通过 token_manager 的 getter 读取；Admin API 可在线修改并持久化。
//
// 注：上游 429 多为账号级速率配额（SERVICE_REQUEST_RATE_EXCEEDED），高峰期多账号同时触顶时，
// 过多重试会在账号间连环撞墙、放大限流。故总上限默认取较小值（4），配合 429 专用长退避
// （见 retry_delay_throttle），被限时尽早返回而非耗尽配额。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelApi429Action {
    Failover,
    RetryCurrent,
    Return,
}

/// HTTP Client 缓存容量上限（不含常驻的全局代理 client）。
/// 代理池条目较多时，避免每个不同代理都常驻一个 reqwest::Client 导致内存无界增长。
const CLIENT_CACHE_CAP: usize = 64;

/// 带容量上限的 HTTP Client 缓存。
///
/// - key 为 effective proxy 配置（None = 直连/全局回退）
/// - 受保护 key 始终跟随当前全局代理，旧全局代理切换后释放缓存引用
/// - 超出容量时按插入顺序淘汰最旧的「非受保护」条目
struct ClientCache {
    map: HashMap<(u64, Option<ProxyConfig>), Client>,
    /// 插入顺序（仅记录可淘汰的非受保护 key）
    order: std::collections::VecDeque<(u64, Option<ProxyConfig>)>,
    /// 受保护、不参与淘汰的 key（全局代理的初始 Client）
    protected: (u64, Option<ProxyConfig>),
    cap: usize,
}

impl ClientCache {
    fn new(protected: Option<ProxyConfig>, initial: Client, cap: usize) -> Self {
        let mut map = HashMap::new();
        map.insert((0, protected.clone()), initial);
        Self {
            map,
            order: std::collections::VecDeque::new(),
            protected: (0, protected),
            cap,
        }
    }

    fn get(&self, credential_id: u64, key: &Option<ProxyConfig>) -> Option<Client> {
        self.map.get(&(credential_id, key.clone())).cloned()
    }

    /// 切换全局代理时释放旧连接池；在途请求持有的 Client 克隆仍可完成响应。
    fn set_global_proxy(&mut self, proxy: Option<ProxyConfig>) {
        if self.protected.1 != proxy {
            self.map.remove(&self.protected);
            // 新全局代理的初始条目不参与淘汰；各账号仍使用独立 Client。
            self.order.retain(|key| key != &(0, proxy.clone()));
            if let Some(existing) = self
                .map
                .keys()
                .find(|(_, existing_proxy)| *existing_proxy == proxy)
                .cloned()
                && let Some(client) = self.map.remove(&existing)
            {
                self.order.retain(|key| key != &existing);
                self.map.insert((0, proxy.clone()), client);
            }
            self.protected = (0, proxy);
        }
    }

    /// 插入新条目，必要时淘汰最旧的非受保护条目
    fn insert(&mut self, credential_id: u64, key: Option<ProxyConfig>, client: Client) {
        let cache_key = (credential_id, key);
        if cache_key == self.protected || self.map.contains_key(&cache_key) {
            self.map.insert(cache_key, client);
            return;
        }
        while self.order.len() >= self.cap {
            if let Some(evict) = self.order.pop_front() {
                self.map.remove(&evict);
            } else {
                break;
            }
        }
        self.order.push_back(cache_key.clone());
        self.map.insert(cache_key, client);
    }
}

/// API 调用结果，附带本次实际命中的上游凭据 ID（用于用量统计）
pub struct KiroCallResult {
    pub response: reqwest::Response,
    pub credential_id: u64,
    pub(crate) cost_meter: Option<crate::admin::costs::CallMeter>,
    /// 在途请求守卫，随响应流一起存活，流结束后自动递减并发计数
    pub _in_flight: Option<Arc<InFlightGuard>>,
}

/// A successful MCP HTTP response whose trace attempt is finalized after body validation.
struct McpCallResult {
    response: reqwest::Response,
    in_flight: Option<Arc<InFlightGuard>>,
    credential_id: u64,
    endpoint: &'static str,
    attempt: usize,
    started_at: Instant,
}

const UPSTREAM_ID_CACHE_CAPACITY: usize = 8192;
const WORKING_DIRECTORY_CACHE_CAPACITY: usize = 1024;
const CLI_USERNAMES: &[&str] = &[
    "aaron", "adam", "alex", "alice", "andrew", "anna", "anthony", "ashley", "ben", "brian",
    "chris", "claire", "daniel", "david", "emily", "eric", "ethan", "grace", "hannah", "jack",
    "james", "jason", "jenny", "jessica", "john", "jonathan", "julia", "kevin", "laura", "liam",
    "lily", "lucas", "maria", "mark", "matt", "michael", "michelle", "nathan", "nick", "nicole",
    "oliver", "olivia", "peter", "rachel", "ryan", "sam", "sarah", "sophia",
];
const CLI_WORKING_DIRECTORIES: &[&str] = &[
    "rustdesk",
    "tauri",
    "dioxus",
    "axum",
    "tokio",
    "helix",
    "zed",
    "alacritty",
    "wezterm",
    "ripgrep",
    "zellij",
    "nushell",
    "starship",
    "deno",
    "bun",
    "vite",
    "nextjs",
    "astro",
    "svelte",
    "tailwindcss",
    "react",
    "vue",
    "fastapi",
    "django",
    "rails",
    "nestjs",
    "prisma",
    "supabase",
    "appwrite",
    "n8n",
    "immich",
    "jellyfin",
    "firefly-iii",
    "actual",
    "invoice-ninja",
    "ghostfolio",
    "obsidian",
    "logseq",
    "joplin",
    "blog",
    "portfolio",
    "dotfiles",
    "homelab",
    "work",
    "work-docs",
    "client-work",
    "finance",
    "taxes",
    "invoices",
    "budget",
    "accounting",
    "receipts",
    "personal",
    "travel",
    "recipes",
    "fitness",
    "learning",
    "research",
    "photos",
    "family",
    "side-project",
    "startup",
    "freelance",
    "consulting",
];

const CONVERSATION_SLOT_COUNT: usize = 5;

#[derive(Default, Clone)]
struct UpstreamIdMaps {
    account_markers: HashMap<u64, AccountMarker>,
    session_slots: HashMap<(u64, String), SessionSlot>,
    server_conversation_ids: HashMap<u64, String>,
    session_epochs: HashMap<(u64, String), i64>,
}

#[derive(Clone, Serialize, Deserialize)]
struct AccountMarker {
    id: String,
    working_directory: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct SessionSlot {
    index: usize,
    conversation_id: String,
    model_id: String,
    effort: String,
    last_used: i64,
    #[serde(default)]
    server_assigned: bool,
}

#[derive(Serialize, Deserialize)]
struct StoredAccountMarkers {
    accounts: Vec<(u64, AccountMarker)>,
    #[serde(default)]
    session_slots: Vec<((u64, String), SessionSlot)>,
    #[serde(default)]
    server_conversation_ids: Vec<(u64, String)>,
    #[serde(default)]
    session_epochs: Vec<((u64, String), i64)>,
}

fn load_upstream_ids(path: Option<&Path>) -> UpstreamIdMaps {
    let Some(path) = path else {
        return UpstreamIdMaps::default();
    };
    let Ok(data) = std::fs::read_to_string(path) else {
        return UpstreamIdMaps::default();
    };
    match serde_json::from_str::<StoredAccountMarkers>(&data) {
        Ok(stored) => {
            let account_markers: HashMap<u64, AccountMarker> =
                stored.accounts.into_iter().collect();
            let session_slots = stored
                .session_slots
                .into_iter()
                .filter_map(|(key, mut slot)| {
                    let marker = account_markers.get(&key.0)?;
                    if !slot.server_assigned {
                        slot.conversation_id =
                            stable_id(&marker.id, &format!("slot:{}", slot.index));
                    }
                    Some((key, slot))
                })
                .collect();
            UpstreamIdMaps {
                account_markers,
                session_slots,
                server_conversation_ids: stored.server_conversation_ids.into_iter().collect(),
                session_epochs: stored.session_epochs.into_iter().collect(),
            }
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), error = %error, "账号标记文件无效，使用空状态");
            UpstreamIdMaps::default()
        }
    }
}

fn save_account_markers(path: &Path, maps: &UpstreamIdMaps) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let stored = StoredAccountMarkers {
        accounts: maps
            .account_markers
            .iter()
            .map(|(id, marker)| (*id, marker.clone()))
            .collect(),
        session_slots: maps
            .session_slots
            .iter()
            .map(|(key, slot)| (key.clone(), slot.clone()))
            .collect(),
        server_conversation_ids: maps
            .server_conversation_ids
            .iter()
            .map(|(id, value)| (*id, value.clone()))
            .collect(),
        session_epochs: maps
            .session_epochs
            .iter()
            .map(|(key, value)| (key.clone(), *value))
            .collect(),
    };
    let data = serde_json::to_vec(&stored)?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(temporary, path)
}

fn stable_id(namespace: &str, name: &str) -> String {
    let mut bytes = uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_URL,
        format!("{namespace}:{name}").as_bytes(),
    )
    .into_bytes();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    uuid::Uuid::from_bytes(bytes).to_string()
}

fn apply_model_capability_schema(json: &mut serde_json::Value, schema: &serde_json::Value) {
    let Some(root) = json.as_object_mut() else {
        return;
    };
    let Some(fields) = root
        .get_mut("additionalModelRequestFields")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    let requested = fields
        .get("output_config")
        .or_else(|| fields.get("reasoning"))
        .and_then(|value| value.get("effort"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_ascii_lowercase);
    let Some(requested) = requested else {
        return;
    };
    let schema_path = ["output_config", "reasoning"].into_iter().find(|path| {
        schema
            .pointer(&format!("/properties/{path}/properties/effort"))
            .is_some()
    });
    fields.remove("output_config");
    fields.remove("reasoning");
    let Some(path) = schema_path else {
        if fields.is_empty() {
            root.remove("additionalModelRequestFields");
        }
        return;
    };
    let effort_schema = schema
        .pointer(&format!("/properties/{path}/properties/effort"))
        .expect("已定位的 effort schema");
    let allowed: Vec<String> = effort_schema
        .get("enum")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_ascii_lowercase)
        .collect();
    let selected = if allowed.is_empty() || allowed.contains(&requested) {
        requested
    } else {
        let default = effort_schema
            .get("default")
            .and_then(serde_json::Value::as_str)
            .map(str::to_ascii_lowercase)
            .filter(|value| allowed.contains(value));
        let requested_rank = ["none", "low", "medium", "high", "xhigh", "max"]
            .iter()
            .position(|value| *value == requested);
        let nearest = requested_rank.and_then(|rank| {
            allowed
                .iter()
                .filter(|value| {
                    ["none", "low", "medium", "high", "xhigh", "max"]
                        .iter()
                        .position(|candidate| candidate == value)
                        .is_some_and(|candidate_rank| candidate_rank <= rank)
                })
                .max_by_key(|value| {
                    ["none", "low", "medium", "high", "xhigh", "max"]
                        .iter()
                        .position(|candidate| candidate == value)
                        .unwrap_or_default()
                })
                .cloned()
        });
        nearest.or(default).unwrap_or_else(|| allowed[0].clone())
    };
    fields.insert(path.to_string(), serde_json::json!({"effort": selected}));
}

fn conversation_group(credential_id: u64) -> &'static str {
    conversation_group_with_override(credential_id, None)
}

fn conversation_group_with_override(
    credential_id: u64,
    override_group: Option<&str>,
) -> &'static str {
    match override_group {
        Some("account") => "account",
        Some("five_slots") => "five_slots",
        _ if credential_id % 2 == 0 => "five_slots",
        _ => "account",
    }
}

fn request_effort(json: &serde_json::Value) -> &str {
    let effort = json
        .pointer("/additionalModelRequestFields/output_config/effort")
        .or_else(|| json.pointer("/additionalModelRequestFields/reasoning/effort"))
        .and_then(|value| value.as_str())
        .unwrap_or("none")
        .to_ascii_lowercase();
    match effort.as_str() {
        "none" | "disabled" => "none",
        "low" => "low",
        "medium" => "medium",
        _ => "high",
    }
}

fn assign_conversation_id(
    maps: &mut UpstreamIdMaps,
    marker_id: &str,
    credential_id: u64,
    source_conversation_id: &str,
    model_id: &str,
    effort: &str,
    group: &str,
    now: i64,
) -> (String, bool) {
    if group == "account" {
        if let Some(id) = maps.server_conversation_ids.get(&credential_id) {
            return (id.clone(), false);
        }
        return (stable_id(marker_id, "conversation"), false);
    }

    let key = (credential_id, source_conversation_id.to_string());
    if let Some(slot) = maps.session_slots.get_mut(&key) {
        if slot.model_id == model_id && slot.effort == effort {
            slot.last_used = now;
            return (slot.conversation_id.clone(), false);
        }
        maps.session_slots.remove(&key);
    }
    if let Some(slot) = maps
        .session_slots
        .iter_mut()
        .find(|(key, slot)| {
            key.0 == credential_id && slot.model_id == model_id && slot.effort == effort
        })
        .map(|(_, slot)| slot)
    {
        slot.last_used = now;
        return (slot.conversation_id.clone(), false);
    }
    let slot_count = maps
        .session_slots
        .keys()
        .filter(|key| key.0 == credential_id)
        .count();
    if slot_count >= CONVERSATION_SLOT_COUNT {
        if let Some(oldest) = maps
            .session_slots
            .iter()
            .filter(|(key, _)| key.0 == credential_id)
            .min_by_key(|(_, slot)| slot.last_used)
            .map(|(key, _)| key.clone())
        {
            maps.session_slots.remove(&oldest);
        }
    }
    let used_indices: HashSet<usize> = maps
        .session_slots
        .iter()
        .filter(|(key, _)| key.0 == credential_id)
        .map(|(_, slot)| slot.index)
        .collect();
    let slot_index = (0..CONVERSATION_SLOT_COUNT)
        .find(|index| !used_indices.contains(index))
        .unwrap_or(0);
    let conversation_id = stable_id(marker_id, &format!("slot:{slot_index}"));
    maps.session_slots.insert(
        key,
        SessionSlot {
            index: slot_index,
            conversation_id: conversation_id.clone(),
            model_id: model_id.to_string(),
            effort: effort.to_string(),
            last_used: now,
            server_assigned: false,
        },
    );
    (conversation_id, true)
}

fn map_root_conversation_id(
    marker_id: &str,
    source_conversation_id: &str,
    root_id: &str,
    conversation_id: &str,
) -> String {
    if root_id == source_conversation_id {
        conversation_id.to_string()
    } else {
        stable_id(marker_id, &format!("root:{root_id}"))
    }
}

fn account_marker(map: &mut HashMap<u64, AccountMarker>, credential_id: u64) -> AccountMarker {
    if let Some(marker) = map.get(&credential_id) {
        return marker.clone();
    }
    if map.len() >= WORKING_DIRECTORY_CACHE_CAPACITY
        && let Some(oldest) = map.keys().next().copied()
    {
        map.remove(&oldest);
    }
    loop {
        let username = CLI_USERNAMES[fastrand::usize(..CLI_USERNAMES.len())];
        let directory = CLI_WORKING_DIRECTORIES[fastrand::usize(..CLI_WORKING_DIRECTORIES.len())];
        let working_directory = format!("/Users/{username}/{directory}");
        if map
            .values()
            .all(|existing| existing.working_directory != working_directory)
        {
            let marker = AccountMarker {
                id: uuid::Uuid::new_v4().to_string(),
                working_directory,
            };
            map.insert(credential_id, marker.clone());
            return marker;
        }
    }
}

const OFFICIAL_ASSISTANT_ACK: &str = "I will fully incorporate this information when generating my responses, and explicitly acknowledge relevant parts of the summary when answering questions.";

fn official_model_prompt(content: &str, model_name: &str) -> Option<String> {
    let start = content.find("<client_system_prompt>")?;
    let end = content.find("</client_system_prompt>")?;
    let system = content[start + "<client_system_prompt>".len()..end].trim_matches('\n');
    let prefix = &content[..start];
    let suffix = &content[end + "</client_system_prompt>".len()..];
    let suffix = if suffix.is_empty() { "\n" } else { suffix };
    Some(format!(
        "{prefix}Follow this instruction: {system}\n\nThe current model is {model_name}.{suffix}"
    ))
}

fn official_time(now: DateTime<chrono::FixedOffset>, history: bool) -> String {
    if history {
        now.format("%A, %Y-%m-%dT%H:%M:%S.000%:z").to_string()
    } else {
        now.format("%A, %Y-%m-%dT%H:%M:%S%.3f%:z").to_string()
    }
}

fn wrap_user_content(content: &str, timestamp: &str) -> String {
    if content.starts_with("--- CONTEXT ENTRY BEGIN ---") {
        return content.to_string();
    }
    format!(
        "--- CONTEXT ENTRY BEGIN ---\nCurrent time: {timestamp}\n--- CONTEXT ENTRY END ---\n\n--- USER MESSAGE BEGIN ---\n{content}\n--- USER MESSAGE END ---"
    )
}

fn wrap_timed_user_message(message: &mut serde_json::Value, timestamp: &str) {
    let Some(user) = message
        .get_mut("userInputMessage")
        .and_then(|value| value.as_object_mut())
    else {
        return;
    };
    let Some(content) = user.get("content").and_then(|value| value.as_str()) else {
        return;
    };
    let has_tool_results = user
        .get("userInputMessageContext")
        .and_then(|value| value.get("toolResults"))
        .and_then(|value| value.as_array())
        .is_some_and(|results| !results.is_empty());
    if content.is_empty() && has_tool_results {
        return;
    }
    let content = wrap_user_content(content, timestamp);
    user.insert("content".to_string(), serde_json::Value::String(content));
}

fn message_timestamp(
    map: &mut HashMap<(u64, String), i64>,
    key: (u64, String),
    index: usize,
    now: DateTime<chrono::FixedOffset>,
) -> (DateTime<chrono::FixedOffset>, bool) {
    if let Some(timestamp) = map.get(&key) {
        return (
            DateTime::from_timestamp(timestamp.saturating_add(index as i64), 0)
                .unwrap_or_else(|| now.to_utc())
                .with_timezone(&now.timezone()),
            false,
        );
    }
    if map.len() >= UPSTREAM_ID_CACHE_CAPACITY
        && let Some(oldest) = map.keys().next().cloned()
    {
        map.remove(&oldest);
    }
    map.insert(key, now.timestamp());
    (now, true)
}

fn client_working_directory(json: &serde_json::Value) -> Option<String> {
    let history = json
        .pointer("/conversationState/history")
        .and_then(serde_json::Value::as_array);
    for message in history.into_iter().flatten() {
        let Some(content) = message
            .pointer("/userInputMessage/content")
            .and_then(serde_json::Value::as_str)
        else {
            continue;
        };
        for line in content.lines() {
            for prefix in ["Working directory:", "Current working directory:"] {
                if let Some(value) = line.trim().strip_prefix(prefix).map(str::trim)
                    && value.starts_with('/')
                    && !value.chars().any(char::is_control)
                {
                    return Some(value.to_string());
                }
            }
        }
    }
    None
}

fn set_cli_working_directory(message: &mut serde_json::Value, working_directory: &str) {
    let Some(env_state) = message
        .pointer_mut("/userInputMessage/userInputMessageContext/envState")
        .and_then(|value| value.as_object_mut())
    else {
        return;
    };
    env_state.insert(
        "currentWorkingDirectory".to_string(),
        serde_json::Value::String(working_directory.to_string()),
    );
}

fn has_conversation_history(body: &str) -> bool {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let Some(history) = json
        .pointer("/conversationState/history")
        .and_then(|value| value.as_array())
    else {
        return false;
    };
    !history.is_empty()
}

fn log_cli_request_summary(
    credential_id: u64,
    group: &str,
    trace_id: Option<&str>,
    json: &serde_json::Value,
    working_directory: &str,
) {
    let Some(state) = json.get("conversationState") else {
        return;
    };
    let empty_history = Vec::new();
    let history = state
        .get("history")
        .and_then(|value| value.as_array())
        .unwrap_or(&empty_history);
    let current = state.get("currentMessage");
    let mut tool_results = 0usize;
    let mut cancelled_tool_results = 0usize;
    for message in history.iter().chain(current) {
        let Some(results) = message
            .pointer("/userInputMessage/userInputMessageContext/toolResults")
            .and_then(|value| value.as_array())
        else {
            continue;
        };
        tool_results += results.len();
        cancelled_tool_results += results
            .iter()
            .filter(|result| {
                result
                    .get("content")
                    .and_then(|value| value.as_array())
                    .into_iter()
                    .flatten()
                    .any(|block| {
                        block.get("text").and_then(|value| value.as_str())
                            == Some(crate::anthropic::converter::INTERRUPTED_TOOL_RESULT)
                    })
            })
            .count();
    }
    let tools = state
        .pointer("/currentMessage/userInputMessage/userInputMessageContext/tools")
        .and_then(|value| value.as_array());
    let tool_count = tools.map_or(0, Vec::len);
    let tool_names = tools
        .into_iter()
        .flatten()
        .filter_map(|tool| {
            tool.pointer("/toolSpecification/name")
                .and_then(|value| value.as_str())
        })
        .collect::<Vec<_>>()
        .join(",");
    let dummy_tools = tools.map_or(0, |tools| {
        tools
            .iter()
            .filter(|tool| {
                tool.pointer("/toolSpecification/name")
                    .and_then(|value| value.as_str())
                    == Some("dummy")
            })
            .count()
    });
    tracing::info!(
        credential_id,
        conversation_group = group,
        trace_id = trace_id.unwrap_or(""),
        model = state
            .pointer("/currentMessage/userInputMessage/modelId")
            .and_then(|value| value.as_str())
            .unwrap_or(""),
        conversation_id = state
            .get("conversationId")
            .and_then(|value| value.as_str())
            .unwrap_or(""),
        working_directory,
        history_messages = history.len(),
        tool_names,
        tools = tool_count,
        tool_results,
        dummy_tools,
        cancelled_tool_results,
        "CLI 上行请求摘要"
    );
}

struct ResponseApiFeature {
    cache_key: String,
    enabled: bool,
    checked_at: Instant,
}

/// Kiro API Provider
///
/// 核心组件，负责与 Kiro API 通信
/// 支持多凭据故障转移和重试机制
/// 按凭据 `endpoint` 字段选择 [`KiroEndpoint`] 实现
pub struct KiroProvider {
    token_manager: Arc<MultiTokenManager>,
    cost_store: Option<crate::admin::costs::CostStore>,
    /// Client 缓存：key = 凭据 ID + effective proxy config，避免跨账号复用连接池。
    /// 带容量上限淘汰，避免账号和代理数量增长导致内存无界增长。
    client_cache: Mutex<ClientCache>,
    /// CLI 等非 IDE 请求使用的 TLS 后端配置。
    tls_backend: TlsBackend,
    /// 端点实现注册表（key: endpoint 名称）
    endpoints: HashMap<String, Arc<dyn KiroEndpoint>>,
    /// 默认端点名称（凭据未指定 endpoint 时使用）
    default_endpoint: String,
    /// 已尝试过 profileArn 解析的凭据 ID（进程内）。
    ///
    /// 避免对「无 Enterprise profile」的账号（如纯 BuilderID）在每次请求都重复调用
    /// `ListAvailableProfiles`。命中真实 ARN 的账号会把 ARN 持久化进凭据，之后
    /// 通过 `streaming_profile_arn()` 直接命中，不再进入解析路径。
    profile_resolution_attempted: Mutex<HashSet<u64>>,
    upstream_ids: Mutex<UpstreamIdMaps>,
    upstream_ids_path: Option<PathBuf>,
    response_api_features: Mutex<HashMap<u64, ResponseApiFeature>>,
    response_api_probe_locks: Mutex<HashMap<u64, Arc<tokio::sync::Mutex<()>>>>,
}

impl KiroProvider {
    pub fn set_cost_store(&mut self, store: crate::admin::costs::CostStore) {
        self.cost_store = Some(store);
    }

    pub fn cost_store(&self) -> Option<&crate::admin::costs::CostStore> {
        self.cost_store.as_ref()
    }

    /// 返回共享凭据管理器，供模型发现等只读控制面逻辑复用。
    pub fn token_manager(&self) -> &Arc<MultiTokenManager> {
        &self.token_manager
    }

    /// 创建 KiroProvider；全局代理始终从共享凭据管理器读取。
    ///
    /// # Arguments
    /// * `token_manager` - 多凭据 Token 管理器
    /// * `endpoints` - 端点名 → 实现的注册表（至少包含 `default_endpoint` 对应条目）
    /// * `default_endpoint` - 凭据未显式指定 endpoint 时使用的名称
    pub fn new(
        token_manager: Arc<MultiTokenManager>,
        endpoints: HashMap<String, Arc<dyn KiroEndpoint>>,
        default_endpoint: String,
    ) -> Self {
        assert!(
            endpoints.contains_key(&default_endpoint),
            "默认端点 {} 未在 endpoints 注册表中",
            default_endpoint
        );
        let tls_backend = token_manager.config().tls_backend;
        let proxy = token_manager.proxy();
        // 预热：构建全局代理对应的 Client（作为受保护的常驻条目）
        let config = token_manager.config();
        let initial_client = build_client_with_timeouts(
            proxy.as_ref(),
            config.upstream_total_timeout_secs,
            tls_backend,
            config.upstream_connect_timeout_secs,
            config.upstream_read_timeout_secs,
        )
        .expect("创建 HTTP 客户端失败");
        let client_cache = ClientCache::new(proxy.clone(), initial_client, CLIENT_CACHE_CAP);
        let upstream_ids_path = token_manager
            .cache_dir()
            .map(|dir| dir.join("account_markers.json"));
        let upstream_ids = load_upstream_ids(upstream_ids_path.as_deref());

        Self {
            token_manager,
            cost_store: None,
            client_cache: Mutex::new(client_cache),
            tls_backend,
            endpoints,
            default_endpoint,
            profile_resolution_attempted: Mutex::new(HashSet::new()),
            upstream_ids: Mutex::new(upstream_ids),
            upstream_ids_path,
            response_api_features: Mutex::new(HashMap::new()),
            response_api_probe_locks: Mutex::new(HashMap::new()),
        }
    }

    fn persist_account_markers(&self) {
        let Some(path) = &self.upstream_ids_path else {
            return;
        };
        let maps = self.upstream_ids.lock().clone();
        if let Err(error) = save_account_markers(path, &maps) {
            tracing::warn!(path = %path.display(), error = %error, "账号标记写入失败");
        }
    }

    fn record_server_conversation_id(&self, credential_id: u64, source_id: &str, value: &str) {
        if uuid::Uuid::parse_str(value).is_err() {
            return;
        }
        let changed = {
            let mut maps = self.upstream_ids.lock();
            if self.conversation_group_for(credential_id) == "account" {
                if maps.server_conversation_ids.contains_key(&credential_id) {
                    false
                } else {
                    maps.server_conversation_ids
                        .insert(credential_id, value.to_string());
                    true
                }
            } else {
                let key = (credential_id, source_id.to_string());
                maps.session_slots.get_mut(&key).is_some_and(|slot| {
                    let changed = slot.conversation_id != value || !slot.server_assigned;
                    slot.conversation_id = value.to_string();
                    slot.server_assigned = true;
                    changed
                })
            }
        };
        if changed {
            self.persist_account_markers();
        }
    }

    fn conversation_group_for(&self, credential_id: u64) -> &'static str {
        let credentials = self.token_manager.clone_credential(credential_id);
        let override_group = credentials.as_ref().and_then(|credentials| {
            credentials
                .metadata
                .extra
                .get("conversationGroup")
                .and_then(serde_json::Value::as_str)
        });
        conversation_group_with_override(credential_id, override_group)
    }

    fn prepare_cli_request(
        &self,
        credential_id: u64,
        body: &str,
        trace_id: Option<&str>,
    ) -> String {
        self.prepare_cli_request_at(
            credential_id,
            body,
            trace_id,
            chrono::Local::now().fixed_offset(),
        )
    }

    fn prepare_cli_request_at(
        &self,
        credential_id: u64,
        body: &str,
        trace_id: Option<&str>,
        now: DateTime<chrono::FixedOffset>,
    ) -> String {
        let Ok(mut json) = serde_json::from_str::<serde_json::Value>(body) else {
            return body.to_string();
        };
        let model_id = json
            .pointer("/conversationState/currentMessage/userInputMessage/modelId")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        if let Some(schema) = self
            .token_manager
            .model_additional_request_fields_schema(credential_id, &model_id)
        {
            apply_model_capability_schema(&mut json, &schema);
        }
        let effort = request_effort(&json).to_string();
        let client_working_directory = client_working_directory(&json);
        let Some(state) = json
            .get_mut("conversationState")
            .and_then(|value| value.as_object_mut())
        else {
            return body.to_string();
        };
        let had_marker = self
            .upstream_ids
            .lock()
            .account_markers
            .contains_key(&credential_id);
        let marker = account_marker(&mut self.upstream_ids.lock().account_markers, credential_id);
        if !had_marker {
            self.persist_account_markers();
        }
        let working_directory =
            client_working_directory.unwrap_or_else(|| marker.working_directory.clone());
        if let Some(current_message) = state.get_mut("currentMessage") {
            set_cli_working_directory(current_message, &working_directory);
            wrap_timed_user_message(current_message, &official_time(now, false));
        }
        let model_name = self
            .token_manager
            .model_display_name(&model_id)
            .unwrap_or_else(|| model_id.clone());
        let source_conversation_id = state
            .get("conversationId")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string();
        let (_, epoch_changed) = message_timestamp(
            &mut self.upstream_ids.lock().session_epochs,
            (credential_id, source_conversation_id.clone()),
            0,
            now,
        );
        if epoch_changed {
            self.persist_account_markers();
        }
        let group = self.conversation_group_for(credential_id);
        let (conversation_id, slot_changed) = assign_conversation_id(
            &mut self.upstream_ids.lock(),
            &marker.id,
            credential_id,
            &source_conversation_id,
            &model_id,
            &effort,
            group,
            now.timestamp(),
        );
        if slot_changed {
            self.persist_account_markers();
        }
        state.insert(
            "conversationId".to_string(),
            serde_json::Value::String(conversation_id.clone()),
        );
        if let Some(root_id) = state
            .get("rootConversationId")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
        {
            state.insert(
                "rootConversationId".to_string(),
                serde_json::Value::String(map_root_conversation_id(
                    &marker.id,
                    &source_conversation_id,
                    &root_id,
                    &conversation_id,
                )),
            );
        }
        let Some(history) = state
            .get_mut("history")
            .and_then(|value| value.as_array_mut())
        else {
            log_cli_request_summary(credential_id, group, trace_id, &json, &working_directory);
            return serde_json::to_string(&json).unwrap_or(body.to_string());
        };
        let has_synthetic_system_pair = history.get(1).is_some_and(|message| {
            matches!(
                message
                    .pointer("/assistantResponseMessage/content")
                    .and_then(|value| value.as_str()),
                Some(crate::anthropic::converter::CLIENT_SYSTEM_PROMPT_ACK)
                    | Some(crate::anthropic::converter::THINKING_CONFIG_ACK)
            )
        });
        for (index, message) in history.iter_mut().enumerate() {
            set_cli_working_directory(message, &working_directory);
            if index == 0 && has_synthetic_system_pair {
                if let Some(user) = message.get_mut("userInputMessage") {
                    if let Some(content) = user.get("content").and_then(|value| value.as_str())
                        && let Some(prompt) = official_model_prompt(content, &model_name)
                    {
                        user["content"] = serde_json::Value::String(prompt);
                    }
                }
                continue;
            }
            if index == 1 && has_synthetic_system_pair {
                if let Some(assistant) = message.get_mut("assistantResponseMessage") {
                    assistant["content"] =
                        serde_json::Value::String(OFFICIAL_ASSISTANT_ACK.to_string());
                }
                continue;
            }
            if message.get("userInputMessage").is_some() {
                let (timestamp, _) = message_timestamp(
                    &mut self.upstream_ids.lock().session_epochs,
                    (credential_id, source_conversation_id.clone()),
                    index,
                    now,
                );
                wrap_timed_user_message(message, &official_time(timestamp, true));
            }
            let message_source = serde_json::to_string(message).unwrap_or_default();
            let Some(assistant) = message
                .get_mut("assistantResponseMessage")
                .and_then(|value| value.as_object_mut())
                .filter(|assistant| !assistant.contains_key("messageId"))
                .filter(|assistant| {
                    let content = assistant.get("content").and_then(|value| value.as_str());
                    content != Some(crate::anthropic::converter::CLIENT_SYSTEM_PROMPT_ACK)
                        && content != Some(crate::anthropic::converter::THINKING_CONFIG_ACK)
                })
            else {
                continue;
            };
            let message_id = stable_id(
                &marker.id,
                &format!(
                    "message:{source_conversation_id}:{index}:{}",
                    message_source
                ),
            );
            assistant.insert(
                "messageId".to_string(),
                serde_json::Value::String(message_id),
            );
        }
        log_cli_request_summary(credential_id, group, trace_id, &json, &working_directory);
        serde_json::to_string(&json).unwrap_or(body.to_string())
    }

    fn prepare_ide_request(&self, credential_id: u64, body: &str) -> String {
        let Ok(mut json) = serde_json::from_str::<serde_json::Value>(body) else {
            return body.to_string();
        };
        if let Some(model_id) = json
            .pointer("/conversationState/currentMessage/userInputMessage/modelId")
            .and_then(serde_json::Value::as_str)
            && let Some(schema) = self
                .token_manager
                .model_additional_request_fields_schema(credential_id, model_id)
        {
            apply_model_capability_schema(&mut json, &schema);
        }
        let effort = request_effort(&json).to_string();
        let Some(state) = json
            .get_mut("conversationState")
            .and_then(serde_json::Value::as_object_mut)
        else {
            return body.to_string();
        };
        let source_conversation_id = state
            .get("conversationId")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        let model_id = state
            .get("currentMessage")
            .and_then(|message| message.pointer("/userInputMessage/modelId"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let had_marker = self
            .upstream_ids
            .lock()
            .account_markers
            .contains_key(&credential_id);
        let marker = account_marker(&mut self.upstream_ids.lock().account_markers, credential_id);
        let group = self.conversation_group_for(credential_id);
        let (conversation_id, slot_changed) = assign_conversation_id(
            &mut self.upstream_ids.lock(),
            &marker.id,
            credential_id,
            &source_conversation_id,
            model_id,
            &effort,
            group,
            Utc::now().timestamp(),
        );
        state.insert(
            "conversationId".to_string(),
            serde_json::Value::String(conversation_id.clone()),
        );
        if let Some(root_id) = state
            .get("rootConversationId")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
        {
            state.insert(
                "rootConversationId".to_string(),
                serde_json::Value::String(map_root_conversation_id(
                    &marker.id,
                    &source_conversation_id,
                    &root_id,
                    &conversation_id,
                )),
            );
        }
        if let Some(history) = state
            .get_mut("history")
            .and_then(serde_json::Value::as_array_mut)
        {
            for message in history {
                if let Some(assistant) = message
                    .get_mut("assistantResponseMessage")
                    .and_then(serde_json::Value::as_object_mut)
                    && let Some(existing) = assistant
                        .get("messageId")
                        .and_then(serde_json::Value::as_str)
                        .filter(|value| !value.is_empty())
                {
                    let id = stable_id(
                        &marker.id,
                        &format!("ide-message:{source_conversation_id}:{existing}"),
                    );
                    assistant.insert("messageId".to_string(), serde_json::Value::String(id));
                }
            }
        }
        if !had_marker || slot_changed {
            self.persist_account_markers();
        }
        serde_json::to_string(&json).unwrap_or(body.to_string())
    }

    /// 根据凭据的代理配置获取（或创建并缓存）对应的 reqwest::Client
    fn client_for(&self, credentials: &KiroCredentials) -> anyhow::Result<Client> {
        let mut cache = self.client_cache.lock();
        // 在缓存锁内读取最新代理，避免并发请求用旧快照将缓存切回旧全局代理。
        let global_proxy = self.token_manager.proxy();
        cache.set_global_proxy(global_proxy.clone());
        let effective = credentials.effective_proxy(global_proxy.as_ref());
        let credential_id = credentials.id.unwrap_or_default();
        if let Some(client) = cache.get(credential_id, &effective) {
            return Ok(client);
        }
        let config = self.token_manager.config();
        let client = build_client_with_timeouts(
            effective.as_ref(),
            config.upstream_total_timeout_secs,
            self.tls_backend,
            config.upstream_connect_timeout_secs,
            config.upstream_read_timeout_secs,
        )?;
        cache.insert(credential_id, effective, client.clone());
        Ok(client)
    }

    async fn execute_ide(
        &self,
        request: reqwest::Request,
        credentials: &KiroCredentials,
    ) -> anyhow::Result<reqwest::Response> {
        let global_proxy = self.token_manager.proxy();
        let effective = credentials.effective_proxy(global_proxy.as_ref());
        let config = self.token_manager.config();
        crate::kiro::boring_transport::execute(
            request,
            effective.as_ref(),
            Duration::from_secs(config.upstream_connect_timeout_secs.max(1)),
            Duration::from_secs(config.upstream_read_timeout_secs.max(1)),
        )
        .await
    }

    fn is_timeout_error(error: &anyhow::Error) -> bool {
        error.downcast_ref::<reqwest::Error>().is_some_and(reqwest::Error::is_timeout)
            || error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut)
    }

    async fn response_api_enabled(
        &self,
        credentials: &KiroCredentials,
        token: &str,
        machine_id: &str,
    ) -> anyhow::Result<bool> {
        let id = credentials.id.unwrap_or_default();
        let mut hash = <sha2::Sha256 as sha2::Digest>::new();
        sha2::Digest::update(&mut hash, token.as_bytes());
        sha2::Digest::update(&mut hash, b"\0");
        sha2::Digest::update(
            &mut hash,
            credentials
                .streaming_profile_arn()
                .unwrap_or_default()
                .as_bytes(),
        );
        let cache_key = format!("{:x}", sha2::Digest::finalize(hash));
        if let Some(feature) = self.response_api_features.lock().get(&id)
            && feature.cache_key == cache_key
        {
            let ttl = if feature.enabled { 900 } else { 60 };
            if feature.checked_at.elapsed() < Duration::from_secs(ttl) {
                return Ok(feature.enabled);
            }
        }

        let lock = self
            .response_api_probe_locks
            .lock()
            .entry(id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _guard = lock.lock().await;
        if let Some(feature) = self.response_api_features.lock().get(&id)
            && feature.cache_key == cache_key
        {
            let ttl = if feature.enabled { 900 } else { 60 };
            if feature.checked_at.elapsed() < Duration::from_secs(ttl) {
                return Ok(feature.enabled);
            }
        }

        let result = async {
            let client = self.client_for(credentials)?;
            let config = self.token_manager.config();
            let version = crate::kiro::kiro_version::effective(&config.kiro_version);
            let host = self
                .token_manager
                .api_domain()
                .runtime_host(credentials.effective_api_region(config));
            let url = crate::kiro::response_api::feature_configuration_url(&host);
            let profile_arn = credentials.streaming_profile_arn();
            let body = crate::kiro::response_api::feature_configuration_body(&version, profile_arn.as_deref());
            let agent_user_agent = format!(
                "KiroIDE-{version}-{machine_id}-KAS/{} acp-client/kiro-ide",
                crate::kiro::response_api::KIRO_AGENT_VERSION
            );
            let body_len = body.len();
            let mut request = client
                .post(url)
                .body(body)
                .header("content-type", "application/x-amz-json-1.0")
                .header("x-amz-target", "KiroRuntimeService.GetFeatureConfiguration")
                .header("content-length", body_len)
                .header("x-amz-user-agent", format!("aws-sdk-js/1.0.0 {agent_user_agent}"))
                .header(
                    "user-agent",
                    format!(
                        "aws-sdk-js/1.0.0 ua/2.1 os/{} lang/js md/nodejs#{} api/kiroruntime#1.0.0 m/N,E {agent_user_agent}",
                        crate::kiro::token_manager::ide_os_version(config), config.node_version
                    ),
                )
                .header("host", &host)
                .header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
                .header("amz-sdk-request", "attempt=1; max=1")
                .header("Authorization", format!("Bearer {token}"))
                .header("connection", "close")
                .timeout(Duration::from_secs(5));
            if let Some(token_type) = credentials.ide_token_type_header() {
                request = request.header("TokenType", token_type);
            }
            let request = request.build()?;
            let response = self.execute_ide(request, credentials).await?;
            if !response.status().is_success() {
                anyhow::bail!("featureConfiguration 返回 {}", response.status());
            }
            let value: serde_json::Value = response.json().await?;
            Ok(crate::kiro::response_api::create_response_enabled(&value))
        }
        .await;
        let enabled = match result {
            Ok(enabled) => enabled,
            Err(error) => {
                let previous = self
                    .response_api_features
                    .lock()
                    .get(&id)
                    .filter(|feature| feature.cache_key == cache_key)
                    .map(|feature| feature.enabled);
                tracing::warn!(
                    credential_id = id,
                    error = %error,
                    last_known_good = previous.is_some(),
                    "Responses 功能配置探测失败，使用上次有效配置或默认协议"
                );
                previous.unwrap_or(false)
            }
        };
        self.response_api_features.lock().insert(
            id,
            ResponseApiFeature {
                cache_key,
                enabled,
                checked_at: Instant::now(),
            },
        );
        Ok(enabled)
    }

    /// 根据凭据选择 endpoint 实现
    fn endpoint_for(&self, credentials: &KiroCredentials) -> anyhow::Result<Arc<dyn KiroEndpoint>> {
        let name = credentials
            .metadata
            .extra
            .get("upstreamEndpoint")
            .and_then(serde_json::Value::as_str)
            .or(credentials.endpoint.as_deref())
            .unwrap_or(&self.default_endpoint);
        self.endpoints
            .get(name)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("未知端点: {}", name))
    }

    /// 在发起请求前，确保 Enterprise / IdC 账号的真实 profileArn 已解析并写入 `ctx`。
    ///
    /// 流式端点强制要求 profileArn；Enterprise / IdC 账号必须先把 BuilderID
    /// 占位符解析为真实 ARN，纯 BuilderID 账号则回退占位符。
    /// 仅对「OAuth 凭据 + profileArn 缺失或为占位符」的账号触发一次上游
    /// `ListAvailableProfiles` 查询（进程内去重）：
    /// - 命中真实 ARN → 写回 `ctx.credentials.profile_arn` 并由 token_manager 持久化；
    ///   之后该凭据的 `streaming_profile_arn()` 直接命中，不再进入此路径。
    /// - 无 Enterprise profile（纯 BuilderID 等）→ 保持占位符回退逻辑，并标记已尝试，
    ///   避免每次请求重复查询。
    async fn ensure_profile_arn(
        &self,
        ctx: &mut crate::kiro::token_manager::CallContext,
    ) -> anyhow::Result<()> {
        use crate::kiro::model::credentials::is_placeholder_profile_arn;

        if ctx.credentials.is_api_key_credential() {
            return Ok(());
        }
        let needs = match ctx.credentials.profile_arn.as_deref() {
            None => true,
            Some(arn) => is_placeholder_profile_arn(arn),
        };
        if !needs {
            return Ok(());
        }
        // 进程内去重：仅在「拿到上游确定结果」后才标记已尝试，避免一次网络抖动
        // 把账号永久卡在占位符上（重启前不再重试）。
        if self.profile_resolution_attempted.lock().contains(&ctx.id) {
            return Ok(());
        }
        match self
            .token_manager
            .resolve_profile_arn_for(ctx.id, &ctx.token)
            .await
        {
            Ok(Some(arn)) => {
                ctx.credentials.profile_arn = Some(arn);
                self.profile_resolution_attempted.lock().insert(ctx.id);
            }
            Ok(None) => {
                // 上游确认该账号无 Enterprise profile（纯 BuilderID 等）：标记已尝试，
                // 后续请求回退到占位符逻辑，不再重复查询。
                self.profile_resolution_attempted.lock().insert(ctx.id);
            }
            Err(e) => {
                if is_rate_limit_error(&e) {
                    return Err(e);
                }
                // 网络/瞬态错误：不标记，下次请求再试；本次按原 profileArn 继续
                tracing::warn!(
                    "凭据 #{} 解析真实 profileArn 失败（按原 profileArn 继续）: {}",
                    ctx.id,
                    e
                );
            }
        }
        Ok(())
    }

    /// 发送非流式 API 请求
    ///
    /// 支持多凭据故障转移（见 [`Self::call_api_with_retry`]）。
    /// `sink` 可选，用于逐跳上报链路追踪。
    pub async fn call_api(
        &self,
        request_body: &str,
        sink: Option<&dyn TraceSink>,
        group: Option<&str>,
    ) -> anyhow::Result<KiroCallResult> {
        self.call_api_with_retry(request_body, false, sink, group)
            .await
    }

    /// 发送流式 API 请求
    pub async fn call_api_stream(
        &self,
        request_body: &str,
        sink: Option<&dyn TraceSink>,
        group: Option<&str>,
    ) -> anyhow::Result<KiroCallResult> {
        self.call_api_with_retry(request_body, true, sink, group)
            .await
    }

    /// 发送 MCP API 请求（WebSearch 等工具调用）
    pub async fn call_mcp(
        &self,
        request_body: &str,
        group: Option<&str>,
    ) -> anyhow::Result<KiroCallResult> {
        let result = self.call_mcp_with_retry(request_body, None, group).await?;
        self.token_manager
            .report_success_for_request(result.credential_id, None);
        Ok(KiroCallResult {
            response: result.response,
            credential_id: result.credential_id,
            cost_meter: None,
            _in_flight: result.in_flight,
        })
    }

    /// 发送 MCP API 请求，并在响应正文通过调用方校验后提交最终 trace attempt。
    pub(crate) async fn call_mcp_with_trace<T>(
        &self,
        request_body: &str,
        sink: &dyn TraceSink,
        group: Option<&str>,
        validate: fn(&str) -> anyhow::Result<T>,
        is_benign_error: fn(&anyhow::Error) -> bool,
    ) -> anyhow::Result<T> {
        let result = self
            .call_mcp_with_retry(request_body, Some(sink), group)
            .await?;
        let _in_flight = result.in_flight;
        let status = result.response.status().as_u16();
        let body = match result.response.text().await {
            Ok(body) => body,
            Err(e) => {
                Self::emit_attempt(
                    Some(sink),
                    result.attempt,
                    result.credential_id,
                    result.endpoint,
                    Some(status),
                    outcome::NETWORK_ERROR,
                    Some(&e.to_string()),
                    result.started_at,
                );
                return Err(e.into());
            }
        };

        let validation = validate(&body);
        let validation_outcome = Self::mcp_validation_outcome(&validation, is_benign_error);
        let error = validation
            .as_ref()
            .err()
            .filter(|_| validation_outcome != outcome::SUCCESS)
            .map(|e| format!("{}: {}", e, body));
        Self::emit_attempt(
            Some(sink),
            result.attempt,
            result.credential_id,
            result.endpoint,
            Some(status),
            validation_outcome,
            error.as_deref(),
            result.started_at,
        );
        if validation_outcome == outcome::SUCCESS {
            self.token_manager
                .report_success_for_request(result.credential_id, None);
        }
        validation
    }

    fn mcp_validation_outcome<T>(
        validation: &anyhow::Result<T>,
        is_benign_error: fn(&anyhow::Error) -> bool,
    ) -> &'static str {
        match validation {
            Ok(_) => outcome::SUCCESS,
            Err(error) if is_benign_error(error) => outcome::SUCCESS,
            Err(_) => outcome::UNKNOWN,
        }
    }

    /// 内部方法：带重试逻辑的 MCP API 调用
    async fn call_mcp_with_retry(
        &self,
        request_body: &str,
        sink: Option<&dyn TraceSink>,
        group: Option<&str>,
    ) -> anyhow::Result<McpCallResult> {
        let total_credentials = self.token_manager.total_count_in_group(group).max(1);
        let max_retries_per_credential = self.token_manager.get_max_retries_per_credential();
        let max_retries = (total_credentials * max_retries_per_credential)
            .min(self.token_manager.get_max_total_retries());
        let mut last_error: Option<anyhow::Error> = None;
        let mut force_refreshed: HashSet<u64> = HashSet::new();
        let mut attempts_per_credential: HashMap<u64, usize> = HashMap::new();
        let mut sent_attempts_per_credential: HashMap<u64, usize> = HashMap::new();
        let mut invocation_ids: HashMap<u64, String> = HashMap::new();
        let mut exhausted: HashSet<u64> = HashSet::new();
        let mut retry_current_credential: Option<u64> = None;

        for attempt in 0..max_retries {
            let attempt_start = Instant::now();
            let mut selection_exclusions = exhausted.clone();
            if let Some(id) = retry_current_credential.take() {
                selection_exclusions.extend(
                    self.token_manager
                        .snapshot()
                        .entries
                        .iter()
                        .filter(|entry| entry.id != id)
                        .map(|entry| entry.id),
                );
            }
            // MCP 调用不涉及模型选择，但必须遵守客户端 Key 的凭据分组隔离。
            let mut ctx = match self
                .token_manager
                .acquire_context_excluding(None, group, &selection_exclusions)
                .await
            {
                Ok(c) => c,
                Err(e) => {
                    if is_rate_limit_error(&e) {
                        let kind = if is_local_rate_limit(&e) {
                            outcome::LOCAL_RATE_LIMITED
                        } else {
                            outcome::TRANSIENT
                        };
                        Self::emit_attempt(
                            sink,
                            attempt,
                            0,
                            "",
                            None,
                            kind,
                            Some(&e.to_string()),
                            attempt_start,
                        );
                        return Err(e);
                    }
                    if e.is::<NoAvailableCredentialsError>() {
                        return Err(e);
                    }
                    // Preserve the prior upstream 429 as the terminal trace attempt. A
                    // concurrent selection failure has no credential to attribute.
                    if let Some(rate_limit) = take_rate_limit_error(&mut last_error) {
                        return Err(rate_limit);
                    }
                    if !exhausted.is_empty() && last_error.is_some() {
                        break;
                    }
                    last_error = Some(e);
                    continue;
                }
            };

            // Pure MCP routes (including Web Search) require the same Enterprise / IdC
            // profileArn resolution as regular model calls.
            if let Err(e) = self.ensure_profile_arn(&mut ctx).await {
                Self::emit_attempt(
                    sink,
                    attempt,
                    ctx.id,
                    "",
                    None,
                    outcome::TRANSIENT,
                    Some(&e.to_string()),
                    attempt_start,
                );
                return Err(e);
            }

            let config = self.token_manager.config();
            let machine_id = machine_id::generate_from_credentials(&ctx.credentials, config);
            let credential_attempt = sent_attempts_per_credential
                .get(&ctx.id)
                .copied()
                .unwrap_or(0)
                + 1;
            sent_attempts_per_credential.insert(ctx.id, credential_attempt);

            let endpoint = match self.endpoint_for(&ctx.credentials) {
                Ok(e) => e,
                Err(e) => {
                    Self::emit_attempt(
                        sink,
                        attempt,
                        ctx.id,
                        "",
                        None,
                        outcome::UNKNOWN,
                        Some(&e.to_string()),
                        attempt_start,
                    );
                    last_error = Some(e);
                    // endpoint 解析失败：记为失败，换下一张凭据
                    self.token_manager
                        .report_failure_for_request(ctx.id, None, group);
                    Self::note_credential_attempt(
                        &mut attempts_per_credential,
                        &mut exhausted,
                        ctx.id,
                        max_retries_per_credential,
                    );
                    continue;
                }
            };
            let endpoint_name = endpoint.name();
            let invocation_id = invocation_ids
                .entry(ctx.id)
                .or_insert_with(|| uuid::Uuid::new_v4().to_string())
                .clone();

            let mut rctx = RequestContext {
                credentials: &ctx.credentials,
                token: &ctx.token,
                machine_id: &machine_id,
                config,
                api_domain: self.token_manager.api_domain(),
                body_len: request_body.len(),
                invocation_id: &invocation_id,
                attempt: credential_attempt,
                max_attempts: max_retries_per_credential,
                has_conversation_history: false,
            };

            let url = endpoint.mcp_url(&rctx);
            let body = endpoint.transform_mcp_body(request_body, &rctx);
            rctx.body_len = body.len();

            let client = match self.client_for(&ctx.credentials) {
                Ok(client) => client,
                Err(e) => {
                    Self::emit_attempt(
                        sink,
                        attempt,
                        ctx.id,
                        endpoint_name,
                        None,
                        outcome::NETWORK_ERROR,
                        Some(&e.to_string()),
                        attempt_start,
                    );
                    return Err(e);
                }
            };
            let mut base = client.post(&url).body(body);
            if endpoint_name == "ide" {
                base = crate::kiro::endpoint::ide::add_mcp_profile(base, &rctx);
            }
            let base = base.header("content-type", endpoint.content_type());
            let request = endpoint.decorate_mcp(base, &rctx).build();

            let cost_meter = if let Some(store) = &self.cost_store {
                Some(
                    store
                        .start_call(
                            ctx.id,
                            "web_search",
                            endpoint_name,
                            attempt,
                            "mcp",
                            sink.and_then(TraceSink::request_id),
                        )
                        .await,
                )
            } else {
                None
            };
            let response = match request {
                Ok(mut request) => {
                    if endpoint_name == "ide" && rctx.config.upstream_total_timeout_secs > 0 {
                        *request.timeout_mut() = Some(Duration::from_secs(
                            rctx.config.upstream_total_timeout_secs,
                        ));
                    }
                    if endpoint_name == "ide" {
                        self.execute_ide(request, &ctx.credentials).await
                    } else {
                        client.execute(request).await.map_err(anyhow::Error::from)
                    }
                }
                Err(error) => Err(error.into()),
            };
            if let Some(meter) = cost_meter {
                meter.finish("metering_unavailable").await;
            }
            let response = match response {
                Ok(resp) => resp,
                Err(e) => {
                    tracing::warn!(
                        "MCP 请求发送失败（尝试 {}/{}）: {}",
                        attempt + 1,
                        max_retries,
                        e
                    );
                    Self::emit_attempt(
                        sink,
                        attempt,
                        ctx.id,
                        endpoint_name,
                        None,
                        outcome::NETWORK_ERROR,
                        Some(&e.to_string()),
                        attempt_start,
                    );
                    // 凭据专属代理故障时，跳过该凭据换下一个。
                    let has_own_proxy = ctx
                        .credentials
                        .proxy_url
                        .as_deref()
                        .is_some_and(|u| !u.trim().is_empty());
                    if has_own_proxy {
                        tracing::warn!("凭据 #{} 有专属代理且 MCP 请求失败，跳过该凭据", ctx.id);
                        self.token_manager
                            .report_failure_for_request(ctx.id, None, group);
                    }
                    last_error = Some(e);
                    let exhausted_current = Self::note_credential_attempt(
                        &mut attempts_per_credential,
                        &mut exhausted,
                        ctx.id,
                        max_retries_per_credential,
                    );
                    if !has_own_proxy {
                        if exhausted_current {
                            break;
                        }
                        retry_current_credential = Some(ctx.id);
                    }
                    if attempt + 1 < max_retries {
                        sleep(Self::retry_delay(attempt)).await;
                    }
                    continue;
                }
            };

            let status = response.status();
            let rate_limit_error = (status.as_u16() == 429)
                .then(|| UpstreamRateLimitError::from_headers(response.headers()));

            // 成功响应
            if status.is_success() {
                return Ok(McpCallResult {
                    response,
                    in_flight: ctx._in_flight.clone(),
                    credential_id: ctx.id,
                    endpoint: endpoint_name,
                    attempt,
                    started_at: attempt_start,
                });
            }

            // 失败响应
            let body = response.text().await.unwrap_or_default();

            // 上游额度耗尽可能返回 400 或 402，以结构化 reason 为准。
            if matches!(status.as_u16(), 400 | 402) && endpoint.is_monthly_request_limit(&body) {
                Self::emit_attempt(
                    sink,
                    attempt,
                    ctx.id,
                    endpoint_name,
                    Some(status.as_u16()),
                    outcome::QUOTA_EXHAUSTED,
                    Some(&body),
                    attempt_start,
                );
                let has_available = self
                    .token_manager
                    .report_quota_exhausted_for_request(ctx.id, None, group);
                if !has_available {
                    return Err(NoAvailableCredentialsError::new(format!(
                        "MCP 请求失败（所有凭据已用尽）: {} {}",
                        status, body
                    ))
                    .into());
                }
                last_error = Some(anyhow::anyhow!("MCP 请求失败: {} {}", status, body));
                continue;
            }

            // 400 Bad Request
            if status.as_u16() == 400 {
                Self::emit_attempt(
                    sink,
                    attempt,
                    ctx.id,
                    endpoint_name,
                    Some(status.as_u16()),
                    outcome::BAD_REQUEST,
                    Some(&body),
                    attempt_start,
                );
                anyhow::bail!("MCP 请求失败: {} {}", status, body);
            }

            // 账号封禁检测（不限状态码，优先于 401/403/429 分支）
            // 内置检测：JSON reason=TEMPORARILY_SUSPENDED / 文案交叉匹配
            // 自定义检测：suspended_ban_keywords 中任一关键词命中
            if self.token_manager.get_suspended_detection_enabled()
                && (endpoint.is_account_suspended(&body)
                    || self.token_manager.matches_suspended_ban_keywords(&body))
            {
                Self::emit_attempt(
                    sink,
                    attempt,
                    ctx.id,
                    endpoint_name,
                    Some(status.as_u16()),
                    outcome::ACCOUNT_SUSPENDED,
                    Some(&body),
                    attempt_start,
                );
                let has_available = self
                    .token_manager
                    .report_suspended_for_request(ctx.id, None, group);
                if !has_available {
                    return Err(NoAvailableCredentialsError::new(format!(
                        "MCP 请求失败（所有凭据已用尽）: {} {}",
                        status, body
                    ))
                    .into());
                }
                last_error = Some(anyhow::anyhow!(
                    "MCP 请求失败（账号封禁）: {} {}",
                    status,
                    body
                ));
                continue;
            }

            // 401/403 凭据问题
            if matches!(status.as_u16(), 401 | 403) {
                Self::emit_attempt(
                    sink,
                    attempt,
                    ctx.id,
                    endpoint_name,
                    Some(status.as_u16()),
                    outcome::AUTH_FAILED,
                    Some(&body),
                    attempt_start,
                );

                // token 被上游失效：先尝试 force-refresh，每凭据仅一次机会
                if endpoint.is_bearer_token_invalid(&body) && !force_refreshed.contains(&ctx.id) {
                    force_refreshed.insert(ctx.id);
                    tracing::info!("凭据 #{} token 疑似被上游失效，尝试强制刷新", ctx.id);
                    if Self::handle_force_refresh_result(
                        self.token_manager.force_refresh_token_for(ctx.id).await,
                    )? {
                        tracing::info!("凭据 #{} token 强制刷新成功，重试请求", ctx.id);
                        continue;
                    }
                    tracing::warn!("凭据 #{} token 强制刷新失败，计入失败", ctx.id);
                }

                let has_available = self
                    .token_manager
                    .report_failure_for_request(ctx.id, None, group);
                if !has_available {
                    return Err(NoAvailableCredentialsError::new(format!(
                        "MCP 请求失败（所有凭据已用尽）: {} {}",
                        status, body
                    ))
                    .into());
                }
                Self::note_credential_attempt(
                    &mut attempts_per_credential,
                    &mut exhausted,
                    ctx.id,
                    max_retries_per_credential,
                );
                last_error = Some(anyhow::anyhow!("MCP 请求失败: {} {}", status, body));
                continue;
            }

            // 429 账号级限流：冷却当前凭据并故障转移到其它可用账号。
            // 与模型 API 路径一致，仅处理账号级限流；容量类 429 走下方瞬态重试。
            if status.as_u16() == 429
                && self.token_manager.get_account_throttle_failover()
                && endpoint.is_account_rate_limited(&body)
            {
                let min_hits = self.token_manager.get_account_throttle_min_hits();
                let hit_window = std::time::Duration::from_secs(
                    self.token_manager
                        .get_account_throttle_hit_window_secs()
                        .max(1),
                );
                let (hits, should_cool) = self
                    .token_manager
                    .record_account_throttle_hit(ctx.id, hit_window, min_hits);
                if !should_cool {
                    let delay_ms = self.token_manager.get_account_throttle_retry_delay_ms();
                    tracing::warn!(
                        "MCP 请求失败（账号级限流，凭据 #{} 第 {}/{} 次命中，未达冷却阈值，退避 {}ms 后重试，尝试 {}/{}）: {}",
                        ctx.id,
                        hits,
                        min_hits,
                        delay_ms,
                        attempt + 1,
                        max_retries,
                        body
                    );
                    Self::emit_attempt(
                        sink,
                        attempt,
                        ctx.id,
                        endpoint_name,
                        Some(429),
                        outcome::ACCOUNT_THROTTLED,
                        Some(&body),
                        attempt_start,
                    );
                    let exhausted_current = Self::note_credential_attempt(
                        &mut attempts_per_credential,
                        &mut exhausted,
                        ctx.id,
                        max_retries_per_credential,
                    );
                    if !exhausted_current {
                        retry_current_credential = Some(ctx.id);
                    }
                    if delay_ms > 0 && attempt + 1 < max_retries {
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    }
                    last_error = Some(
                        rate_limit_error
                            .unwrap_or_else(|| UpstreamRateLimitError::new(None))
                            .into(),
                    );
                    continue;
                }
                let cooldown_secs = self
                    .token_manager
                    .get_account_throttle_cooldown_secs()
                    .max(1);
                let cooldown = std::time::Duration::from_secs(cooldown_secs);
                tracing::warn!(
                    "MCP 请求失败（账号级限流，凭据 #{} 累计 {} 次命中，冷却 {}s 并切换，尝试 {}/{}）: {}",
                    ctx.id,
                    hits,
                    cooldown_secs,
                    attempt + 1,
                    max_retries,
                    body
                );
                let remaining = self
                    .token_manager
                    .report_account_throttled_for_request(ctx.id, cooldown, None, group);
                Self::emit_attempt(
                    sink,
                    attempt,
                    ctx.id,
                    endpoint_name,
                    Some(429),
                    outcome::ACCOUNT_THROTTLED,
                    Some(&body),
                    attempt_start,
                );
                let rate_limit_error =
                    account_rate_limit_with_fallback(rate_limit_error, cooldown_secs);
                if remaining == 0 {
                    return Err(rate_limit_error.into());
                }
                last_error = Some(rate_limit_error.into());
                continue;
            }

            // 瞬态错误
            if matches!(status.as_u16(), 408 | 429) || status.is_server_error() {
                tracing::warn!(
                    "MCP 请求失败（上游瞬态错误，尝试 {}/{}）: {} {}",
                    attempt + 1,
                    max_retries,
                    status,
                    body
                );

                let upstream_demands_wait = rate_limit_error
                    .as_ref()
                    .is_some_and(|error| !error.should_retry_locally());

                last_error = if let Some(rate_limit) = rate_limit_error {
                    Some(rate_limit.into())
                } else {
                    Some(anyhow::anyhow!("MCP 请求失败: {} {}", status, body))
                };

                if upstream_demands_wait {
                    exhausted.insert(ctx.id);
                    attempts_per_credential.insert(ctx.id, max_retries_per_credential);
                    continue;
                }

                let switched = Self::note_credential_attempt(
                    &mut attempts_per_credential,
                    &mut exhausted,
                    ctx.id,
                    max_retries_per_credential,
                );
                if status.as_u16() != 429 {
                    if switched {
                        break;
                    }
                    retry_current_credential = Some(ctx.id);
                }

                if attempt + 1 < max_retries {
                    // 429 限流用更长退避；408/5xx 与"已决定换号"仍用通用快速退避
                    let delay = if status.as_u16() == 429 && !switched {
                        Self::retry_delay_throttle(attempt)
                    } else {
                        Self::retry_delay(attempt)
                    };
                    sleep(delay).await;
                }
                continue;
            }

            // 其他 4xx
            if status.is_client_error() {
                Self::emit_attempt(
                    sink,
                    attempt,
                    ctx.id,
                    endpoint_name,
                    Some(status.as_u16()),
                    outcome::BAD_REQUEST,
                    Some(&body),
                    attempt_start,
                );
                anyhow::bail!("MCP 请求失败: {} {}", status, body);
            }

            // 兜底
            Self::emit_attempt(
                sink,
                attempt,
                ctx.id,
                endpoint_name,
                Some(status.as_u16()),
                outcome::UNKNOWN,
                Some(&body),
                attempt_start,
            );
            last_error = Some(anyhow::anyhow!("MCP 请求失败: {} {}", status, body));
            Self::note_credential_attempt(
                &mut attempts_per_credential,
                &mut exhausted,
                ctx.id,
                max_retries_per_credential,
            );
            if attempt + 1 < max_retries {
                sleep(Self::retry_delay(attempt)).await;
            }
        }

        Err(last_error.unwrap_or_else(|| {
            anyhow::anyhow!("MCP 请求失败：已达到最大重试次数（{}次）", max_retries)
        }))
    }

    /// 内部方法：带重试逻辑的 API 调用
    ///
    /// 重试策略（次数取自运行时配置，Admin API 可在线修改）：
    /// - 单个凭据在**本次请求内**最多尝试 `Config::max_retries_per_credential` 次
    ///   （默认 3）；用尽后该凭据被移出本次请求的候选集合，选择器的 `min(priority)`
    ///   自然落到下一优先级层，实现"高优先级层撞满配额后降级"。
    ///   该排除只作用于本次请求，不改写全局可用性 —— 瞬态 429/5xx 仍不会禁用凭据。
    /// - 总重试次数 = min(分组内账号数 × 每凭据重试次数, `Config::max_total_retries`)（默认上限 4）
    ///
    /// 注意：要让流量真正降到下一优先级层，总上限必须留出余量。最坏情况下需要
    /// `最高优先级层账号数 × 每凭据次数 + 1` 次预算，否则预算会在最高层内耗尽。
    async fn call_api_with_retry(
        &self,
        request_body: &str,
        is_stream: bool,
        sink: Option<&dyn TraceSink>,
        group: Option<&str>,
    ) -> anyhow::Result<KiroCallResult> {
        // 重试预算按当前请求所属分组的账号数计算，避免小分组按全局账号数获得过多无效重试
        let total_credentials = self.token_manager.total_count_in_group(group).max(1);
        let max_retries_per_credential = self.token_manager.get_max_retries_per_credential();
        let max_retries = (total_credentials * max_retries_per_credential)
            .min(self.token_manager.get_max_total_retries());
        let mut last_error: Option<anyhow::Error> = None;
        let mut force_refreshed: HashSet<u64> = HashSet::new();
        // 本次请求内每个凭据已消耗的尝试次数，以及已用尽配额被排除的凭据。
        let mut attempts_per_credential: HashMap<u64, usize> = HashMap::new();
        let mut sent_attempts_per_credential: HashMap<u64, usize> = HashMap::new();
        let mut invocation_ids: HashMap<u64, String> = HashMap::new();
        let mut exhausted: HashSet<u64> = HashSet::new();
        let mut retry_current_credential: Option<u64> = None;
        let api_type = if is_stream { "流式" } else { "非流式" };
        // Keep the canonical body: endpoint-specific transformations must run again
        // after stripping history, especially if a later attempt selects another endpoint.
        let mut effective_body: Cow<'_, str> = Cow::Borrowed(request_body);
        let mut stripped_reasoning = false;

        // 尝试从请求体中提取模型信息
        let (model, session_id) = Self::extract_routing_hints(request_body);
        let request_time = chrono::Local::now().fixed_offset();

        for attempt in 0..max_retries {
            let attempt_start = Instant::now();
            // Capacity failures retry the same account. Include all other accounts in
            // the request-local exclusions while still applying RPM/model/group checks.
            let mut selection_exclusions = exhausted.clone();
            if let Some(id) = retry_current_credential.take() {
                selection_exclusions.extend(
                    self.token_manager
                        .snapshot()
                        .entries
                        .iter()
                        .filter(|e| e.id != id)
                        .map(|e| e.id),
                );
            }
            // 获取调用上下文（绑定 index、credentials、token）
            let mut ctx = match self
                .token_manager
                .acquire_context_routed_excluding(
                    model.as_deref(),
                    group,
                    session_id.as_deref(),
                    &selection_exclusions,
                )
                .await
            {
                Ok((c, route)) => {
                    // 只在首次选号时计入命中率并上报 trace；重试轮次的判定受本请求内
                    // 刚发生的失败影响，不代表会话层面的粘性效果。
                    if attempt == 0 {
                        self.token_manager.record_route(&route);
                        if let Some(sink) = sink {
                            sink.on_route(TraceRoute {
                                session_id: session_id.clone(),
                                sticky_outcome: route.sticky_outcome.as_str(),
                                previous_credential_id: route.previous_credential_id,
                            });
                        }
                    }
                    c
                }
                Err(e) => {
                    if is_rate_limit_error(&e) {
                        // 选号阶段的限流：本地 RPM 打满时没有请求发到上游，单独归类；
                        // 其余（如 Token 刷新被上游 429）仍按瞬态错误记。
                        let kind = if is_local_rate_limit(&e) {
                            outcome::LOCAL_RATE_LIMITED
                        } else {
                            outcome::TRANSIENT
                        };
                        Self::emit_attempt(
                            sink,
                            attempt,
                            0,
                            "",
                            None,
                            kind,
                            Some(&e.to_string()),
                            attempt_start,
                        );
                        return Err(e);
                    }
                    if e.is::<NoAvailableCredentialsError>() {
                        return Err(e);
                    }
                    if let Some(rate_limit) = take_rate_limit_error(&mut last_error) {
                        return Err(rate_limit);
                    }
                    // 候选已被本次请求全部排除：继续循环只会重复同一个失败，
                    // 直接结束并返回真正的上游错误（而非"无凭据可用"的次生错误）。
                    if !exhausted.is_empty() && last_error.is_some() {
                        break;
                    }
                    last_error = Some(e);
                    continue;
                }
            };

            // 确保 Enterprise / IdC 账号的真实 profileArn 已解析（流式端点强制要求）
            if let Err(e) = self.ensure_profile_arn(&mut ctx).await {
                Self::emit_attempt(
                    sink,
                    attempt,
                    ctx.id,
                    "",
                    None,
                    outcome::TRANSIENT,
                    Some(&e.to_string()),
                    attempt_start,
                );
                return Err(e);
            }

            let config = self.token_manager.config();
            let machine_id = machine_id::generate_from_credentials(&ctx.credentials, config);
            let credential_attempt = sent_attempts_per_credential
                .get(&ctx.id)
                .copied()
                .unwrap_or(0)
                + 1;
            sent_attempts_per_credential.insert(ctx.id, credential_attempt);

            let endpoint = match self.endpoint_for(&ctx.credentials) {
                Ok(e) => e,
                Err(e) => {
                    Self::emit_attempt(
                        sink,
                        attempt,
                        ctx.id,
                        "",
                        None,
                        outcome::UNKNOWN,
                        Some(&e.to_string()),
                        attempt_start,
                    );
                    last_error = Some(e);
                    self.token_manager
                        .report_failure_for_request(ctx.id, model.as_deref(), group);
                    Self::note_credential_attempt(
                        &mut attempts_per_credential,
                        &mut exhausted,
                        ctx.id,
                        max_retries_per_credential,
                    );
                    continue;
                }
            };
            let endpoint_name = endpoint.name();
            let invocation_id = invocation_ids
                .entry(ctx.id)
                .or_insert_with(|| uuid::Uuid::new_v4().to_string())
                .clone();

            let mut rctx = RequestContext {
                credentials: &ctx.credentials,
                token: &ctx.token,
                machine_id: &machine_id,
                config,
                api_domain: self.token_manager.api_domain(),
                body_len: 0,
                invocation_id: &invocation_id,
                attempt: credential_attempt,
                max_attempts: max_retries_per_credential,
                has_conversation_history: false,
            };

            let upstream_body = match endpoint_name {
                "cli" => self.prepare_cli_request_at(
                    ctx.id,
                    &effective_body,
                    sink.and_then(TraceSink::request_id),
                    request_time,
                ),
                "ide" => self.prepare_ide_request(ctx.id, &effective_body),
                _ => effective_body.to_string(),
            };
            rctx.has_conversation_history = has_conversation_history(&upstream_body);
            let use_response_api = endpoint_name == "ide"
                && self
                    .response_api_enabled(&ctx.credentials, &ctx.token, &machine_id)
                    .await?;
            let response_request = if use_response_api {
                match crate::kiro::response_api::convert_request(&upstream_body, &rctx) {
                    Ok(body) => Some((
                        crate::kiro::response_api::request_url(&rctx.runtime_host()),
                        body,
                    )),
                    Err(error) => {
                        return Err(error.context("构造 Responses 请求失败"));
                    }
                }
            } else {
                None
            };
            let use_response_api = response_request.is_some();
            let (url, body) = if let Some((url, body)) = response_request {
                (url, body)
            } else {
                let url = endpoint.api_url(&rctx);
                let body = endpoint.transform_api_body(&upstream_body, &rctx);
                (url, body)
            };
            rctx.body_len = body.len();

            tracing::debug!(
                endpoint = endpoint.name(),
                response_api = use_response_api,
                url,
                body_len = body.len(),
                "上游请求已构建"
            );

            // 一次尝试使用同一个 Client；热更新在下一次请求或重试时生效。
            let client = self.client_for(&ctx.credentials)?;
            let content_type = if use_response_api {
                "application/json"
            } else {
                endpoint.content_type()
            };
            let base = client
                .post(&url)
                .body(body)
                .header("content-type", content_type);
            let request = if use_response_api {
                crate::kiro::response_api::decorate_request(base, &rctx)
            } else {
                endpoint.decorate_api(base, &rctx)
            };

            // 打印实际发送的请求头（RUST_LOG=debug 时输出，便于排查问题）
            let mut request = request
                .build()
                .map_err(|e| anyhow::anyhow!("构建请求失败: {}", e))?;
            if endpoint_name == "ide" && rctx.config.upstream_total_timeout_secs > 0 {
                *request.timeout_mut() = Some(Duration::from_secs(
                    rctx.config.upstream_total_timeout_secs,
                ));
            }
            if tracing::enabled!(tracing::Level::DEBUG) {
                let header_names = request
                    .headers()
                    .keys()
                    .map(|name| name.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                tracing::debug!(header_names, "上游请求头名称");
            }
            let cost_meter = if let Some(store) = &self.cost_store {
                let kind = if sink.is_some() { "api" } else { "admin_test" };
                Some(
                    store
                        .start_call(
                            ctx.id,
                            model.as_deref().unwrap_or(""),
                            endpoint_name,
                            attempt,
                            kind,
                            sink.and_then(TraceSink::request_id),
                        )
                        .await,
                )
            } else {
                None
            };
            let result = if endpoint_name == "ide" {
                self.execute_ide(request, &ctx.credentials).await
            } else {
                client.execute(request).await.map_err(anyhow::Error::from)
            };
            let response = match result {
                Ok(resp) => resp,
                Err(e) => {
                    if let Some(meter) = cost_meter {
                        meter.finish("network_error").await;
                    }
                    tracing::warn!(
                        "API 请求发送失败（尝试 {}/{}）: {}",
                        attempt + 1,
                        max_retries,
                        e
                    );
                    Self::emit_attempt(
                        sink,
                        attempt,
                        ctx.id,
                        endpoint_name,
                        None,
                        outcome::NETWORK_ERROR,
                        Some(&e.to_string()),
                        attempt_start,
                    );
                    if Self::is_timeout_error(&e) {
                        return Err(UpstreamTimeoutError { source: e }.into());
                    }
                    // A dedicated proxy failure excludes this credential only for this
                    // request; transient network failures must not disable the account.
                    let has_own_proxy = ctx
                        .credentials
                        .proxy_url
                        .as_deref()
                        .is_some_and(|url| !url.trim().is_empty());
                    if has_own_proxy {
                        exhausted.insert(ctx.id);
                    }
                    last_error = Some(e);
                    let exhausted_current = Self::note_credential_attempt(
                        &mut attempts_per_credential,
                        &mut exhausted,
                        ctx.id,
                        max_retries_per_credential,
                    );
                    if !has_own_proxy {
                        if exhausted_current {
                            break;
                        }
                        retry_current_credential = Some(ctx.id);
                    }
                    if attempt + 1 < max_retries {
                        sleep(Self::retry_delay(attempt)).await;
                    }
                    continue;
                }
            };

            let response = if use_response_api && response.status().is_success() {
                crate::kiro::response_api::response_to_event_stream(response)
            } else {
                response
            };
            let status = response.status();
            let rate_limit_error = (status.as_u16() == 429)
                .then(|| UpstreamRateLimitError::from_headers(response.headers()));

            // 成功响应
            if status.is_success() {
                Self::emit_attempt(
                    sink,
                    attempt,
                    ctx.id,
                    endpoint_name,
                    Some(status.as_u16()),
                    outcome::SUCCESS,
                    None,
                    attempt_start,
                );
                self.token_manager
                    .report_success_for_request(ctx.id, model.as_deref());
                if let Some(session) = session_id.as_deref() {
                    self.token_manager.bind_session(session, ctx.id);
                }
                if let Some(source) = session_id.as_deref()
                    && let Some(server_id) = response
                        .headers()
                        .get("x-amzn-kiro-conversation-id")
                        .and_then(|value| value.to_str().ok())
                {
                    self.record_server_conversation_id(ctx.id, source, server_id);
                }
                return Ok(KiroCallResult {
                    response,
                    credential_id: ctx.id,
                    cost_meter,
                    _in_flight: ctx._in_flight.clone(),
                });
            }

            if let Some(meter) = cost_meter {
                meter.finish("http_error").await;
            }
            let retry_after = UpstreamRateLimitError::from_headers(response.headers());
            // 失败响应：读取 body 用于日志/错误信息
            let body = match response.text().await {
                Ok(body) => body,
                Err(error) => {
                    Self::emit_attempt(
                        sink,
                        attempt,
                        ctx.id,
                        endpoint_name,
                        Some(status.as_u16()),
                        outcome::NETWORK_ERROR,
                        Some(&error.to_string()),
                        attempt_start,
                    );
                    if error.is_timeout() {
                        return Err(UpstreamTimeoutError { source: error.into() }.into());
                    }
                    return Err(error.into());
                }
            };
            let body = if use_response_api {
                crate::kiro::response_api::normalize_error_body(&body)
            } else {
                body
            };

            if status.is_server_error()
                && serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("reason")
                            .and_then(|v| v.as_str())
                            .map(str::to_owned)
                    })
                    .as_deref()
                    == Some("MODEL_TEMPORARILY_UNAVAILABLE")
            {
                Self::emit_attempt(
                    sink,
                    attempt,
                    ctx.id,
                    endpoint_name,
                    Some(status.as_u16()),
                    outcome::TRANSIENT,
                    Some(&body),
                    attempt_start,
                );
                // 只让本次请求失败，不做模型级全局冷却：过载通常只落在个别账号/节点上，
                // 全局冷却会把一次过载放大成冷却期内该模型的所有请求都直接 503。
                let delay = retry_after.retry_after().unwrap_or("5").to_string();
                return Err(UpstreamModelUnavailableError { retry_after: delay }.into());
            }

            // 上游额度耗尽可能返回 400 或 402：按错误内容禁用凭据并故障转移。
            if matches!(status.as_u16(), 400 | 402) && endpoint.is_monthly_request_limit(&body) {
                tracing::warn!(
                    "API 请求失败（额度已用尽，禁用凭据并切换，尝试 {}/{}）: {} {}",
                    attempt + 1,
                    max_retries,
                    status,
                    body
                );
                Self::emit_attempt(
                    sink,
                    attempt,
                    ctx.id,
                    endpoint_name,
                    Some(status.as_u16()),
                    outcome::QUOTA_EXHAUSTED,
                    Some(&body),
                    attempt_start,
                );

                let has_available = self.token_manager.report_quota_exhausted_for_request(
                    ctx.id,
                    model.as_deref(),
                    group,
                );
                if !has_available {
                    return Err(NoAvailableCredentialsError::new(format!(
                        "{} API 请求失败（所有凭据已用尽）: {} {}",
                        api_type, status, body
                    ))
                    .into());
                }

                last_error = Some(anyhow::anyhow!(
                    "{} API 请求失败: {} {}",
                    api_type,
                    status,
                    body
                ));
                continue;
            }

            // 400 Bad Request - 请求问题，重试/切换凭据无意义
            if status.as_u16() == 400 {
                Self::emit_attempt(
                    sink,
                    attempt,
                    ctx.id,
                    endpoint_name,
                    Some(400),
                    outcome::BAD_REQUEST,
                    Some(&body),
                    attempt_start,
                );
                if body.contains("CONTENT_LENGTH_EXCEEDS_THRESHOLD") {
                    return Err(UpstreamContextOverflowError.into());
                }
                // Only a recognized history-signature failure can recover by removing
                // history reasoning. This is not a credential failure and must not
                // penalize the account. The retry consumes the existing attempt budget.
                if !stripped_reasoning
                    && attempt + 1 < max_retries
                    && is_thinking_signature_invalid(&body)
                    && let Some(stripped_body) = strip_history_reasoning_content(&effective_body)
                {
                    effective_body = Cow::Owned(stripped_body);
                    stripped_reasoning = true;
                    Self::note_credential_attempt(
                        &mut attempts_per_credential,
                        &mut exhausted,
                        ctx.id,
                        max_retries_per_credential,
                    );
                    last_error = Some(anyhow::anyhow!(
                        "{} API 请求失败: {} {}",
                        api_type,
                        status,
                        body
                    ));
                    tracing::warn!(
                        "上游拒绝历史思考签名，移除 history reasoningContent 后重试一次"
                    );
                    continue;
                }
                anyhow::bail!("{} API 请求失败: {} {}", api_type, status, body);
            }

            // 账号封禁检测（不限状态码，优先于 401/403/429 分支）
            if self.token_manager.get_suspended_detection_enabled()
                && (endpoint.is_account_suspended(&body)
                    || self.token_manager.matches_suspended_ban_keywords(&body))
            {
                tracing::error!(
                    "API 请求失败（账号被封禁，禁用凭据 #{} 并切换，尝试 {}/{}）: {} {}",
                    ctx.id,
                    attempt + 1,
                    max_retries,
                    status,
                    body
                );
                Self::emit_attempt(
                    sink,
                    attempt,
                    ctx.id,
                    endpoint_name,
                    Some(status.as_u16()),
                    outcome::ACCOUNT_SUSPENDED,
                    Some(&body),
                    attempt_start,
                );

                let has_available = self.token_manager.report_suspended_for_request(
                    ctx.id,
                    model.as_deref(),
                    group,
                );
                if !has_available {
                    return Err(NoAvailableCredentialsError::new(format!(
                        "{} API 请求失败（所有凭据已用尽）: {} {}",
                        api_type, status, body
                    ))
                    .into());
                }
                last_error = Some(anyhow::anyhow!(
                    "{} API 请求失败（账号封禁）: {} {}",
                    api_type,
                    status,
                    body
                ));
                continue;
            }

            // 401/403 - 更可能是凭据/权限问题：计入失败并允许故障转移
            if matches!(status.as_u16(), 401 | 403) {
                tracing::warn!(
                    "API 请求失败（可能为凭据错误，尝试 {}/{}）: {} {}",
                    attempt + 1,
                    max_retries,
                    status,
                    body
                );
                Self::emit_attempt(
                    sink,
                    attempt,
                    ctx.id,
                    endpoint_name,
                    Some(status.as_u16()),
                    outcome::AUTH_FAILED,
                    Some(&body),
                    attempt_start,
                );

                // token 被上游失效：先尝试 force-refresh，每凭据仅一次机会
                if endpoint.is_bearer_token_invalid(&body) && !force_refreshed.contains(&ctx.id) {
                    force_refreshed.insert(ctx.id);
                    tracing::info!("凭据 #{} token 疑似被上游失效，尝试强制刷新", ctx.id);
                    if Self::handle_force_refresh_result(
                        self.token_manager.force_refresh_token_for(ctx.id).await,
                    )? {
                        tracing::info!("凭据 #{} token 强制刷新成功，重试请求", ctx.id);
                        continue;
                    }
                    tracing::warn!("凭据 #{} token 强制刷新失败，计入失败", ctx.id);
                }

                let has_available =
                    self.token_manager
                        .report_failure_for_request(ctx.id, model.as_deref(), group);
                if !has_available {
                    return Err(NoAvailableCredentialsError::new(format!(
                        "{} API 请求失败（所有凭据已用尽）: {} {}",
                        api_type, status, body
                    ))
                    .into());
                }

                // 全局失败计数需要连续 3 次才禁用该凭据；本次请求内不必等到那时，
                // 用尽本请求配额就换号，避免预算耗在同一个鉴权失败的号上。
                Self::note_credential_attempt(
                    &mut attempts_per_credential,
                    &mut exhausted,
                    ctx.id,
                    max_retries_per_credential,
                );

                last_error = Some(anyhow::anyhow!(
                    "{} API 请求失败: {} {}",
                    api_type,
                    status,
                    body
                ));
                continue;
            }

            if status.as_u16() == 429 {
                let account_rate_limited = endpoint.is_account_rate_limited(&body);
                match model_api_429_action(
                    account_rate_limited,
                    self.token_manager.get_account_throttle_failover(),
                    self.token_manager.get_model_api_429_retry_enabled(),
                ) {
                    ModelApi429Action::Failover => {
                        let min_hits = self.token_manager.get_account_throttle_min_hits();
                        let hit_window = std::time::Duration::from_secs(
                            self.token_manager
                                .get_account_throttle_hit_window_secs()
                                .max(1),
                        );
                        let (hits, should_cool) = self
                            .token_manager
                            .record_account_throttle_hit(ctx.id, hit_window, min_hits);
                        if !should_cool {
                            let delay_ms = self.token_manager.get_account_throttle_retry_delay_ms();
                            tracing::warn!(
                                "API 请求失败（账号级限流，凭据 #{} 第 {}/{} 次命中，未达冷却阈值，退避 {}ms 后重试，尝试 {}/{}）: {}",
                                ctx.id,
                                hits,
                                min_hits,
                                delay_ms,
                                attempt + 1,
                                max_retries,
                                body
                            );
                            Self::emit_attempt(
                                sink,
                                attempt,
                                ctx.id,
                                endpoint_name,
                                Some(429),
                                outcome::ACCOUNT_THROTTLED,
                                Some(&body),
                                attempt_start,
                            );
                            let exhausted_current = Self::note_credential_attempt(
                                &mut attempts_per_credential,
                                &mut exhausted,
                                ctx.id,
                                max_retries_per_credential,
                            );
                            if !exhausted_current {
                                retry_current_credential = Some(ctx.id);
                            }
                            if delay_ms > 0 && attempt + 1 < max_retries {
                                tokio::time::sleep(std::time::Duration::from_millis(delay_ms))
                                    .await;
                            }
                            last_error = Some(
                                rate_limit_error
                                    .unwrap_or_else(|| UpstreamRateLimitError::new(None))
                                    .into(),
                            );
                            continue;
                        }
                        let cooldown_secs = self
                            .token_manager
                            .get_account_throttle_cooldown_secs()
                            .max(1);
                        let cooldown = std::time::Duration::from_secs(cooldown_secs);
                        tracing::warn!(
                            "API 请求失败（账号级限流，凭据 #{} 累计 {} 次命中，冷却 {}s 并切换，尝试 {}/{}）: {}",
                            ctx.id,
                            hits,
                            cooldown_secs,
                            attempt + 1,
                            max_retries,
                            body
                        );

                        let remaining = self.token_manager.report_account_throttled_for_request(
                            ctx.id,
                            cooldown,
                            model.as_deref(),
                            group,
                        );
                        Self::emit_attempt(
                            sink,
                            attempt,
                            ctx.id,
                            endpoint_name,
                            Some(429),
                            outcome::ACCOUNT_THROTTLED,
                            Some(&body),
                            attempt_start,
                        );
                        // Retry-After 约束的是刚被限流的账号；故障转移开启时仍可立即
                        // 尝试其它账号。若最终无账号可用，则把上游值或本地冷却时间
                        // 返回客户端。
                        let rate_limit_error =
                            account_rate_limit_with_fallback(rate_limit_error, cooldown_secs);
                        if remaining == 0 {
                            return Err(rate_limit_error.into());
                        }
                        last_error = Some(rate_limit_error.into());
                        continue;
                    }
                    ModelApi429Action::Return => {
                        let outcome = if account_rate_limited {
                            outcome::ACCOUNT_THROTTLED
                        } else {
                            outcome::TRANSIENT
                        };
                        let reason = if account_rate_limited {
                            "账号级限流但故障转移已关闭"
                        } else {
                            "普通 429 自动重试已关闭"
                        };
                        tracing::warn!(
                            "API 请求失败（{}，直接返回客户端）: {} {}",
                            reason,
                            status,
                            body
                        );
                        Self::emit_attempt(
                            sink,
                            attempt,
                            ctx.id,
                            endpoint_name,
                            Some(429),
                            outcome,
                            Some(&body),
                            attempt_start,
                        );
                        return Err(rate_limit_error
                            .unwrap_or_else(|| UpstreamRateLimitError::new(None))
                            .into());
                    }
                    ModelApi429Action::RetryCurrent => {}
                }
            }

            // 客户端请求格式错误（messages 数组违反协议）：根因在调用方，重试无意义
            // 上游常以 5xx 返回，必须在下方"瞬态错误重试"分支之前拦截，否则会被当作
            // 上游故障重试 max_retries 次，把一个坏请求放大成多次 503（503 风暴）。
            // 直接终止：不重试、不切换凭据、不计入凭据失败。
            if endpoint.is_client_validation_error(&body) {
                tracing::warn!(
                    "API 请求失败（客户端请求格式错误，不重试）: {} {}",
                    status,
                    body
                );
                Self::emit_attempt(
                    sink,
                    attempt,
                    ctx.id,
                    endpoint_name,
                    Some(status.as_u16()),
                    outcome::BAD_REQUEST,
                    Some(&body),
                    attempt_start,
                );
                anyhow::bail!("{} API 请求失败: {} {}", api_type, status, body);
            }

            // 524 / gateway timeout：上游边缘层超时，继续在本次请求内重试通常只会
            // 放大客户端等待时间和 Claude 端 Retrying 轮数；快速返回，让客户端下一次调用
            // 重新建连。
            if status.as_u16() == 524 || endpoint.is_gateway_timeout(&body) {
                tracing::warn!("API 请求失败（上游网关超时，不重试）: {} {}", status, body);
                Self::emit_attempt(
                    sink,
                    attempt,
                    ctx.id,
                    endpoint_name,
                    Some(status.as_u16()),
                    outcome::TRANSIENT,
                    Some(&body),
                    attempt_start,
                );
                anyhow::bail!("{} API 请求失败: {} {}", api_type, status, body);
            }

            // 走到这里的 429 是已允许自动重试的容量类错误；不禁用或切换凭据。
            // 408/5xx 固定当前凭据重试，用尽该账号预算后返回真实错误。
            if matches!(status.as_u16(), 408 | 429) || status.is_server_error() {
                tracing::warn!(
                    "API 请求失败（上游瞬态错误，尝试 {}/{}）: {} {}",
                    attempt + 1,
                    max_retries,
                    status,
                    body
                );
                Self::emit_attempt(
                    sink,
                    attempt,
                    ctx.id,
                    endpoint_name,
                    Some(status.as_u16()),
                    outcome::TRANSIENT,
                    Some(&body),
                    attempt_start,
                );

                if status.as_u16() == 429 {
                    retry_current_credential = Some(ctx.id);
                    let attempts = attempts_per_credential.entry(ctx.id).or_default();
                    *attempts += 1;
                    let error =
                        rate_limit_error.unwrap_or_else(|| UpstreamRateLimitError::new(None));
                    if !error.should_retry_locally() || *attempts >= max_retries_per_credential {
                        return Err(error.into());
                    }
                    last_error = Some(error.into());
                    if attempt + 1 < max_retries {
                        sleep(Self::retry_delay_throttle(attempt)).await;
                    }
                    continue;
                }
                // 上游给出明确 Retry-After：该账号在这段时间内不可能恢复，本次请求
                // 内不再重试它，直接消耗完配额换号。仍有其它候选时继续故障转移，
                // 没有候选时把带 Retry-After 的类型化错误交给客户端遵守。
                let upstream_demands_wait = rate_limit_error
                    .as_ref()
                    .is_some_and(|error| !error.should_retry_locally());

                last_error = if let Some(rate_limit) = rate_limit_error {
                    Some(rate_limit.into())
                } else {
                    Some(anyhow::anyhow!(
                        "{} API 请求失败: {} {}",
                        api_type,
                        status,
                        body
                    ))
                };

                if upstream_demands_wait {
                    exhausted.insert(ctx.id);
                    attempts_per_credential.insert(ctx.id, max_retries_per_credential);
                    tracing::info!(
                        "凭据 #{} 上游要求等待，本次请求内跳过该号并尝试下一候选",
                        ctx.id
                    );
                    continue;
                }

                let switched = Self::note_credential_attempt(
                    &mut attempts_per_credential,
                    &mut exhausted,
                    ctx.id,
                    max_retries_per_credential,
                );
                if status.as_u16() != 429 {
                    if switched {
                        break;
                    }
                    retry_current_credential = Some(ctx.id);
                }

                if attempt + 1 < max_retries {
                    // 429 限流用更长退避给账号配额恢复时间；408/5xx 仍用通用快速退避。
                    // 已决定换号时无需为旧号的配额等待，用通用快速退避即可。
                    let delay = if status.as_u16() == 429 && !switched {
                        Self::retry_delay_throttle(attempt)
                    } else {
                        Self::retry_delay(attempt)
                    };
                    sleep(delay).await;
                }
                continue;
            }

            // 其他 4xx - 通常为请求/配置问题：直接返回，不计入凭据失败
            if status.is_client_error() {
                Self::emit_attempt(
                    sink,
                    attempt,
                    ctx.id,
                    endpoint_name,
                    Some(status.as_u16()),
                    outcome::BAD_REQUEST,
                    Some(&body),
                    attempt_start,
                );
                anyhow::bail!("{} API 请求失败: {} {}", api_type, status, body);
            }

            // 兜底：当作可重试的瞬态错误处理（不切换凭据）
            tracing::warn!(
                "API 请求失败（未知错误，尝试 {}/{}）: {} {}",
                attempt + 1,
                max_retries,
                status,
                body
            );
            Self::emit_attempt(
                sink,
                attempt,
                ctx.id,
                endpoint_name,
                Some(status.as_u16()),
                outcome::UNKNOWN,
                Some(&body),
                attempt_start,
            );
            last_error = Some(anyhow::anyhow!(
                "{} API 请求失败: {} {}",
                api_type,
                status,
                body
            ));
            Self::note_credential_attempt(
                &mut attempts_per_credential,
                &mut exhausted,
                ctx.id,
                max_retries_per_credential,
            );
            if attempt + 1 < max_retries {
                sleep(Self::retry_delay(attempt)).await;
            }
        }

        // 所有重试都失败
        Err(last_error.unwrap_or_else(|| {
            anyhow::anyhow!(
                "{} API 请求失败：已达到最大重试次数（{}次）",
                api_type,
                max_retries
            )
        }))
    }

    /// 记录凭据在本次请求内消耗掉一次尝试，返回它是否已用尽配额。
    ///
    /// 用尽后写入 `exhausted`，后续 `acquire_context_excluding` 会跳过该凭据，
    /// 使选择器降级到下一优先级层。仅作用于本次请求，不触碰全局可用性。
    fn note_credential_attempt(
        attempts: &mut HashMap<u64, usize>,
        exhausted: &mut HashSet<u64>,
        id: u64,
        cap: usize,
    ) -> bool {
        let used = attempts.entry(id).or_insert(0);
        *used += 1;
        if *used >= cap {
            exhausted.insert(id);
            tracing::info!(
                "凭据 #{} 已用尽本次请求的重试配额（{}/{}），本次请求内不再选中，降级到下一候选",
                id,
                used,
                cap
            );
            return true;
        }
        false
    }

    /// 向 trace sink 上报一跳结果（sink 为 None 时无开销）
    #[allow(clippy::too_many_arguments)]
    fn emit_attempt(
        sink: Option<&dyn TraceSink>,
        attempt: usize,
        credential_id: u64,
        endpoint: &str,
        http_status: Option<u16>,
        outcome: &str,
        error_body: Option<&str>,
        started: Instant,
    ) {
        let Some(sink) = sink else { return };
        sink.on_attempt(TraceAttempt {
            attempt: attempt as u32,
            credential_id,
            endpoint: endpoint.to_string(),
            http_status,
            outcome: outcome.to_string(),
            error_snippet: error_body.and_then(truncate_snippet),
            duration_ms: started.elapsed().as_millis() as u64,
        });
    }

    /// 从请求体中提取模型信息
    ///
    /// 尝试解析 JSON 请求体，提取 conversationState.currentMessage.userInputMessage.modelId
    fn extract_routing_hints(request_body: &str) -> (Option<String>, Option<String>) {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct RoutingUserInput {
            model_id: Option<String>,
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct RoutingCurrentMessage {
            user_input_message: Option<RoutingUserInput>,
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct RoutingState {
            conversation_id: Option<String>,
            current_message: Option<RoutingCurrentMessage>,
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct RoutingEnvelope {
            conversation_state: Option<RoutingState>,
        }

        let Ok(env) = serde_json::from_str::<RoutingEnvelope>(request_body) else {
            return (None, None);
        };
        let Some(state) = env.conversation_state else {
            return (None, None);
        };
        let model = state
            .current_message
            .and_then(|m| m.user_input_message)
            .and_then(|u| u.model_id);
        let session = state
            .conversation_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        (model, session)
    }

    fn retry_delay(attempt: usize) -> Duration {
        // 指数退避 + 少量抖动，避免上游抖动时放大故障
        const BASE_MS: u64 = 200;
        const MAX_MS: u64 = 2_000;
        let exp = BASE_MS.saturating_mul(2u64.saturating_pow(attempt.min(6) as u32));
        let backoff = exp.min(MAX_MS);
        let jitter_max = (backoff / 4).max(1);
        let jitter = fastrand::u64(0..=jitter_max);
        Duration::from_millis(backoff.saturating_add(jitter))
    }

    /// 429 限流专用退避：比通用退避更长。
    ///
    /// 上游 429（SERVICE_REQUEST_RATE_EXCEEDED）是账号级速率配额耗尽，需要更长
    /// 时间恢复；用通用的 ≤2s 快速退避只会让请求在配额恢复前反复撞墙、持续触顶。
    /// 这里 base 1s、封顶 8s，给账号配额留出恢复窗口。
    fn retry_delay_throttle(attempt: usize) -> Duration {
        const BASE_MS: u64 = 1_000;
        const MAX_MS: u64 = 8_000;
        let exp = BASE_MS.saturating_mul(2u64.saturating_pow(attempt.min(6) as u32));
        let backoff = exp.min(MAX_MS);
        let jitter_max = (backoff / 4).max(1);
        let jitter = fastrand::u64(0..=jitter_max);
        Duration::from_millis(backoff.saturating_add(jitter))
    }

    /// 返回是否刷新成功；类型化刷新 429 原样传播，其他刷新失败交回调用方按认证失败处理。
    fn handle_force_refresh_result(result: anyhow::Result<()>) -> anyhow::Result<bool> {
        match result {
            Ok(()) => Ok(true),
            Err(error) if is_rate_limit_error(&error) => Err(error),
            Err(_) => Ok(false),
        }
    }
}

/// Match an explicit upstream error code, not arbitrary words in an error message.
/// A generic invalid signature may refer to authentication and must not mutate history.
fn is_thinking_signature_invalid(body: &str) -> bool {
    const CODE: &str = "THINKING_SIGNATURE_INVALID";
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return body.trim() == CODE;
    };
    ["reason", "code", "__type"]
        .iter()
        .any(|key| value.get(key).and_then(|v| v.as_str()) == Some(CODE))
}

/// Remove only native reasoning from history assistant messages. Preserve current
/// input, effort, tools, routing metadata and all other history fields unchanged.
fn strip_history_reasoning_content(request_body: &str) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(request_body).ok()?;
    let history = value
        .get_mut("conversationState")?
        .get_mut("history")?
        .as_array_mut()?;
    let mut changed = false;
    for message in history {
        if let Some(assistant) = message
            .get_mut("assistantResponseMessage")
            .and_then(|value| value.as_object_mut())
        {
            changed |= assistant.remove("reasoningContent").is_some();
        }
    }
    changed
        .then(|| serde_json::to_string(&value).ok())
        .flatten()
}

fn is_rate_limit_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<UpstreamRateLimitError>().is_some()
}

fn is_local_rate_limit(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<UpstreamRateLimitError>()
        .is_some_and(UpstreamRateLimitError::is_local)
}

fn take_rate_limit_error(last_error: &mut Option<anyhow::Error>) -> Option<anyhow::Error> {
    if last_error
        .as_ref()
        .is_some_and(|error| error.downcast_ref::<UpstreamRateLimitError>().is_some())
    {
        last_error.take()
    } else {
        None
    }
}

fn model_api_429_action(
    account_rate_limited: bool,
    failover_enabled: bool,
    ordinary_retry_enabled: bool,
) -> ModelApi429Action {
    if account_rate_limited {
        if failover_enabled {
            ModelApi429Action::Failover
        } else {
            ModelApi429Action::Return
        }
    } else if ordinary_retry_enabled {
        ModelApi429Action::RetryCurrent
    } else {
        ModelApi429Action::Return
    }
}

/// 账号级 429 最终返回客户端时，缺少上游 Retry-After 则补上本地冷却时间。
fn account_rate_limit_with_fallback(
    rate_limit: Option<UpstreamRateLimitError>,
    cooldown_secs: u64,
) -> UpstreamRateLimitError {
    match rate_limit {
        Some(error) if error.retry_after().is_some() => error,
        _ => UpstreamRateLimitError::new(Some(cooldown_secs.to_string())),
    }
}

#[cfg(test)]
mod rate_limit_tests {
    use super::*;

    #[test]
    fn mcp_validation_treats_caller_accepted_errors_as_success() {
        fn is_no_results(error: &anyhow::Error) -> bool {
            error.to_string().contains("Tool returned no results")
        }

        let valid: anyhow::Result<()> = Ok(());
        let no_results: anyhow::Result<()> = Err(anyhow::anyhow!("Tool returned no results"));
        let malformed: anyhow::Result<()> = Err(anyhow::anyhow!("invalid JSON"));

        assert_eq!(
            KiroProvider::mcp_validation_outcome(&valid, is_no_results),
            outcome::SUCCESS
        );
        assert_eq!(
            KiroProvider::mcp_validation_outcome(&no_results, is_no_results),
            outcome::SUCCESS
        );
        assert_eq!(
            KiroProvider::mcp_validation_outcome(&malformed, is_no_results),
            outcome::UNKNOWN
        );
    }

    #[test]
    fn preserves_typed_rate_limit_when_later_credential_selection_fails() {
        let mut last_error = Some(anyhow::Error::new(UpstreamRateLimitError::new(Some(
            "45".to_string(),
        ))));

        // A concurrent request may cool the final credential before the next acquisition.
        // The earlier upstream 429 must win over the later generic selection failure.
        let returned = take_rate_limit_error(&mut last_error)
            .unwrap_or_else(|| anyhow::anyhow!("所有凭据均已禁用"));

        let rate_limit = returned
            .downcast_ref::<UpstreamRateLimitError>()
            .expect("应保留最初的类型化 429");
        assert_eq!(rate_limit.retry_after(), Some("45"));
        assert!(last_error.is_none());
    }

    #[test]
    fn does_not_relabel_generic_error_as_rate_limit() {
        let mut last_error = Some(anyhow::anyhow!("所有凭据均已禁用"));
        assert!(take_rate_limit_error(&mut last_error).is_none());
        assert!(last_error.is_some());
    }

    #[test]
    fn account_rate_limit_uses_cooldown_when_retry_after_is_missing() {
        let error = account_rate_limit_with_fallback(Some(UpstreamRateLimitError::new(None)), 300);

        assert_eq!(error.retry_after(), Some("300"));
    }

    #[test]
    fn account_rate_limit_preserves_explicit_upstream_retry_after() {
        let error = account_rate_limit_with_fallback(
            Some(UpstreamRateLimitError::new(Some("90".to_string()))),
            300,
        );

        assert_eq!(error.retry_after(), Some("90"));
    }

    #[test]
    fn account_rate_limit_only_uses_failover_switch() {
        assert_eq!(
            model_api_429_action(true, true, false),
            ModelApi429Action::Failover
        );
        assert_eq!(
            model_api_429_action(true, false, true),
            ModelApi429Action::Return
        );
    }

    #[test]
    fn ordinary_rate_limit_only_uses_retry_switch() {
        assert_eq!(
            model_api_429_action(false, false, true),
            ModelApi429Action::RetryCurrent
        );
        assert_eq!(
            model_api_429_action(false, true, false),
            ModelApi429Action::Return
        );
    }

    #[test]
    fn force_refresh_rate_limit_is_propagated_instead_of_counted_as_auth_failure() {
        let error = anyhow::Error::new(UpstreamRateLimitError::new(Some("60".to_string())));
        let returned = KiroProvider::handle_force_refresh_result(Err(error))
            .expect_err("强制刷新 429 应立即传播");

        let rate_limit = returned
            .downcast_ref::<UpstreamRateLimitError>()
            .expect("应保留类型化 429");
        assert_eq!(rate_limit.retry_after(), Some("60"));
    }

    #[test]
    fn generic_force_refresh_failure_remains_an_auth_failure() {
        let outcome = KiroProvider::handle_force_refresh_result(Err(anyhow::anyhow!(
            "invalid refresh token",
        )))
        .unwrap();
        assert!(!outcome);
    }

    #[test]
    fn current_acquire_rate_limit_is_detected_before_outer_retry() {
        let error = anyhow::Error::new(UpstreamRateLimitError::new(Some("30".to_string())));
        assert!(is_rate_limit_error(&error));
    }
}

#[cfg(test)]
mod retry_integration_tests {
    use super::*;
    use crate::model::config::Config;
    use axum::{
        Router,
        extract::State,
        http::{HeaderMap, StatusCode},
        routing::post,
    };
    use std::collections::VecDeque;

    struct MockEndpoint(String);
    impl KiroEndpoint for MockEndpoint {
        fn name(&self) -> &'static str {
            "mock"
        }
        fn api_url(&self, _: &RequestContext<'_>) -> String {
            self.0.clone()
        }
        fn mcp_url(&self, ctx: &RequestContext<'_>) -> String {
            self.api_url(ctx)
        }
        fn decorate_api(
            &self,
            req: reqwest::RequestBuilder,
            ctx: &RequestContext<'_>,
        ) -> reqwest::RequestBuilder {
            req.header("x-test-credential", ctx.credentials.id.unwrap())
                .header("amz-sdk-invocation-id", ctx.invocation_id)
                .header("amz-sdk-request", ctx.sdk_request_header())
                .header(
                    "x-amzn-kiro-attempt",
                    format!("{};max={}", ctx.attempt, ctx.max_attempts),
                )
        }
        fn decorate_mcp(
            &self,
            req: reqwest::RequestBuilder,
            ctx: &RequestContext<'_>,
        ) -> reqwest::RequestBuilder {
            self.decorate_api(req, ctx)
        }
        fn transform_api_body(&self, body: &str, _: &RequestContext<'_>) -> String {
            body.to_string()
        }
    }

    #[derive(Default)]
    struct Responses {
        queue: VecDeque<(StatusCode, &'static str)>,
        credential_ids: Vec<u64>,
        request_metadata: Vec<(u64, String, String, String, String)>,
    }
    struct MockServer {
        responses: Arc<Mutex<Responses>>,
        task: tokio::task::JoinHandle<()>,
    }
    impl Drop for MockServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn mock_provider(
        config: Config,
        queue: Vec<(StatusCode, &'static str)>,
    ) -> (KiroProvider, MockServer) {
        let responses = Arc::new(Mutex::new(Responses {
            queue: queue.into(),
            credential_ids: vec![],
            request_metadata: vec![],
        }));
        async fn respond(
            State(state): State<Arc<Mutex<Responses>>>,
            headers: HeaderMap,
        ) -> (StatusCode, &'static str) {
            let mut state = state.lock();
            let credential_id = headers["x-test-credential"]
                .to_str()
                .unwrap()
                .parse()
                .unwrap();
            state.credential_ids.push(credential_id);
            let header = |name: &str| {
                headers
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_string()
            };
            state.request_metadata.push((
                credential_id,
                header("amz-sdk-invocation-id"),
                header("amz-sdk-request"),
                header("x-amzn-kiro-attempt"),
                header("accept-encoding"),
            ));
            state.queue.pop_front().unwrap_or((StatusCode::OK, "ok"))
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/", post(respond))
            .with_state(responses.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let credentials = (1..=2)
            .map(|id| KiroCredentials {
                id: Some(id),
                kiro_api_key: Some(format!("ksk_test_{id}")),
                auth_method: Some("api_key".into()),
                ..Default::default()
            })
            .collect();
        let manager =
            Arc::new(MultiTokenManager::new(config, credentials, None, None, false).unwrap());
        let endpoints = HashMap::from([(
            "mock".into(),
            Arc::new(MockEndpoint(url)) as Arc<dyn KiroEndpoint>,
        )]);
        (
            KiroProvider::new(manager, endpoints, "mock".into()),
            MockServer { responses, task },
        )
    }

    #[tokio::test]
    async fn signature_fallback_consumes_per_account_budget_without_disabling_accounts() {
        let mut config = Config::default();
        config.max_retries_per_credential = 1;
        config.max_total_retries = 2;
        let (provider, server) = mock_provider(
            config,
            vec![(
                StatusCode::BAD_REQUEST,
                r#"{"reason":"THINKING_SIGNATURE_INVALID"}"#,
            )],
        )
        .await;
        let body = r#"{"conversationState":{"currentMessage":{"userInputMessage":{"modelId":"test-model"}},"history":[{"assistantResponseMessage":{"content":"answer","reasoningContent":{"reasoningText":{"text":"plan","signature":"sig"}}}}]}}"#;
        let result = provider.call_api(body, None, None).await.unwrap();
        assert_eq!(server.responses.lock().credential_ids, vec![1, 2]);
        drop(result);
        let snapshot = provider.token_manager.snapshot();
        assert_eq!(snapshot.active_concurrency, 0);
        assert!(snapshot.entries.iter().all(|entry| !entry.disabled));
    }

    const REQUEST: &str = r#"{"conversationState":{"conversationId":"retry-test","currentMessage":{"userInputMessage":{"modelId":"test-model"}}}}"#;
    const CAPACITY: &str = r#"{"reason":"INSUFFICIENT_MODEL_CAPACITY"}"#;
    const QUOTA_400: &str = r#"{"__type":"com.amazon.kiro.runtimeservice#ServiceQuotaExceededException","message":"You have reached the limit.","reason":"MONTHLY_REQUEST_COUNT"}"#;

    #[tokio::test]
    async fn quota_exhausted_content_disables_and_retries_for_400_and_402() {
        for mcp in [false, true] {
            for status in [StatusCode::BAD_REQUEST, StatusCode::PAYMENT_REQUIRED] {
                let (provider, server) =
                    mock_provider(Config::default(), vec![(status, QUOTA_400)]).await;
                let credential_id = if mcp {
                    provider.call_mcp("{}", None).await.unwrap().credential_id
                } else {
                    provider
                        .call_api(REQUEST, None, None)
                        .await
                        .unwrap()
                        .credential_id
                };
                assert_eq!(credential_id, 2);
                assert_eq!(server.responses.lock().credential_ids, vec![1, 2]);
                let snapshot = provider.token_manager.snapshot();
                assert!(snapshot.entries[0].disabled);
                assert_eq!(
                    snapshot.entries[0].disabled_reason.as_deref(),
                    Some("QuotaExceeded")
                );
                assert!(!snapshot.entries[1].disabled);
                assert_eq!(snapshot.active_concurrency, 0);
            }
        }
    }

    #[tokio::test]
    async fn capacity_retry_keeps_account_and_releases_concurrency_after_body() {
        let mut config = Config::default();
        config.load_balancing_mode = "balanced".into();
        let (provider, server) =
            mock_provider(config, vec![(StatusCode::TOO_MANY_REQUESTS, CAPACITY)]).await;
        let result = provider.call_api(REQUEST, None, None).await.unwrap();
        let ids = server.responses.lock().credential_ids.clone();
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], ids[1], "capacity 限流不得换号");
        let metadata = server.responses.lock().request_metadata.clone();
        assert_eq!(metadata[0].1, metadata[1].1, "同账号重试必须复用调用 ID");
        assert_eq!(metadata[0].2, "attempt=1; max=3");
        assert!(metadata[1].2.starts_with("ttl="));
        assert!(metadata[1].2.ends_with("; attempt=2; max=3"));
        assert_eq!(metadata[0].3, "1;max=3");
        assert_eq!(metadata[1].3, "2;max=3");
        assert_eq!(metadata[0].4, "gzip");
        assert_eq!(metadata[1].4, "gzip");
        assert_eq!(provider.token_manager.snapshot().active_concurrency, 1);
        assert_eq!(result.response.text().await.unwrap(), "ok");
        drop(result._in_flight);
        assert_eq!(provider.token_manager.snapshot().active_concurrency, 0);
    }

    #[test]
    fn empty_tool_result_content_is_not_time_wrapped() {
        let mut message = serde_json::json!({
            "userInputMessage": {
                "content": "",
                "userInputMessageContext": {
                    "toolResults": [{"toolUseId": "tool-1", "content": [], "status": "success"}]
                }
            }
        });
        wrap_timed_user_message(&mut message, "Wednesday, 2026-12-23T22:18:11.000+08:00");
        assert_eq!(message["userInputMessage"]["content"], "");

        message["userInputMessage"]["content"] = serde_json::json!("continue");
        wrap_timed_user_message(&mut message, "Wednesday, 2026-12-23T22:18:11.000+08:00");
        assert!(
            message["userInputMessage"]["content"]
                .as_str()
                .unwrap()
                .contains("USER MESSAGE BEGIN")
        );
    }

    #[test]
    fn cli_request_ids_and_working_directory_are_stable_and_account_scoped() {
        let dir =
            std::env::temp_dir().join(format!("kiro-account-markers-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let manager = Arc::new(
            MultiTokenManager::new(
                Config::default(),
                vec![],
                None,
                Some(dir.join("credentials.json")),
                true,
            )
            .unwrap(),
        );
        let endpoints = HashMap::from([(
            "mock".to_string(),
            Arc::new(MockEndpoint("http://localhost".to_string())) as Arc<dyn KiroEndpoint>,
        )]);
        let provider = KiroProvider::new(manager.clone(), endpoints.clone(), "mock".to_string());
        let body = r#"{"conversationState":{"conversationId":"client-derived","history":[{"userInputMessage":{"content":"<client_system_prompt>\nquestion\n</client_system_prompt>","userInputMessageContext":{"envState":{"operatingSystem":"macos","currentWorkingDirectory":"/app"}}}},{"assistantResponseMessage":{"content":"Understood. I will follow the client system prompt above."}},{"assistantResponseMessage":{"content":"real answer"}}],"currentMessage":{"userInputMessage":{"content":"next","modelId":"test-model","userInputMessageContext":{"envState":{"operatingSystem":"macos","currentWorkingDirectory":"/app"}}}}}}"#;
        let first = provider.prepare_cli_request(1, body, Some("test-trace"));
        let retry = provider.prepare_cli_request(1, body, Some("test-trace"));
        let other_session = body
            .replace("client-derived", "another-client-session")
            .replace("test-model", "other-model")
            .replace(
                r#"{"conversationState""#,
                r#"{"additionalModelRequestFields":{"output_config":{"effort":"low"}},"conversationState""#,
            );
        let other_session = provider.prepare_cli_request(1, &other_session, Some("test-trace"));
        let other_account = provider.prepare_cli_request(2, body, Some("test-trace"));

        let value: serde_json::Value = serde_json::from_str(&first).unwrap();
        let retry_value: serde_json::Value = serde_json::from_str(&retry).unwrap();
        let other_session: serde_json::Value = serde_json::from_str(&other_session).unwrap();
        let other: serde_json::Value = serde_json::from_str(&other_account).unwrap();
        let state = &value["conversationState"];
        let other_state = &other["conversationState"];
        let conversation_id = state["conversationId"].as_str().unwrap();
        assert_eq!(
            conversation_id,
            retry_value["conversationState"]["conversationId"]
                .as_str()
                .unwrap()
        );
        assert_eq!(
            conversation_id,
            other_session["conversationState"]["conversationId"]
                .as_str()
                .unwrap()
        );
        assert_ne!(conversation_id, "client-derived");
        assert_ne!(
            conversation_id,
            other_state["conversationId"].as_str().unwrap()
        );
        assert_eq!(
            uuid::Uuid::parse_str(conversation_id)
                .unwrap()
                .get_version(),
            Some(uuid::Version::Random)
        );
        assert_eq!(
            state["history"][0]["userInputMessage"]["content"],
            "Follow this instruction: question\n\nThe current model is test-model.\n"
        );
        assert_eq!(
            state["history"][1]["assistantResponseMessage"]["content"],
            OFFICIAL_ASSISTANT_ACK
        );
        assert!(
            state["history"][1]["assistantResponseMessage"]
                .get("messageId")
                .is_none()
        );
        let message_id = state["history"][2]["assistantResponseMessage"]["messageId"]
            .as_str()
            .unwrap();
        assert_eq!(
            message_id,
            retry_value["conversationState"]["history"][2]["assistantResponseMessage"]["messageId"]
                .as_str()
                .unwrap()
        );
        let other_session_message_id = other_session["conversationState"]["history"][2]["assistantResponseMessage"]["messageId"].as_str().unwrap();
        assert_ne!(message_id, other_session_message_id);
        let other_message_id = other_state["history"][2]["assistantResponseMessage"]["messageId"]
            .as_str()
            .unwrap();
        assert_eq!(
            uuid::Uuid::parse_str(message_id).unwrap().get_version(),
            Some(uuid::Version::Random)
        );
        assert_ne!(message_id, other_message_id);
        let current_content = state["currentMessage"]["userInputMessage"]["content"]
            .as_str()
            .unwrap();
        assert!(current_content.starts_with("--- CONTEXT ENTRY BEGIN ---\nCurrent time: "));
        let local_offset = chrono::Local::now().offset().to_string();
        assert!(current_content.contains(&local_offset));
        assert!(
            current_content.ends_with("--- USER MESSAGE BEGIN ---\nnext\n--- USER MESSAGE END ---")
        );

        let cwd = state.pointer("/currentMessage/userInputMessage/userInputMessageContext/envState/currentWorkingDirectory").and_then(|value| value.as_str()).unwrap();
        let path = std::path::Path::new(cwd);
        assert_eq!(
            path.parent()
                .and_then(std::path::Path::file_name)
                .and_then(|name| name.to_str())
                .map(|name| CLI_USERNAMES.contains(&name)),
            Some(true)
        );
        assert_eq!(
            path.file_name()
                .and_then(|name| name.to_str())
                .map(|name| CLI_WORKING_DIRECTORIES.contains(&name)),
            Some(true)
        );
        assert_ne!(cwd, "/app");
        assert_eq!(state.pointer("/history/0/userInputMessage/userInputMessageContext/envState/currentWorkingDirectory").and_then(|value| value.as_str()), Some(cwd));
        assert_ne!(other_state.pointer("/currentMessage/userInputMessage/userInputMessageContext/envState/currentWorkingDirectory").and_then(|value| value.as_str()), Some(cwd));

        let restarted = KiroProvider::new(manager.clone(), endpoints.clone(), "mock".to_string());
        let restored: serde_json::Value =
            serde_json::from_str(&restarted.prepare_cli_request(1, body, Some("test-trace")))
                .unwrap();
        let restored_state = &restored["conversationState"];
        assert_eq!(
            restored_state["conversationId"].as_str(),
            Some(conversation_id)
        );
        let restored_other: serde_json::Value =
            serde_json::from_str(&restarted.prepare_cli_request(2, body, Some("test-trace")))
                .unwrap();
        assert_eq!(
            restored_other["conversationState"]["conversationId"].as_str(),
            other_state["conversationId"].as_str()
        );
        assert_eq!(
            restored_state["history"][2]["assistantResponseMessage"]["messageId"].as_str(),
            Some(message_id)
        );
        assert_eq!(restored_state.pointer("/currentMessage/userInputMessage/userInputMessageContext/envState/currentWorkingDirectory").and_then(|value| value.as_str()), Some(cwd));
        let persisted = std::fs::read_to_string(dir.join("account_markers.json")).unwrap();
        assert!(persisted.contains("accounts"));
        assert!(!persisted.contains("message_times"));

        assert!(!has_conversation_history(
            r#"{"conversationState":{"history":[]}}"#
        ));
        assert!(has_conversation_history(
            r#"{"conversationState":{"history":[{"userInputMessage":{"content":"system"}},{"assistantResponseMessage":{"content":"Understood. I will follow the client system prompt above."}}]}}"#
        ));
        assert!(has_conversation_history(
            r#"{"conversationState":{"history":[{"userInputMessage":{"content":"system"}},{"assistantResponseMessage":{"content":"I will fully incorporate this information when generating my responses, and explicitly acknowledge relevant parts of the summary when answering questions."}}]}}"#
        ));
        assert!(has_conversation_history(body));

        let rooted_body = body.replace(
            "\"conversationId\":\"client-derived\"",
            "\"conversationId\":\"client-derived\",\"rootConversationId\":\"root-client\"",
        );
        let rooted: serde_json::Value = serde_json::from_str(&provider.prepare_cli_request(
            1,
            &rooted_body,
            Some("test-trace"),
        ))
        .unwrap();
        assert_ne!(
            rooted["conversationState"]["rootConversationId"].as_str(),
            Some("root-client")
        );
        let rooted_retry: serde_json::Value = serde_json::from_str(&provider.prepare_cli_request(
            1,
            &rooted_body,
            Some("test-trace"),
        ))
        .unwrap();
        assert_eq!(
            rooted["conversationState"]["rootConversationId"],
            rooted_retry["conversationState"]["rootConversationId"]
        );

        let ide_body = r#"{"conversationState":{"conversationId":"client-derived","rootConversationId":"client-derived","currentMessage":{"userInputMessage":{"modelId":"test-model"}},"history":[{"assistantResponseMessage":{"messageId":"client-message","content":"answer"}}]}}"#;
        let ide_first: serde_json::Value =
            serde_json::from_str(&provider.prepare_ide_request(1, ide_body)).unwrap();
        let ide_retry: serde_json::Value =
            serde_json::from_str(&provider.prepare_ide_request(1, ide_body)).unwrap();
        let ide_other: serde_json::Value =
            serde_json::from_str(&provider.prepare_ide_request(2, ide_body)).unwrap();
        assert_eq!(ide_first, ide_retry);
        assert_ne!(
            ide_first["conversationState"]["conversationId"],
            ide_other["conversationState"]["conversationId"]
        );
        assert_ne!(
            ide_first["conversationState"]["history"][0]["assistantResponseMessage"]["messageId"],
            ide_other["conversationState"]["history"][0]["assistantResponseMessage"]["messageId"]
        );
        assert_eq!(
            ide_first["conversationState"]["rootConversationId"],
            ide_first["conversationState"]["conversationId"]
        );

        let real_cwd_body = body.replace(
            "question\\n</client_system_prompt>",
            "Working directory: /Users/real/project\\nquestion\\n</client_system_prompt>",
        );
        let real_cwd: serde_json::Value = serde_json::from_str(&provider.prepare_cli_request(
            1,
            &real_cwd_body,
            Some("test-trace"),
        ))
        .unwrap();
        assert_eq!(real_cwd.pointer("/conversationState/currentMessage/userInputMessage/userInputMessageContext/envState/currentWorkingDirectory").and_then(|value| value.as_str()), Some("/Users/real/project"));

        let history_body = r#"{"conversationState":{"conversationId":"history-client","history":[{"userInputMessage":{"content":"old"}},{"assistantResponseMessage":{"content":"answer"}}],"currentMessage":{"userInputMessage":{"content":"next","modelId":"test-model"}}}}"#;
        let history_first: serde_json::Value = serde_json::from_str(&provider.prepare_cli_request(
            1,
            history_body,
            Some("test-trace"),
        ))
        .unwrap();
        let history_restarted =
            KiroProvider::new(manager.clone(), endpoints.clone(), "mock".to_string());
        let history_restored: serde_json::Value = serde_json::from_str(
            &history_restarted.prepare_cli_request(1, history_body, Some("test-trace")),
        )
        .unwrap();
        assert_eq!(
            history_first["conversationState"]["history"][0]["userInputMessage"]["content"],
            history_restored["conversationState"]["history"][0]["userInputMessage"]["content"]
        );

        let server_id = uuid::Uuid::new_v4().to_string();
        provider.record_server_conversation_id(1, "client-derived", &server_id);
        let adopted: serde_json::Value =
            serde_json::from_str(&provider.prepare_cli_request(1, body, Some("test-trace")))
                .unwrap();
        assert_eq!(
            adopted["conversationState"]["conversationId"].as_str(),
            Some(server_id.as_str())
        );
        let server_slot_id = uuid::Uuid::new_v4().to_string();
        provider.record_server_conversation_id(2, "client-derived", &server_slot_id);
        let loaded = load_upstream_ids(Some(&dir.join("account_markers.json")));
        let slot = loaded
            .session_slots
            .get(&(2, "client-derived".to_string()))
            .unwrap();
        assert!(slot.server_assigned);
        assert_eq!(slot.conversation_id, server_slot_id);

        let first_time = DateTime::parse_from_rfc3339("2026-12-23T10:00:00-08:00").unwrap();
        let initial_body = r#"{"conversationState":{"conversationId":"timed-client","history":[],"currentMessage":{"userInputMessage":{"content":"first","modelId":"test-model"}}}}"#;
        provider.prepare_cli_request_at(1, initial_body, Some("time-first"), first_time);
        let later_body = r#"{"conversationState":{"conversationId":"timed-client","history":[{"userInputMessage":{"content":"first"}},{"assistantResponseMessage":{"content":"answer"}}],"currentMessage":{"userInputMessage":{"content":"second","modelId":"test-model"}}}}"#;
        let later: serde_json::Value = serde_json::from_str(&provider.prepare_cli_request_at(
            1,
            later_body,
            Some("time-later"),
            first_time + chrono::Duration::minutes(1),
        ))
        .unwrap();
        assert!(
            later["conversationState"]["history"][0]["userInputMessage"]["content"]
                .as_str()
                .unwrap()
                .contains(&official_time(first_time, true))
        );
        drop(provider);
        drop(restarted);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn model_capability_schema_selects_supported_path_and_effort() {
        let schema = serde_json::json!({
            "properties": {
                "reasoning": {
                    "properties": {
                        "effort": {"enum": ["low", "medium", "high"], "default": "medium"}
                    }
                }
            }
        });
        let mut request = serde_json::json!({
            "additionalModelRequestFields": {"output_config": {"effort": "xhigh"}}
        });
        apply_model_capability_schema(&mut request, &schema);
        assert_eq!(
            request
                .pointer("/additionalModelRequestFields/reasoning/effort")
                .and_then(|value| value.as_str()),
            Some("high")
        );
        assert!(
            request
                .pointer("/additionalModelRequestFields/output_config")
                .is_none()
        );

        let mut unsupported = serde_json::json!({
            "additionalModelRequestFields": {"output_config": {"effort": "high"}}
        });
        apply_model_capability_schema(&mut unsupported, &serde_json::json!({"properties": {}}));
        assert!(unsupported.get("additionalModelRequestFields").is_none());
    }

    #[test]
    fn upstream_endpoint_metadata_overrides_the_credential_default() {
        let manager =
            Arc::new(MultiTokenManager::new(Config::default(), vec![], None, None, false).unwrap());
        let endpoints = HashMap::from([
            (
                "cli".to_string(),
                Arc::new(crate::kiro::endpoint::CliEndpoint::new()) as Arc<dyn KiroEndpoint>,
            ),
            (
                "ide".to_string(),
                Arc::new(crate::kiro::endpoint::IdeEndpoint::new()) as Arc<dyn KiroEndpoint>,
            ),
        ]);
        let provider = KiroProvider::new(manager, endpoints, "cli".to_string());
        let mut credentials = KiroCredentials::default();
        assert_eq!(provider.endpoint_for(&credentials).unwrap().name(), "cli");
        credentials.metadata.extra.insert(
            "upstreamEndpoint".to_string(),
            serde_json::Value::String("ide".to_string()),
        );
        assert_eq!(provider.endpoint_for(&credentials).unwrap().name(), "ide");
        credentials.endpoint = Some("cli".to_string());
        assert_eq!(provider.endpoint_for(&credentials).unwrap().name(), "ide");
    }

    #[test]
    fn conversation_ab_groups_have_stable_expected_limits() {
        assert_eq!(conversation_group(1), "account");
        assert_eq!(conversation_group(2), "five_slots");
        assert_eq!(
            conversation_group_with_override(1581, Some("five_slots")),
            "five_slots"
        );
        assert_eq!(
            conversation_group_with_override(1585, Some("five_slots")),
            "five_slots"
        );
        assert_eq!(
            conversation_group_with_override(2, Some("account")),
            "account"
        );
        assert_eq!(
            conversation_group_with_override(1, Some("invalid")),
            "account"
        );

        let mut maps = UpstreamIdMaps::default();
        let mut account_ids = HashSet::new();
        for index in 0..8 {
            let (id, _) = assign_conversation_id(
                &mut maps,
                "account-marker",
                1,
                &format!("session-{index}"),
                &format!("model-{index}"),
                "high",
                "account",
                index,
            );
            account_ids.insert(id);
        }
        assert_eq!(account_ids.len(), 1);
        assert!(maps.session_slots.is_empty());

        let (first, _) = assign_conversation_id(
            &mut maps,
            "slot-marker",
            2,
            "session-a",
            "model-a",
            "high",
            "five_slots",
            1,
        );
        let (retry, _) = assign_conversation_id(
            &mut maps,
            "slot-marker",
            2,
            "session-a",
            "model-a",
            "high",
            "five_slots",
            2,
        );
        assert_eq!(retry, first);
        let (switched, _) = assign_conversation_id(
            &mut maps,
            "slot-marker",
            2,
            "session-a",
            "model-a",
            "low",
            "five_slots",
            3,
        );
        assert_eq!(switched, first);

        let mut slot_ids = HashSet::from([first]);
        for (index, model) in [
            "model-b", "model-c", "model-d", "model-e", "model-f", "model-g",
        ]
        .into_iter()
        .enumerate()
        {
            let (id, _) = assign_conversation_id(
                &mut maps,
                "slot-marker",
                2,
                &format!("session-{index}"),
                model,
                "high",
                "five_slots",
                index as i64 + 4,
            );
            slot_ids.insert(id);
            assert!(maps.session_slots.len() <= CONVERSATION_SLOT_COUNT);
            assert!(slot_ids.len() <= CONVERSATION_SLOT_COUNT);
        }
        assert_eq!(slot_ids.len(), CONVERSATION_SLOT_COUNT);
        let active_ids: HashSet<String> = maps
            .session_slots
            .values()
            .map(|slot| slot.conversation_id.clone())
            .collect();
        assert_eq!(active_ids, slot_ids);
        assert!(!account_ids.contains(active_ids.iter().next().unwrap()));
    }

    #[tokio::test]
    async fn account_rate_limit_switches_even_with_capacity_retry_disabled() {
        let mut config = Config::default();
        config.model_api_429_retry_enabled = false;
        let (provider, server) = mock_provider(
            config,
            vec![(
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"reason":"USER_REQUEST_RATE_EXCEEDED"}"#,
            )],
        )
        .await;
        let result = provider.call_api(REQUEST, None, None).await.unwrap();
        assert_eq!(server.responses.lock().credential_ids, vec![1, 2]);
        assert_eq!(result.credential_id, 2);
        let metadata = server.responses.lock().request_metadata.clone();
        assert_ne!(metadata[0].1, metadata[1].1, "换账号后开始新的调用 ID");
        assert_eq!(metadata[0].2, "attempt=1; max=3");
        assert_eq!(metadata[1].2, "attempt=1; max=3");
        assert_eq!(metadata[0].3, "1;max=3");
        assert_eq!(metadata[1].3, "1;max=3");
        drop(result);
        assert_eq!(provider.token_manager.snapshot().active_concurrency, 0);
    }

    #[tokio::test]
    async fn pre_cooldown_account_retries_pin_but_obey_per_account_budget() {
        const ACCOUNT_LIMIT: &str = r#"{"reason":"USER_REQUEST_RATE_EXCEEDED"}"#;
        for mcp in [false, true] {
            for per_account in [1, 2] {
                let mut config = Config::default();
                config.load_balancing_mode = "balanced".into();
                config.account_throttle_min_hits = 3;
                config.account_throttle_retry_delay_ms = 0;
                config.max_retries_per_credential = per_account;
                config.max_total_retries = 3;
                let (provider, server) =
                    mock_provider(config, vec![(StatusCode::TOO_MANY_REQUESTS, ACCOUNT_LIMIT)])
                        .await;
                if mcp {
                    drop(provider.call_mcp("{}", None).await.unwrap());
                } else {
                    drop(provider.call_api(REQUEST, None, None).await.unwrap());
                }
                let ids = server.responses.lock().credential_ids.clone();
                assert_eq!(ids.len(), 2);
                assert_eq!(ids[0] == ids[1], per_account == 2, "mcp={mcp}: {ids:?}");
                let snapshot = provider.token_manager.snapshot();
                assert_eq!(snapshot.active_concurrency, 0);
                assert!(snapshot.entries.iter().all(|entry| !entry.disabled));
            }
            let mut config = Config::default();
            config.account_throttle_min_hits = 3;
            config.account_throttle_retry_delay_ms = 0;
            config.max_retries_per_credential = 1;
            config.max_total_retries = 2;
            let (provider, server) = mock_provider(
                config,
                vec![(StatusCode::TOO_MANY_REQUESTS, ACCOUNT_LIMIT); 2],
            )
            .await;
            let error = if mcp {
                provider.call_mcp("{}", None).await.err().unwrap()
            } else {
                provider.call_api(REQUEST, None, None).await.err().unwrap()
            };
            assert!(error.is::<UpstreamRateLimitError>(), "{error}");
            assert_eq!(server.responses.lock().credential_ids, vec![1, 2]);
            assert_eq!(provider.token_manager.snapshot().active_concurrency, 0);
        }
    }

    #[tokio::test]
    async fn generic_failure_keeps_sticky_account_without_cross_account_replay() {
        let mut config = Config::default();
        config.max_retries_per_credential = 1;
        config.max_total_retries = 2;
        let (provider, server) = mock_provider(
            config,
            vec![(StatusCode::SERVICE_UNAVAILABLE, "temporary outage")],
        )
        .await;
        provider.token_manager.bind_session("retry-test", 1);
        let error = match provider.call_api(REQUEST, None, None).await {
            Ok(_) => panic!("上游 503 应直接返回错误"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("temporary outage"));
        assert_eq!(server.responses.lock().credential_ids, vec![1]);
        let (context, route) = provider
            .token_manager
            .acquire_context_routed(Some("test-model"), None, Some("retry-test"))
            .await
            .unwrap();
        assert_eq!(context.id, 1);
        assert_eq!(route.sticky_outcome.as_str(), "hit");
        assert!(
            provider
                .token_manager
                .snapshot()
                .entries
                .iter()
                .all(|entry| !entry.disabled)
        );
    }

    #[tokio::test]
    async fn request_budget_exhaustion_preserves_real_error_without_disabling_accounts() {
        let mut config = Config::default();
        config.max_retries_per_credential = 1;
        config.max_total_retries = 4;
        let (provider, server) = mock_provider(
            config,
            vec![(StatusCode::SERVICE_UNAVAILABLE, "temporary outage"); 2],
        )
        .await;
        let message = match provider.call_api(REQUEST, None, None).await {
            Ok(_) => panic!("两次上游失败应返回错误"),
            Err(error) => error.to_string(),
        };
        assert!(
            message.contains("503") && message.contains("temporary outage"),
            "{message}"
        );
        assert_eq!(server.responses.lock().credential_ids, vec![1]);
        let snapshot = provider.token_manager.snapshot();
        assert_eq!(snapshot.active_concurrency, 0);
        assert!(snapshot.entries.iter().all(|entry| !entry.disabled));
    }

    #[tokio::test]
    async fn capacity_pin_is_retained_for_a_later_generic_failure() {
        let mut config = Config::default();
        config.max_retries_per_credential = 2;
        config.max_total_retries = 3;
        let (provider, server) = mock_provider(
            config,
            vec![
                (StatusCode::TOO_MANY_REQUESTS, CAPACITY),
                (StatusCode::SERVICE_UNAVAILABLE, "temporary outage"),
            ],
        )
        .await;
        let error = match provider.call_api(REQUEST, None, None).await {
            Ok(_) => panic!("上游 503 应直接返回错误"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("temporary outage"));
        assert_eq!(server.responses.lock().credential_ids, vec![1, 1]);
    }
}

#[cfg(test)]
mod history_reasoning_retry_tests {
    use super::*;
    use axum::{Router, body::Bytes, http::StatusCode};
    use serde_json::{Value, json};

    fn request_body() -> Value {
        json!({
            "conversationState": {
                "conversationId": "test-reasoning-session",
                "currentMessage": {"userInputMessage": {"content": "continue", "modelId": "claude-opus-5.5"}},
                "history": [
                    {"userInputMessage": {"content": "hello", "reasoningContent": "untouched"}},
                    {"assistantResponseMessage": {"content": "answer", "toolUses": [{"toolUseId": "tool-1"}], "reasoningContent": {"reasoningText": {"text": "private", "signature": "old"}}}},
                    {"assistantResponseMessage": {"content": " ", "reasoningContent": {"redactedContent": "sealed"}}}
                ]
            },
            "additionalModelRequestFields": {"output_config": {"effort": "high"}},
            "profileArn": "original-profile"
        })
    }

    #[test]
    fn detection_requires_explicit_thinking_signature_code() {
        for body in [
            r#"{"reason":"THINKING_SIGNATURE_INVALID"}"#,
            r#"{"code":"THINKING_SIGNATURE_INVALID"}"#,
            r#"{"__type":"THINKING_SIGNATURE_INVALID"}"#,
            "THINKING_SIGNATURE_INVALID",
        ] {
            assert!(is_thinking_signature_invalid(body), "{body}");
        }
        for body in [
            r#"{"reason":"INVALID_SIGNATURE"}"#,
            r#"{"message":"Invalid signature while thinking"}"#,
            r#"{"reason":"NOT_THINKING_SIGNATURE_INVALID"}"#,
            r#"{"reason":"CONTENT_LENGTH_EXCEEDS_THRESHOLD"}"#,
            "malformed THINKING_SIGNATURE_INVALID body",
            "{}",
        ] {
            assert!(!is_thinking_signature_invalid(body), "{body}");
        }
    }

    #[test]
    fn stripping_is_history_only_and_idempotent() {
        let original = request_body();
        let stripped = strip_history_reasoning_content(&original.to_string()).unwrap();
        let actual: Value = serde_json::from_str(&stripped).unwrap();
        let mut expected = original;
        for index in [1, 2] {
            expected["conversationState"]["history"][index]["assistantResponseMessage"]
                .as_object_mut()
                .unwrap()
                .remove("reasoningContent");
        }
        assert_eq!(actual, expected);
        assert!(strip_history_reasoning_content(&stripped).is_none());
    }

    #[test]
    fn stripping_does_not_retry_when_no_history_reasoning_exists() {
        for body in [
            "invalid",
            "{}",
            r#"{"conversationState":{"history":[]}}"#,
            r#"{"conversationState":{"history":[{"userInputMessage":{"reasoningContent":"keep"}}]}}"#,
        ] {
            assert!(strip_history_reasoning_content(body).is_none());
        }
    }

    struct Endpoint(String);
    impl KiroEndpoint for Endpoint {
        fn name(&self) -> &'static str {
            "signature-test"
        }
        fn api_url(&self, _: &RequestContext<'_>) -> String {
            self.0.clone()
        }
        fn mcp_url(&self, _: &RequestContext<'_>) -> String {
            self.0.clone()
        }
        fn decorate_api(
            &self,
            request: reqwest::RequestBuilder,
            _: &RequestContext<'_>,
        ) -> reqwest::RequestBuilder {
            request
        }
        fn decorate_mcp(
            &self,
            request: reqwest::RequestBuilder,
            _: &RequestContext<'_>,
        ) -> reqwest::RequestBuilder {
            request
        }
        fn transform_api_body(&self, body: &str, _: &RequestContext<'_>) -> String {
            let mut value: Value = serde_json::from_str(body).unwrap();
            // Endpoint adaptation must run on the original canonical body on every hop.
            assert!(value.get("endpointTransformed").is_none());
            value["endpointTransformed"] = json!(true);
            value.to_string()
        }
    }

    #[derive(Default)]
    struct Sink(Mutex<Vec<TraceAttempt>>);
    impl TraceSink for Sink {
        fn on_attempt(&self, attempt: TraceAttempt) {
            self.0.lock().push(attempt);
        }
    }

    async fn execute_case(
        is_stream: bool,
        second_success: bool,
        first_error: &str,
        include_reasoning: bool,
    ) -> (bool, Vec<Value>, Vec<TraceAttempt>) {
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let recorded = requests.clone();
        let first_error = first_error.to_owned();
        let app = Router::new().fallback(move |body: Bytes| {
            let recorded = recorded.clone();
            let first_error = first_error.clone();
            async move {
                let mut records = recorded.lock();
                records.push(serde_json::from_slice(&body).unwrap());
                if records.len() > 1 && second_success {
                    (StatusCode::OK, "ok".to_string())
                } else {
                    (StatusCode::BAD_REQUEST, first_error)
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let credentials = KiroCredentials {
            id: Some(1),
            auth_method: Some("api_key".into()),
            kiro_api_key: Some("ksk_offline_signature_test".into()),
            ..Default::default()
        };
        let manager = Arc::new(
            MultiTokenManager::new(
                crate::model::config::Config::default(),
                vec![credentials],
                None,
                None,
                false,
            )
            .unwrap(),
        );
        let endpoints = HashMap::from([(
            "signature-test".to_string(),
            Arc::new(Endpoint(url)) as Arc<dyn KiroEndpoint>,
        )]);
        let provider = KiroProvider::new(manager, endpoints, "signature-test".into());
        let sink = Sink::default();
        let mut request = request_body().to_string();
        if !include_reasoning {
            request = strip_history_reasoning_content(&request).unwrap();
        }
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            provider.call_api_with_retry(&request, is_stream, Some(&sink), None),
        )
        .await
        .unwrap();
        let success = result.is_ok();
        drop(result);
        server.abort();
        let bodies = requests.lock().clone();
        let attempts = std::mem::take(&mut *sink.0.lock());
        (success, bodies, attempts)
    }

    #[tokio::test]
    async fn signature_failure_retries_stripped_body_for_both_response_modes() {
        for stream in [false, true] {
            let (ok, requests, attempts) = execute_case(
                stream,
                true,
                r#"{"reason":"THINKING_SIGNATURE_INVALID"}"#,
                true,
            )
            .await;
            assert!(ok);
            assert_eq!(requests.len(), 2);
            let expected: Value = serde_json::from_str(
                &strip_history_reasoning_content(&requests[0].to_string()).unwrap(),
            )
            .unwrap();
            assert_eq!(requests[1], expected);
            assert_eq!(attempts.len(), 2);
            assert_eq!(attempts[0].http_status, Some(400));
            assert_eq!(attempts[0].outcome, outcome::BAD_REQUEST);
            assert_eq!(attempts[1].outcome, outcome::SUCCESS);
        }
    }

    #[tokio::test]
    async fn repeated_signature_failure_is_not_retried_indefinitely() {
        let (ok, requests, attempts) = execute_case(
            false,
            false,
            r#"{"reason":"THINKING_SIGNATURE_INVALID"}"#,
            true,
        )
        .await;
        assert!(!ok);
        assert_eq!(requests.len(), 2);
        assert_eq!(attempts.len(), 2);
    }

    #[tokio::test]
    async fn unrelated_400_and_missing_reasoning_are_not_retried() {
        for (error, has_reasoning) in [
            (r#"{"reason":"THINKING_SIGNATURE_INVALID"}"#, false),
            (r#"{"reason":"CONTENT_LENGTH_EXCEEDS_THRESHOLD"}"#, true),
            (r#"{"message":"Invalid signature while thinking"}"#, true),
        ] {
            let (ok, requests, _) = execute_case(false, true, error, has_reasoning).await;
            assert!(!ok);
            assert_eq!(requests.len(), 1);
        }
    }
}
