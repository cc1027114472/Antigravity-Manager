use crate::proxy::mappers::claude::models::{ClaudeRequest, ContentBlock, MessageContent};
use crate::proxy::mappers::openai::models::{OpenAIContent, OpenAIRequest};
use lru::LruCache;
use parking_lot::Mutex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// 全局有界 LRU：`tool_call_id -> (canonical_session_id, updated_ts)`
/// 用于客户端触发上下文自动压缩（`<compacted-summary>` 改写 `contents[0]`）或容器重启后，
/// 凭借保留下来的历史 `functionCall.id` / `tool_use.id` 无缝继承原会话指纹，防止中途换号触发 403。
const TOOL_SESSION_MAP_CAP: usize = 10_000;
const TOOL_SESSION_TTL_SECS: i64 = 7 * 24 * 3600;
const MIN_UNIQUE_TOOL_ID_LEN: usize = 12;

fn tool_session_disk_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    crate::modules::account::get_data_dir()
        .ok()
        .map(|d| d.join("tool_session_map.json"))
}

pub fn load_tool_session_map_from_path(
    path: &Path,
    target: &mut LruCache<String, (String, i64)>,
    now: i64,
) -> usize {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return 0;
    };
    let Ok(map) = serde_json::from_str::<HashMap<String, (String, i64)>>(&raw) else {
        return 0;
    };
    let mut entries: Vec<(String, (String, i64))> = map
        .into_iter()
        .filter(|(k, (v, ts))| {
            k.len() >= MIN_UNIQUE_TOOL_ID_LEN && !v.is_empty() && now - *ts <= TOOL_SESSION_TTL_SECS
        })
        .collect();
    entries.sort_by_key(|(_, (_, ts))| *ts);
    let mut restored = 0usize;
    for (k, val) in entries {
        target.put(k, val);
        restored += 1;
    }
    restored
}

pub fn save_tool_session_map_to_path(
    path: &Path,
    source: &LruCache<String, (String, i64)>,
    now: i64,
) {
    let snapshot: HashMap<String, (String, i64)> = source
        .iter()
        .filter(|(_, (_, ts))| now - *ts <= TOOL_SESSION_TTL_SECS)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if let Ok(json) = serde_json::to_string(&snapshot) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &json).is_ok() {
            if std::fs::rename(&tmp, path).is_err() {
                let _ = std::fs::write(path, json);
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }
}

fn tool_session_map() -> &'static Mutex<LruCache<String, (String, i64)>> {
    static MAP: OnceLock<Mutex<LruCache<String, (String, i64)>>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut cache = LruCache::new(NonZeroUsize::new(TOOL_SESSION_MAP_CAP).unwrap());
        if let Some(path) = tool_session_disk_path() {
            let now = chrono::Utc::now().timestamp();
            let restored = load_tool_session_map_from_path(&path, &mut cache, now);
            if restored > 0 {
                tracing::info!(
                    "[SessionManager] Restored {} persisted tool_call_id->session binding(s) from disk",
                    restored
                );
            }
        }
        Mutex::new(cache)
    })
}

fn resolve_or_register_session_via_tool_ids(raw_sid: String, tool_ids: &[String]) -> String {
    if tool_ids.is_empty() {
        return raw_sid;
    }

    let now = chrono::Utc::now().timestamp();
    let mut changed = false;
    let resolved = {
        let mut map = tool_session_map().lock();
        let mut canonical_sid: Option<String> = None;
        for tid in tool_ids {
            if tid.len() < MIN_UNIQUE_TOOL_ID_LEN {
                continue;
            }
            if let Some((existing, ts)) = map.get(tid) {
                if now - *ts <= TOOL_SESSION_TTL_SECS {
                    canonical_sid = Some(existing.clone());
                    break;
                }
            }
        }

        let resolved = match canonical_sid {
            Some(prev_sid) => {
                if prev_sid != raw_sid {
                    tracing::info!(
                        "[SessionManager] Inherited session_id {} (replacing {}) via overlapping tool_call_id across context compaction",
                        prev_sid,
                        raw_sid
                    );
                }
                prev_sid
            }
            None => raw_sid,
        };

        for tid in tool_ids {
            if tid.len() >= MIN_UNIQUE_TOOL_ID_LEN {
                let prev = map.put(tid.clone(), (resolved.clone(), now));
                if prev.map(|(s, _)| s).as_deref() != Some(resolved.as_str()) {
                    changed = true;
                }
            }
        }

        if changed {
            if let Some(path) = tool_session_disk_path() {
                save_tool_session_map_to_path(&path, &map, now);
            }
        }

        resolved
    };

    resolved
}

fn extract_claude_tool_call_ids(request: &ClaudeRequest) -> Vec<String> {
    let mut ids = Vec::new();
    for msg in &request.messages {
        if let MessageContent::Array(blocks) = &msg.content {
            for block in blocks {
                match block {
                    ContentBlock::ToolUse { id, .. } if id.len() >= MIN_UNIQUE_TOOL_ID_LEN => {
                        ids.push(id.clone());
                    }
                    ContentBlock::ToolResult { tool_use_id, .. }
                        if tool_use_id.len() >= MIN_UNIQUE_TOOL_ID_LEN =>
                    {
                        ids.push(tool_use_id.clone());
                    }
                    _ => {}
                }
            }
        }
    }
    ids
}

