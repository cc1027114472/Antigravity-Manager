use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};
use lru::LruCache;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};

// Node.js proxy uses 2 hours TTL
const SIGNATURE_TTL: Duration = Duration::from_secs(2 * 60 * 60);
const OWNER_TTL_SECS: i64 = 7 * 24 * 3600;
const MIN_SIGNATURE_LENGTH: usize = 50;

// Bounded hard limits for different cache layers (guaranteeing O(1) eviction)
const TOOL_CACHE_LIMIT: usize = 1000;    // Layer 1: Tool-specific signatures
const FAMILY_CACHE_LIMIT: usize = 1000;  // Layer 2: Model family mappings
const SESSION_CACHE_LIMIT: usize = 2000; // Layer 3 & 4: Session-based signatures & reasonings
const OWNER_CACHE_LIMIT: usize = 10_000; // Layer 5: Compact sig_hash -> account_id (persisted)

fn sig_owner_key(signature: &str) -> String {
    let digest = Sha256::digest(signature.as_bytes());
    let hex = format!("{:x}", digest);
    hex[..24].to_string()
}

fn signature_owners_disk_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    crate::modules::account::get_data_dir()
        .ok()
        .map(|d| d.join("signature_owners.json"))
}

pub fn load_signature_owners_from_path(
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
        .filter(|(k, (acc, ts))| !k.is_empty() && !acc.is_empty() && now - *ts <= OWNER_TTL_SECS)
        .collect();
    entries.sort_by_key(|(_, (_, ts))| *ts);
    let mut restored = 0usize;
    for (k, v) in entries {
        target.put(k, v);
        restored += 1;
    }
    restored
}

