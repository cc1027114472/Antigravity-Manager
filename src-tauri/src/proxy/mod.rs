// proxy 模块 - API 反代服务

// 现有模块 (保留)
pub mod account_inflight;
pub mod account_selector;
pub mod config;
pub mod project_resolver;
pub mod security;
pub mod server;
pub mod token_manager;
pub mod toxic_cache;

// 新架构模块
pub mod audio; // 音频处理模块
pub mod auto_recovery; // 429 自动探测自愈调度器
pub mod cache_manager; // Context Cache 管理 (前缀哈希 → cache_id 映射)
pub mod cli_sync; // CLI 配置同步 (v3.3.35)
pub mod common; // 公共工具
pub mod debug_logger;
pub mod droid_sync; // Droid (Factory CLI) 配置同步
pub mod handlers; // API 端点处理器
pub mod http_session_store; // HTTP多轮对话会话历史存储
pub mod mappers; // 协议转换器
pub mod middleware; // Axum 中间件
pub mod model_specs; // 模型规格管理 (v4.1.29)
pub mod monitor; // 监控
pub mod opencode_sync; // OpenCode 配置同步
pub mod providers; // Extra upstream providers (z.ai, etc.)
pub mod proxy_pool; // 代理池管理器
pub mod rate_limit; // 限流跟踪
pub mod session_manager; // 会话指纹管理
pub mod signature_cache; // Signature Cache (v3.3.16)
pub mod sticky_config; // 粘性调度配置
pub mod upstream; // 上游客户端
pub mod zai_vision_mcp; // Built-in Vision MCP server state
pub mod zai_vision_tools; // Built-in Vision MCP tools (z.ai vision API) // 调试日志

pub use account_selector::{
    can_accept_input_tokens, filter_available_candidates, get_account_fatigue_record,
    get_capacity_tier, is_hourly_sweet_spot, is_sweet_spot_for_oversized, record_warm_interaction,
    select_least_used_account, AccountCandidate, AccountSelector, AccountTokenUsage, CapacityTier,
    FatigueReason, FatigueRecord, SoftLimitConfig, DAILY_OUTPUT_TOKEN_SOFT_LIMIT,
    FATIGUE_NAP_MAX_SECS, FATIGUE_NAP_MIN_SECS, HOURLY_OUTPUT_TOKEN_SOFT_LIMIT,
};
pub use auto_recovery::AutoRecoveryScheduler;
pub use config::get_enable_g1_credits;
pub use config::update_enable_g1_credits;
pub use config::update_global_system_prompt_config;
pub use config::update_image_thinking_mode;
pub use config::update_thinking_budget_config;
pub use config::ProxyAuthMode;
pub use config::ProxyConfig;
pub use config::ProxyPoolConfig;
pub use config::SerialPoolConfig;
pub use config::ZaiConfig;
pub use config::ZaiDispatchMode;
#[allow(unused_imports)]
pub use rate_limit::{
    HumanizedPacer, RequestCompletionGuard, RequestFootprint, SlotLeaseGuard, TrafficTier,
    DEFAULT_CONCURRENCY_SLOTS, STICKY_MAX_SLOT_WAIT_MS,
};
pub use security::ProxySecurityConfig;
pub use server::AxumServer;
pub use signature_cache::SignatureCache;
pub use toxic_cache::{
    calculate_fingerprint, check_request_503_cooldown, check_toxic, check_toxic_session,
    clear_request_503, is_tos_or_disabled_error, record_request_503, record_toxic,
    record_toxic_session, ToxicEntry,
};
#[allow(unused_imports)]
pub use token_manager::{AcquiredToken, TokenAcquireError, TokenManager};

#[cfg(test)]
pub mod tests;

pub mod adapters;