fn extract_openai_tool_call_ids(request: &OpenAIRequest) -> Vec<String> {
    let mut ids = Vec::new();
    for msg in &request.messages {
        if let Some(tcs) = &msg.tool_calls {
            for tc in tcs {
                if tc.id.len() >= MIN_UNIQUE_TOOL_ID_LEN {
                    ids.push(tc.id.clone());
                }
            }
        }
        if let Some(tcid) = &msg.tool_call_id {
            if tcid.len() >= MIN_UNIQUE_TOOL_ID_LEN {
                ids.push(tcid.clone());
            }
        }
    }
    ids
}

fn extract_gemini_tool_call_ids(request: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    if let Some(contents) = request.get("contents").and_then(|v| v.as_array()) {
        for content in contents {
            if let Some(parts) = content.get("parts").and_then(|v| v.as_array()) {
                for part in parts {
                    if let Some(id) = part
                        .get("functionCall")
                        .and_then(|fc| fc.get("id"))
                        .and_then(|v| v.as_str())
                    {
                        if id.len() >= MIN_UNIQUE_TOOL_ID_LEN {
                            ids.push(id.to_string());
                        }
                    }
                    if let Some(id) = part
                        .get("functionResponse")
                        .and_then(|fr| fr.get("id"))
                        .and_then(|v| v.as_str())
                    {
                        if id.len() >= MIN_UNIQUE_TOOL_ID_LEN {
                            ids.push(id.to_string());
                        }
                    }
                }
            }
        }
    }
    ids
}

/// 会话管理器工具
pub struct SessionManager;