pub fn save_signature_owners_to_path(
    path: &Path,
    source: &LruCache<String, (String, i64)>,
    now: i64,
) {
    let snapshot: HashMap<String, (String, i64)> = source
        .iter()
        .filter(|(_, (_, ts))| now - *ts <= OWNER_TTL_SECS)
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

/// Cache entry with timestamp for TTL
#[derive(Clone, Debug)]
struct CacheEntry<T> {
    data: T,
    timestamp: SystemTime,
}

/// Specialized entry for session-based signatures to track message count
#[derive(Clone, Debug)]
struct SessionSignatureEntry {
    signature: String,
    message_count: usize,
}

impl<T> CacheEntry<T> {
    fn new(data: T) -> Self {
        Self {
            data,
            timestamp: SystemTime::now(),
        }
    }

    fn is_expired(&self) -> bool {
        self.timestamp.elapsed().unwrap_or(Duration::ZERO) > SIGNATURE_TTL
    }
}

/// Quad-layer bounded LRU signature cache to handle:
/// 1. Signature recovery for tool calls (when clients strip them)
/// 2. Cross-model compatibility checks (preventing Claude signatures on Gemini models)
/// 3. Session-based signature tracking (preventing cross-session pollution)
/// 4. Session-based reasoning history tracking
pub struct SignatureCache {
    /// Layer 1: Tool Use ID -> Thinking Signature
    tool_signatures: Mutex<LruCache<String, CacheEntry<String>>>,

    /// Layer 2: Signature -> Model Family
    thinking_families: Mutex<LruCache<String, CacheEntry<String>>>,

    /// Layer 3: Session ID -> Map of Message Count -> Thinking Signature
    session_signatures: Mutex<LruCache<String, CacheEntry<HashMap<usize, SessionSignatureEntry>>>>,

    /// Layer 4: Session ID -> Assistant Reasoning Text History
    session_reasonings: Mutex<LruCache<String, CacheEntry<Vec<String>>>>,

    /// Layer 5: Signature Hash -> (Originating Account ID, Updated Timestamp)
    signature_owners: Mutex<LruCache<String, (String, i64)>>,

    /// Layer 6: Session ID -> Last Served Account ID (tracks forced cross-account handoffs)
    session_last_account: Mutex<LruCache<String, CacheEntry<String>>>,

    /// Layer 7: Session ID -> Account ID after a confirmed cross-account switch
    session_switched_accounts: Mutex<LruCache<String, CacheEntry<String>>>,
}

impl SignatureCache {
    fn new() -> Self {
        let mut owners_lru = LruCache::new(NonZeroUsize::new(OWNER_CACHE_LIMIT).unwrap());
        if let Some(path) = signature_owners_disk_path() {
            let now = chrono::Utc::now().timestamp();
            let restored = load_signature_owners_from_path(&path, &mut owners_lru, now);
            if restored > 0 {
                tracing::info!(
                    "[SignatureCache] Restored {} persisted signature->account binding(s) from disk",
                    restored
                );
            }
        }
        Self {
            tool_signatures: Mutex::new(LruCache::new(NonZeroUsize::new(TOOL_CACHE_LIMIT).unwrap())),
            thinking_families: Mutex::new(LruCache::new(NonZeroUsize::new(FAMILY_CACHE_LIMIT).unwrap())),
            session_signatures: Mutex::new(LruCache::new(NonZeroUsize::new(SESSION_CACHE_LIMIT).unwrap())),
            session_reasonings: Mutex::new(LruCache::new(NonZeroUsize::new(SESSION_CACHE_LIMIT).unwrap())),
            signature_owners: Mutex::new(owners_lru),
            session_last_account: Mutex::new(LruCache::new(NonZeroUsize::new(SESSION_CACHE_LIMIT).unwrap())),
            session_switched_accounts: Mutex::new(LruCache::new(NonZeroUsize::new(SESSION_CACHE_LIMIT).unwrap())),
        }
    }

    /// Global singleton instance
    pub fn global() -> &'static SignatureCache {
        static INSTANCE: OnceLock<SignatureCache> = OnceLock::new();
        INSTANCE.get_or_init(SignatureCache::new)
    }

    /// Store a tool call signature with strict LRU hard-cap eviction
    pub fn cache_tool_signature(&self, tool_use_id: &str, signature: String) {
        if signature.len() < MIN_SIGNATURE_LENGTH {
            return;
        }

        let mut cache = self.tool_signatures.lock();
        tracing::debug!(
            "[SignatureCache] Caching tool signature for id: {}",
            tool_use_id
        );
        cache.put(tool_use_id.to_string(), CacheEntry::new(signature));
    }

    /// Retrieve a signature for a tool_use_id with O(1) access and TTL verification
    pub fn get_tool_signature(&self, tool_use_id: &str) -> Option<String> {
        let mut cache = self.tool_signatures.lock();
        if let Some(entry) = cache.get(tool_use_id) {
            if !entry.is_expired() {
                tracing::debug!(
                    "[SignatureCache] Hit tool signature for id: {}",
                    tool_use_id
                );
                return Some(entry.data.clone());
            } else {
                tracing::debug!(
                    "[SignatureCache] Tool signature expired for id: {}",
                    tool_use_id
                );
            }
        } else {
            return None;
        }
        // If expired, pop from LRU
        cache.pop(tool_use_id);
        None
    }

    /// Store model family for a signature with strict LRU hard-cap eviction
    pub fn cache_thinking_family(&self, signature: String, family: String) {
        if signature.len() < MIN_SIGNATURE_LENGTH {
            return;
        }

        let mut cache = self.thinking_families.lock();
        tracing::debug!(
            "[SignatureCache] Caching thinking family for sig (len={}): {}",
            signature.len(),
            family
        );
        cache.put(signature, CacheEntry::new(family));
    }

    /// Get model family for a signature with O(1) access and TTL verification
    pub fn get_signature_family(&self, signature: &str) -> Option<String> {
        let mut cache = self.thinking_families.lock();
        if let Some(entry) = cache.get(signature) {
            if !entry.is_expired() {
                return Some(entry.data.clone());
            } else {
                tracing::debug!("[SignatureCache] Signature family entry expired");
            }
        } else {
            return None;
        }
        // If expired, pop from LRU
        cache.pop(signature);
        None
    }

    // ===== Layer 3: Session-based Signature Storage =====

    /// Store the thinking signature for a session at a specific message count.
    /// This is the preferred method for tracking signatures across tool loops.
    pub fn cache_session_signature(
        &self,
        session_id: &str,
        signature: String,
        message_count: usize,
    ) {
        if signature.len() < MIN_SIGNATURE_LENGTH {
            return;
        }

        // 自动记录该 signature 的归属账号（由当前服务该 session 的账号决定）
        if let Some(owner_account_id) = self.get_session_last_account(session_id) {
            self.cache_signature_owner(&signature, &owner_account_id);
        }

        let mut cache = self.session_signatures.lock();
        if let Some(entry) = cache.get_mut(session_id) {
            // Update timestamp to refresh TTL
            entry.timestamp = SystemTime::now();

            // Detect if a rewind happened: remove future signatures
            entry.data.retain(|&mc, _| {
                if mc > message_count {
                    tracing::info!(
                        "[SignatureCache] Rewind detected for {} at count {}: removing future signature at count {}.",
                        session_id,
                        message_count,
                        mc
                    );
                    false
                } else {
                    true
                }
            });

            let should_store = match entry.data.get(&message_count) {
                None => true,
                Some(existing) => signature.len() > existing.signature.len(),
            };

            if should_store {
                tracing::debug!(
                    "[SignatureCache] Session {} (msg_count={}) -> storing signature (len={})",
                    session_id,
                    message_count,
                    signature.len()
                );
                entry.data.insert(
                    message_count,
                    SessionSignatureEntry {
                        signature,
                        message_count,
                    },
                );
            }
        } else {
            // Not in cache yet, create new entry and put
            let mut data = HashMap::new();
            data.insert(
                message_count,
                SessionSignatureEntry {
                    signature,
                    message_count,
                },
            );
            cache.put(session_id.to_string(), CacheEntry::new(data));
        }
    }

    /// Retrieve the latest thinking signature for a session.
    /// Returns None if not found or expired.
    pub fn get_session_signature(&self, session_id: &str) -> Option<String> {
        let mut cache = self.session_signatures.lock();
        if let Some(entry) = cache.get(session_id) {
            if !entry.is_expired() {
                if let Some(sig_entry) = entry.data.values().max_by_key(|e| e.message_count) {
                    tracing::debug!(
                        "[SignatureCache] Session {} (latest, msg_count={}) -> HIT (len={})",
                        session_id,
                        sig_entry.message_count,
                        sig_entry.signature.len()
                    );
                    return Some(sig_entry.signature.clone());
                }
            } else {
                tracing::debug!("[SignatureCache] Session {} -> EXPIRED", session_id);
            }
        } else {
            return None;
        }
        // If expired, pop from LRU
        cache.pop(session_id);
        None
    }

    // ===== Layer 5-7: Cross-Account Signature Ownership & Handoff Tracking =====

    /// 记录某条 thoughtSignature 对应的签发账号 ID（紧凑哈希索引并落盘持久化）
    pub fn cache_signature_owner(&self, signature: &str, account_id: &str) {
        if signature.len() < MIN_SIGNATURE_LENGTH || account_id.is_empty() {
            return;
        }
        let key = sig_owner_key(signature);
        let now = chrono::Utc::now().timestamp();
        let mut cache = self.signature_owners.lock();
        let prev = cache.put(key, (account_id.to_string(), now));
        if prev.map(|(a, _)| a).as_deref() != Some(account_id) {
            if let Some(path) = signature_owners_disk_path() {
                save_signature_owners_to_path(&path, &cache, now);
            }
        }
    }

    /// 查询某条 thoughtSignature 的签发账号 ID
    pub fn get_signature_owner(&self, signature: &str) -> Option<String> {
        let key = sig_owner_key(signature);
        let now = chrono::Utc::now().timestamp();
        let mut cache = self.signature_owners.lock();
        if let Some((acc, ts)) = cache.get(&key) {
            if now - *ts <= OWNER_TTL_SECS {
                return Some(acc.clone());
            }
        } else {
            return None;
        }
        cache.pop(&key);
        None
    }

    /// 查询某会话最近一次服务的账号 ID
    pub fn get_session_last_account(&self, session_id: &str) -> Option<String> {
        if session_id.is_empty() {
            return None;
        }
        let mut cache = self.session_last_account.lock();
        if let Some(entry) = cache.get(session_id) {
            if !entry.is_expired() {
                return Some(entry.data.clone());
            }
        } else {
            return None;
        }
        cache.pop(session_id);
        None
    }

    /// 登记本次会话将由 `account_id` 服务：
    /// 若该会话此前由另一个账号服务，则自动标记为已发生跨号切换（并清理旧会话级签名缓存），
    /// 返回该会话是否处于跨号切换状态。
    pub fn record_session_account(&self, session_id: &str, account_id: &str) -> bool {
        if session_id.is_empty() || account_id.is_empty() {
            return false;
        }
        let prev = {
            let mut last_cache = self.session_last_account.lock();
            let prev = last_cache
                .get(session_id)
                .filter(|e| !e.is_expired())
                .map(|e| e.data.clone());
            last_cache.put(
                session_id.to_string(),
                CacheEntry::new(account_id.to_string()),
            );
            prev
        };

        if let Some(prev_acc) = prev {
            if prev_acc != account_id {
                tracing::info!(
                    "[SignatureCache] Cross-account handoff detected for session {}: {} -> {}; enabling foreign signature sanitization",
                    session_id,
                    prev_acc,
                    account_id
                );
                self.delete_session_signature(session_id);
                let mut switched = self.session_switched_accounts.lock();
                switched.put(
                    session_id.to_string(),
                    CacheEntry::new(account_id.to_string()),
                );
                return true;
            }
        }

        self.has_session_switched_account(session_id)
    }

    /// 判断该会话是否曾发生过跨号切换（同号始终返回 false，保证 0 改动）
    pub fn has_session_switched_account(&self, session_id: &str) -> bool {
        if session_id.is_empty() {
            return false;
        }
        let mut cache = self.session_switched_accounts.lock();
        if let Some(entry) = cache.get(session_id) {
            if !entry.is_expired() {
                return true;
            }
        } else {
            return false;
        }
        cache.pop(session_id);
        false
    }

    /// Retrieve the thinking signature for a session at a specific message count.
    /// Returns None if not found or expired.
    pub fn get_session_signature_at(
        &self,
        session_id: &str,
        message_count: usize,
    ) -> Option<String> {
        let mut cache = self.session_signatures.lock();
        if let Some(entry) = cache.get(session_id) {
            if !entry.is_expired() {
                if let Some(sig_entry) = entry.data.get(&message_count) {
                    tracing::debug!(
                        "[SignatureCache] Session {} (msg_count={}) -> HIT (len={})",
                        session_id,
                        message_count,
                        sig_entry.signature.len()
                    );
                    return Some(sig_entry.signature.clone());
                }
            } else {
                tracing::debug!("[SignatureCache] Session {} -> EXPIRED", session_id);
            }
        } else {
            return None;
        }
        // If expired, pop from LRU
        cache.pop(session_id);
        None
    }

    // ===== Layer 4: Session Reasoning Text Storage =====

    /// Store reasoning text for a specific assistant turn in a session
    pub fn cache_session_reasoning(&self, session_id: &str, reasoning: String, turn_index: usize) {
        if reasoning.trim().is_empty() {
            return;
        }

        let mut cache = self.session_reasonings.lock();
        if let Some(entry) = cache.get_mut(session_id) {
            entry.timestamp = SystemTime::now();
            if turn_index >= entry.data.len() {
                entry.data.resize(turn_index + 1, String::new());
            }
            let old_len = entry.data[turn_index].len();
            if reasoning.len() > old_len {
                tracing::debug!(
                    "[SignatureCache] Session {} (turn={}) -> caching reasoning text (len: {} -> {})",
                    session_id,
                    turn_index,
                    old_len,
                    reasoning.len()
                );
                entry.data[turn_index] = reasoning;
            }
        } else {
            let mut data = Vec::new();
            data.resize(turn_index + 1, String::new());
            data[turn_index] = reasoning;
            cache.put(session_id.to_string(), CacheEntry::new(data));
        }
    }

    /// Retrieve reasoning text for a specific assistant turn in a session
    pub fn get_session_reasoning(&self, session_id: &str, turn_index: usize) -> Option<String> {
        let mut cache = self.session_reasonings.lock();
        if let Some(entry) = cache.get(session_id) {
            if !entry.is_expired() && turn_index < entry.data.len() {
                let text = &entry.data[turn_index];
                if !text.trim().is_empty() {
                    tracing::debug!(
                        "[SignatureCache] Session {} (turn={}) -> Hit reasoning text cache (len: {})",
                        session_id,
                        turn_index,
                        text.len()
                    );
                    return Some(text.clone());
                }
            }
        } else {
            return None;
        }
        // If expired, pop from LRU
        cache.pop(session_id);
        None
    }

    /// 删除指定会话的缓存签名
    #[allow(dead_code)] // 预留给管理接口或调试使用
    pub fn delete_session_signature(&self, session_id: &str) {
        let mut cache = self.session_signatures.lock();
        if cache.pop(session_id).is_some() {
            tracing::debug!(
                "[SignatureCache] Deleted session signature for: {}",
                session_id
            );
        }
    }

    /// Clear all caches (for testing or manual reset)
    #[allow(dead_code)] // Used in tests
    pub fn clear(&self) {
        self.tool_signatures.lock().clear();
        self.thinking_families.lock().clear();
        self.session_signatures.lock().clear();
        self.session_reasonings.lock().clear();
        self.signature_owners.lock().clear();
        self.session_last_account.lock().clear();
        self.session_switched_accounts.lock().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tool_signature_cache() {
        let cache = SignatureCache::new();
        let sig = "x".repeat(60); // Valid length

        cache.cache_tool_signature("tool_1", sig.clone());
        assert_eq!(cache.get_tool_signature("tool_1"), Some(sig));
        assert_eq!(cache.get_tool_signature("tool_2"), None);
    }

    #[test]
    fn test_min_length() {
        let cache = SignatureCache::new();
        cache.cache_tool_signature("tool_short", "short".to_string());
        assert_eq!(cache.get_tool_signature("tool_short"), None);
    }

    #[test]
    fn test_thinking_family() {
        let cache = SignatureCache::new();
        let sig = "y".repeat(60);

        cache.cache_thinking_family(sig.clone(), "claude".to_string());
        assert_eq!(cache.get_signature_family(&sig), Some("claude".to_string()));
    }

    #[test]
    fn test_session_signature() {
        let cache = SignatureCache::new();
        let sig1 = "a".repeat(60);
        let sig2 = "b".repeat(80); // Longer, should replace
        let sig3 = "c".repeat(40); // Too short, should be ignored

        // Initially empty
        assert!(cache.get_session_signature("sid-test123").is_none());

        // Store first signature
        cache.cache_session_signature("sid-test123", sig1.clone(), 5);
        assert_eq!(
            cache.get_session_signature("sid-test123"),
            Some(sig1.clone())
        );

        // Longer signature should replace (same msg count)
        cache.cache_session_signature("sid-test123", sig2.clone(), 5);
        assert_eq!(
            cache.get_session_signature("sid-test123"),
            Some(sig2.clone())
        );

        // Shorter valid signature should NOT replace (same msg count)
        cache.cache_session_signature("sid-test123", sig1.clone(), 5);
        assert_eq!(
            cache.get_session_signature("sid-test123"),
            Some(sig2.clone())
        );

        // Rewind: Shorter signature MUST replace if message count is lower
        cache.cache_session_signature("sid-test123", sig1.clone(), 3);
        assert_eq!(
            cache.get_session_signature("sid-test123"),
            Some(sig1.clone())
        );

        // Too short signature should be ignored entirely (even if rewind)
        cache.cache_session_signature("sid-test123", sig3, 1);
        assert_eq!(cache.get_session_signature("sid-test123"), Some(sig1));

        // Different session should be isolated
        assert!(cache.get_session_signature("sid-other").is_none());
    }

    #[test]
    fn test_clear_all_caches() {
        let cache = SignatureCache::new();
        let sig = "x".repeat(60);

        cache.cache_tool_signature("tool_1", sig.clone());
        cache.cache_thinking_family(sig.clone(), "model".to_string());
        cache.cache_session_signature("sid-1", sig.clone(), 1);

        assert!(cache.get_tool_signature("tool_1").is_some());
        assert!(cache.get_signature_family(&sig).is_some());
        assert!(cache.get_session_signature("sid-1").is_some());

        cache.clear();

        assert!(cache.get_tool_signature("tool_1").is_none());
        assert!(cache.get_signature_family(&sig).is_none());
        assert!(cache.get_session_signature("sid-1").is_none());
    }

    #[test]
    fn test_lru_hard_capacity_eviction() {
        let cache = SignatureCache::new();
        let sig = "s".repeat(60);

        // Fill tool cache up to TOOL_CACHE_LIMIT + 10
        for i in 0..(TOOL_CACHE_LIMIT + 10) {
            cache.cache_tool_signature(&format!("tool_{}", i), sig.clone());
        }

        // Check that older items were strictly evicted in O(1)
        assert_eq!(cache.get_tool_signature("tool_0"), None);
        assert_eq!(cache.get_tool_signature("tool_9"), None);
        // Latest items must still exist
        assert_eq!(cache.get_tool_signature(&format!("tool_{}", TOOL_CACHE_LIMIT + 9)), Some(sig));
    }
}