impl SessionManager {
    /// 根据 Claude 请求生成稳定的会话指纹 (Session Fingerprint)
    ///
    /// 设计理念:
    /// - 只哈希第一条用户消息内容,不混入模型名称或时间戳
    /// - 确保同一对话的所有轮次使用相同的 session_id
    /// - 最大化 prompt caching 的命中率
    ///
    /// 优先级:
    /// 1. metadata.user_id (客户端显式提供)
    /// 2. 第一条用户消息的 SHA256 哈希
    pub fn extract_session_id(request: &ClaudeRequest) -> String {
        // 1. 优先使用 metadata 中的 user_id
        if let Some(metadata) = &request.metadata {
            if let Some(user_id) = &metadata.user_id {
                if !user_id.is_empty() && !user_id.contains("session-") {
                    tracing::debug!("[SessionManager] Using explicit user_id: {}", user_id);
                    return user_id.clone();
                }
            }
        }

        // 2. 备选方案：基于第一条用户消息的 SHA256 哈希
        let mut hasher = Sha256::new();

        let mut content_found = false;
        for msg in &request.messages {
            if msg.role != "user" {
                continue;
            }

            let text = match &msg.content {
                MessageContent::String(s) => s.clone(),
                MessageContent::Array(blocks) => blocks
                    .iter()
                    .filter_map(|block| match block {
                        crate::proxy::mappers::claude::models::ContentBlock::Text { text } => {
                            Some(text.as_str())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
            };

            let clean_text = text.trim();
            // [FIX #1732] 降低准入门槛 (10 -> 3)，确保即使是短消息也会生成稳定的会话锚点
            // 同时排除包含系统标志的消息，防止因为协议注入导致的 ID 漂移
            if clean_text.len() >= 3
                && !clean_text.contains("<system-reminder>")
                && !clean_text.contains("[System")
            {
                hasher.update(clean_text.as_bytes());
                content_found = true;
                break; // 始终锚定第一条有效用户消息
            }
        }

        if !content_found {
            // 如果没找到有意义的内容，退化为对最后一条消息进行哈希
            if let Some(last_msg) = request.messages.last() {
                hasher.update(format!("{:?}", last_msg.content).as_bytes());
            }
        }

        let hash = format!("{:x}", hasher.finalize());
        let raw_sid = format!("sid-{}", &hash[..16]);
        let tool_ids = extract_claude_tool_call_ids(request);
        let sid = resolve_or_register_session_via_tool_ids(raw_sid, &tool_ids);

        tracing::debug!(
            "[SessionManager] Generated session_id: {} (content_found: {}, model: {})",
            sid,
            content_found,
            request.model
        );
        sid
    }

    /// 根据 OpenAI 请求生成稳定的会话指纹
    pub fn extract_openai_session_id(request: &OpenAIRequest) -> String {
        let mut hasher = Sha256::new();

        let mut content_found = false;
        for msg in &request.messages {
            if msg.role != "user" {
                continue;
            }
            if let Some(content) = &msg.content {
                let text = match content {
                    OpenAIContent::String(s) => s.clone(),
                    OpenAIContent::Array(blocks) => blocks
                        .iter()
                        .filter_map(|block| match block {
                            crate::proxy::mappers::openai::models::OpenAIContentBlock::Text {
                                text,
                            } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(" "),
                };

                let clean_text = text.trim();
                if !clean_text.is_empty()
                    && !clean_text.contains("<system-reminder>")
                    && !clean_text.contains("[System")
                {
                    hasher.update(clean_text.as_bytes());
                    content_found = true;
                    break;
                }
            }
        }

        if !content_found {
            if let Some(last_msg) = request.messages.last() {
                hasher.update(format!("{:?}", last_msg.content).as_bytes());
            }
        }

        let hash = format!("{:x}", hasher.finalize());
        let raw_sid = format!("sid-{}", &hash[..16]);
        let tool_ids = extract_openai_tool_call_ids(request);
        let sid = resolve_or_register_session_via_tool_ids(raw_sid, &tool_ids);
        tracing::debug!("[SessionManager-OpenAI] Generated fingerprint: {}", sid);
        sid
    }

    /// 根据 Gemini 原生请求 (JSON) 生成稳定的会话指纹
    pub fn extract_gemini_session_id(request: &Value, _model_name: &str) -> String {
        let mut hasher = Sha256::new();

        let mut content_found = false;
        if let Some(contents) = request.get("contents").and_then(|v| v.as_array()) {
            for content in contents {
                if content.get("role").and_then(|v| v.as_str()) != Some("user") {
                    continue;
                }

                if let Some(parts) = content.get("parts").and_then(|v| v.as_array()) {
                    let mut text_parts = Vec::new();
                    for part in parts {
                        if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                            text_parts.push(text);
                        }
                    }

                    let combined_text = text_parts.join(" ");
                    let clean_text = combined_text.trim();
                    if !clean_text.is_empty()
                        && !clean_text.contains("<system-reminder>")
                        && !clean_text.contains("[System")
                    {
                        hasher.update(clean_text.as_bytes());
                        content_found = true;
                        break;
                    }
                }
            }
        }

        if !content_found {
            // 兜底：对整个 Body 进行摘要
            hasher.update(request.to_string().as_bytes());
        }

        let hash = format!("{:x}", hasher.finalize());
        let raw_sid = format!("sid-{}", &hash[..16]);
        let tool_ids = extract_gemini_tool_call_ids(request);
        let sid = resolve_or_register_session_via_tool_ids(raw_sid, &tool_ids);
        tracing::debug!("[SessionManager-Gemini] Generated fingerprint: {}", sid);
        sid
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_gemini_short_first_turn_and_compaction_inherit_session_id() {
        // 1. 短首句（如 "你好" 仅 6 字节）必须在多轮中保持 session_id 稳定不漂移
        let req_short_t1 = json!({
            "contents": [
                { "role": "user", "parts": [{ "text": "你好" }] }
            ]
        });
        let req_short_t2 = json!({
            "contents": [
                { "role": "user", "parts": [{ "text": "你好" }] },
                { "role": "model", "parts": [{ "text": "你好！有什么可以帮你？" }] },
                { "role": "user", "parts": [{ "text": "继续" }] }
            ]
        });
        let sid1 = SessionManager::extract_gemini_session_id(&req_short_t1, "gemini-4-hydrogen-medium");
        let sid2 = SessionManager::extract_gemini_session_id(&req_short_t2, "gemini-4-hydrogen-medium");
        assert_eq!(sid1, sid2, "short first turn ('你好') must anchor a stable session_id");

        // 2. 模拟客户端触发 <compacted-summary> 上下文压缩改写 contents[0]，
        //    但保留了压缩前的 functionCall.id -> 必须继承原 session_id 不换号！
        let shared_call_id = "call_18359828511850179871";
        let req_before_compact = json!({
            "contents": [
                { "role": "user", "parts": [{ "text": "Original checkpoint summary version 1 with long context" }] },
                { "role": "model", "parts": [{ "functionCall": { "id": shared_call_id, "name": "run_code", "args": {} } }] },
                { "role": "user", "parts": [{ "functionResponse": { "id": shared_call_id, "name": "run_code", "response": { "output": "ok" } } }] }
            ]
        });
        let req_after_compact = json!({
            "contents": [
                { "role": "user", "parts": [{ "text": "Rewritten compacted checkpoint summary version 2 completely different text" }] },
                { "role": "model", "parts": [{ "functionCall": { "id": shared_call_id, "name": "run_code", "args": {} } }] },
                { "role": "user", "parts": [{ "functionResponse": { "id": shared_call_id, "name": "run_code", "response": { "output": "ok" } } }] }
            ]
        });
        let sid_before = SessionManager::extract_gemini_session_id(&req_before_compact, "gemini-4-hydrogen-sonar");
        let sid_after = SessionManager::extract_gemini_session_id(&req_after_compact, "gemini-4-hydrogen-sonar");
        assert_eq!(
            sid_before, sid_after,
            "compacted conversation sharing historical functionCall.id must inherit original session_id"
        );
    }
}
