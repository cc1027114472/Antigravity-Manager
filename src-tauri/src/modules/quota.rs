use crate::models::QuotaData;
use crate::modules::config;
use rquest;
use serde::{Deserialize, Serialize};
use serde_json::json;

// Quota API endpoints (仅使用官方正式 Daily 端点，禁用易触发 403 风控的 Sandbox 端点与必报 429 的 Prod 端点)
const QUOTA_API_ENDPOINTS: [&str; 1] = [
    "https://daily-cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels",
];

// Quota Summary API endpoints (weekly + 5h grouped quota, 仅使用官方正式 Daily 端点)
const QUOTA_SUMMARY_ENDPOINTS: [&str; 1] = [
    "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary",
];

/// Critical retry threshold: considered near recovery when quota reaches 95%
const NEAR_READY_THRESHOLD: i32 = 95;
const MAX_RETRIES: u32 = 3;
const RETRY_DELAY_SECS: u64 = 30;

/// Build project request payload for quota / models endpoints, falling back to
/// `"aicode-consumers"` when no project_id is cached (matching official captures).
fn build_quota_project_payload(project_id: Option<&str>) -> serde_json::Value {
    let pid = project_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("aicode-consumers");
    json!({ "project": pid })
}

#[derive(Debug, Serialize, Deserialize)]
struct QuotaResponse {
    models: std::collections::HashMap<String, ModelInfo>,
    #[serde(rename = "deprecatedModelIds")]
    deprecated_model_ids: Option<std::collections::HashMap<String, DeprecatedModelInfo>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct DeprecatedModelInfo {
    #[serde(rename = "newModelId")]
    new_model_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct ModelInfo {
    #[serde(rename = "model")]
    model_enum: Option<String>,
    #[serde(rename = "quotaInfo")]
    quota_info: Option<QuotaInfo>,
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    #[serde(rename = "supportsImages")]
    supports_images: Option<bool>,
    #[serde(rename = "supportsThinking")]
    supports_thinking: Option<bool>,
    #[serde(rename = "thinkingBudget")]
    thinking_budget: Option<i32>,
    recommended: Option<bool>,
    #[serde(rename = "maxTokens")]
    max_tokens: Option<i32>,
    #[serde(rename = "maxOutputTokens")]
    max_output_tokens: Option<i32>,
    #[serde(rename = "supportedMimeTypes")]
    supported_mime_types: Option<std::collections::HashMap<String, bool>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct QuotaInfo {
    #[serde(rename = "remainingFraction")]
    remaining_fraction: Option<f64>,
    #[serde(rename = "resetTime")]
    reset_time: Option<String>,
}

// ---- retrieveUserQuotaSummary 响应反序列化结构 ----

#[derive(Debug, Deserialize)]
struct QuotaSummaryResponse {
    groups: Vec<QuotaSummaryGroup>,
}

#[derive(Debug, Deserialize)]
struct QuotaSummaryGroup {
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    description: Option<String>,
    buckets: Vec<QuotaSummaryBucket>,
}

#[derive(Debug, Deserialize)]
struct QuotaSummaryBucket {
    #[serde(rename = "bucketId")]
    bucket_id: Option<String>,
    window: Option<String>,
    #[serde(rename = "remainingFraction")]
    remaining_fraction: Option<f64>,
    #[serde(rename = "resetTime")]
    reset_time: Option<String>,
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LoadProjectResponse {
    #[serde(rename = "cloudaicompanionProject")]
    project_id: Option<String>,
    #[serde(rename = "currentTier")]
    current_tier: Option<Tier>,
    #[serde(rename = "paidTier")]
    paid_tier: Option<Tier>,
    #[serde(rename = "allowedTiers")]
    allowed_tiers: Option<Vec<Tier>>,
    #[serde(rename = "ineligibleTiers")]
    ineligible_tiers: Option<Vec<IneligibleTier>>,
}

#[derive(Debug, Deserialize)]
struct IneligibleTier {
    #[allow(dead_code)]
    #[serde(rename = "reasonCode")]
    reason_code: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Tier {
    #[allow(dead_code)]
    is_default: Option<bool>,
    id: Option<String>,
    #[allow(dead_code)]
    #[serde(rename = "quotaTier")]
    quota_tier: Option<String>,
    name: Option<String>,
    #[allow(dead_code)]
    slug: Option<String>,
}

/// Get shared HTTP Client for quota / loadCodeAssist (Chrome132, same as AI upstream).
/// [STRICT PROXY] 严格代理策略：必须使用健康代理或有效全局上游代理，遇到 Direct 严禁直连并直接返回 Err！
async fn create_standard_client(
    account_id: Option<&str>,
    timeout_secs: u64,
) -> Result<(rquest::Client, crate::proxy::proxy_pool::EgressRoute), String> {
    if let Some(pool) = crate::proxy::proxy_pool::get_global_proxy_pool() {
        let (client, route) = pool
            .get_effective_standard_client_with_route(account_id, timeout_secs)
            .await;
        if route == crate::proxy::proxy_pool::EgressRoute::Direct {
            let err_msg = format!(
                "严格代理策略拦截：账号 {:?} 未匹配到健康代理且上游代理未启用，严禁本地直连！",
                account_id
            );
            crate::modules::logger::log_error(&err_msg);
            return Err(err_msg);
        }
        Ok((client, route))
    } else {
        // 全局代理池未初始化，严格检查全局上游代理
        if let Ok(app_cfg) = crate::modules::config::load_app_config() {
            let up = app_cfg.proxy.upstream_proxy;
            if up.enabled && !up.url.is_empty() {
                return Ok((
                    crate::utils::http::get_standard_client(),
                    crate::proxy::proxy_pool::EgressRoute::Upstream,
                ));
            }
        }
        let err_msg = format!(
            "严格代理策略拦截：全局代理池未初始化且未配置全局上游代理，账号 {:?} 严禁本地直连！",
            account_id
        );
        crate::modules::logger::log_error(&err_msg);
        Err(err_msg)
    }
}

/// Get shared HTTP Client (60s timeout) for quota / loadCodeAssist (Chrome132).
#[allow(dead_code)] // 预留给预热/后台任务调用
async fn create_long_standard_client(
    account_id: Option<&str>,
) -> Result<(rquest::Client, crate::proxy::proxy_pool::EgressRoute), String> {
    create_standard_client(account_id, 60).await
}

const CLOUD_CODE_BASE_URL: &str = "https://daily-cloudcode-pa.googleapis.com";

/// Fetch project ID and subscription tier
async fn fetch_project_id(
    access_token: &str,
    email: &str,
    account_id: Option<&str>,
) -> (Option<String>, Option<String>) {
    if let Some(id) = account_id {
        if let Some(pool) = crate::proxy::proxy_pool::get_global_proxy_pool() {
            if !pool.is_account_proxy_available(id).await {
                crate::modules::logger::log_warn(&format!(
                    "严格代理策略拦截：账号 {} 未绑定健康代理或代理不通 (RED)，跳过 loadCodeAssist 探测",
                    email
                ));
                return (None, None);
            }
            if let Some(elapsed) = pool.dedicated_recovery_elapsed_secs(id) {
                if elapsed < crate::proxy::rate_limit::EGRESS_SETTLE_ALL_TRAFFIC_SECS {
                    crate::modules::logger::log_info(&format!(
                        "⏳ 代理恢复静默期 ({}s < {}s)：跳过账号 {} 的 loadCodeAssist 探测，等待网络完全稳定",
                        elapsed,
                        crate::proxy::rate_limit::EGRESS_SETTLE_ALL_TRAFFIC_SECS,
                        email
                    ));
                    return (None, None);
                }
            }
        }
    }

    let (client, route) = match create_standard_client(account_id, 15).await {
        Ok(res) => res,
        Err(e) => {
            crate::modules::logger::log_warn(&format!(
                "跳过 loadCodeAssist 探测，代理不可用: {}",
                e
            ));
            return (None, None);
        }
    };
    let meta = json!({"metadata": {"ideType": "ANTIGRAVITY"}});

    let account_ua = crate::constants::get_account_user_agent(account_id);
    let load_url = format!("{}/v1internal:loadCodeAssist", CLOUD_CODE_BASE_URL);
    let Ok((rb, go_egress, via_go)) = crate::utils::go_transport::post_with_sidecar_or_fallback(
        &client,
        &load_url,
        account_id,
        "h1",
        false,
        Some(15_000),
    )
    .await else {
        return (None, None);
    };

    let fallback_pid = match &route {
        crate::proxy::proxy_pool::EgressRoute::Pool { entry_id } => Some(entry_id.as_str()),
        _ => None,
    };
    let effective_pid = go_egress.as_deref().or(fallback_pid);

    let res = crate::utils::go_transport::send_checked(
        rb.header(
            rquest::header::USER_AGENT,
            account_ua.as_str(),
        )
        .header(
            rquest::header::AUTHORIZATION,
            format!("Bearer {}", access_token),
        )
        .header(rquest::header::CONTENT_TYPE, "application/json")
        .json(&meta),
        via_go,
        effective_pid,
    )
    .await;

    match res {
        Ok(res) => {
            if res.status().is_success() {
                if let Ok(data) = res.json::<LoadProjectResponse>().await {
                    let project_id = data.project_id.clone();

                    // Core logic: Multi-level fallback for tier extraction
                    // 1. Paid Tier (Google One AI Premium etc.)
                    // 2. Current Tier (If not ineligible)
                    // 3. Allowed Tiers (Restricted/Default proxy access)
                    let mut subscription_tier = data
                        .paid_tier
                        .as_ref()
                        .and_then(|t| t.name.clone())
                        .or_else(|| data.paid_tier.as_ref().and_then(|t| t.id.clone()));

                    let is_ineligible = data.ineligible_tiers.is_some()
                        && !data.ineligible_tiers.as_ref().unwrap().is_empty();

                    if subscription_tier.is_none() {
                        if !is_ineligible {
                            subscription_tier = data
                                .current_tier
                                .as_ref()
                                .and_then(|t| t.name.clone())
                                .or_else(|| data.current_tier.as_ref().and_then(|t| t.id.clone()));
                        } else {
                            // If account is marked as INELIGIBLE, drop to allowedTiers and extract default
                            if let Some(mut allowed) = data.allowed_tiers {
                                if let Some(default_tier) =
                                    allowed.iter_mut().find(|t| t.is_default == Some(true))
                                {
                                    if let Some(name) = &default_tier.name {
                                        subscription_tier = Some(format!("{} (Restricted)", name));
                                    } else if let Some(id) = &default_tier.id {
                                        subscription_tier = Some(format!("{} (Restricted)", id));
                                    }
                                }
                            }
                        }
                    }

                    if let Some(ref tier) = subscription_tier {
                        crate::modules::logger::log_info(&format!(
                            "📊 [{}] Subscription identified successfully: {}",
                            email, tier
                        ));
                    }

                    return (project_id, subscription_tier);
                }
            } else {
                let status = res.status();
                let text = res.text().await.unwrap_or_default();
                crate::modules::logger::log_warn(&format!(
                    "⚠️  [{}] loadCodeAssist failed: Status: {}, Body: {}",
                    email,
                    status,
                    text
                ));
                if status == rquest::StatusCode::FORBIDDEN
                    || text.contains("TOS_VIOLATION")
                    || text.contains("PERMISSION_DENIED")
                    || text.contains("disabled in this account")
                {
                    if let Some(id) = account_id {
                        let _ = crate::modules::account::mark_account_forbidden(
                            id,
                            &format!("loadCodeAssist 403 Forbidden: {}", text),
                        );
                    }
                }
            }
        }
        Err(e) => {
            crate::modules::logger::log_error(&format!(
                "❌ [{}] loadCodeAssist network error: {}",
                email, e
            ));
            if let crate::proxy::proxy_pool::EgressRoute::Pool { entry_id } = &route {
                if let Some(pool) = crate::proxy::proxy_pool::get_global_proxy_pool() {
                    pool.mark_proxy_unhealthy(entry_id).await;
                }
            }
        }
    }

    (None, None)
}

/// Unified entry point for fetching account quota
pub async fn fetch_quota(
    access_token: &str,
    email: &str,
    account_id: Option<&str>,
) -> crate::error::AppResult<(QuotaData, Option<String>)> {
    fetch_quota_with_cache(access_token, email, None, account_id).await
}

/// Fetch quota with cache support
pub async fn fetch_quota_with_cache(
    access_token: &str,
    email: &str,
    cached_project_id: Option<&str>,
    account_id: Option<&str>,
) -> crate::error::AppResult<(QuotaData, Option<String>)> {
    use crate::error::AppError;

    // [STRICT PROXY] 严格代理策略拦截：若账号未绑定健康代理或代理不通，严禁直连，直接返回错误！
    if let Some(id) = account_id {
        if let Some(pool) = crate::proxy::proxy_pool::get_global_proxy_pool() {
            if !pool.is_account_proxy_available(id).await {
                let err_msg = format!("严格代理策略拦截：账号 {} 未绑定健康代理或代理不通 (RED)，严禁本地直连！已跳过刷新该账号配额。", email);
                crate::modules::logger::log_warn(&err_msg);
                return Err(AppError::Network(err_msg, None));
            }
            if let Some(elapsed) = pool.dedicated_recovery_elapsed_secs(id) {
                if elapsed < crate::proxy::rate_limit::EGRESS_SETTLE_ALL_TRAFFIC_SECS {
                    let err_msg = format!(
                        "代理恢复静默期 ({}s < {}s)：暂缓刷新账号 {} 配额，等待代理隧道完全稳定",
                        elapsed,
                        crate::proxy::rate_limit::EGRESS_SETTLE_ALL_TRAFFIC_SECS,
                        email
                    );
                    crate::modules::logger::log_info(&err_msg);
                    return Err(AppError::Network(err_msg, None));
                }
            }
        }
    }

    // Optimization: Skip loadCodeAssist call if project_id is cached to save API quota
    let (project_id, subscription_tier) = if let Some(pid) = cached_project_id {
        (Some(pid.to_string()), None)
    } else {
        fetch_project_id(access_token, email, account_id).await
    };

    // We keep project_id to store in the DB, but we NO LONGER force inject it into payload if it's absent

    let (client, route) = match create_standard_client(account_id, 15).await {
        Ok(res) => res,
        Err(e) => {
            return Err(AppError::Network(e, None));
        }
    };
    let payload = build_quota_project_payload(project_id.as_deref());

    let mut last_error: Option<AppError> = None;

    for (ep_idx, ep_url) in QUOTA_API_ENDPOINTS.iter().enumerate() {
        let has_next = ep_idx + 1 < QUOTA_API_ENDPOINTS.len();
        let (rb, go_egress, via_go) = match crate::utils::go_transport::post_with_sidecar_or_fallback(
            &client,
            *ep_url,
            account_id,
            "h1",
            false,
            Some(15_000),
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                last_error = Some(AppError::Network(e, None));
                continue;
            }
        };

        let fallback_pid = match &route {
            crate::proxy::proxy_pool::EgressRoute::Pool { entry_id } => Some(entry_id.as_str()),
            _ => None,
        };
        let effective_pid = go_egress.as_deref().or(fallback_pid);

        match crate::utils::go_transport::send_checked(
            rb.header(
                rquest::header::USER_AGENT,
                crate::constants::get_account_user_agent(account_id).as_str(),
            )
            .bearer_auth(access_token)
            .header(rquest::header::CONTENT_TYPE, "application/json")
            .json(&payload),
            via_go,
            effective_pid,
        )
        .await
            {
                Ok(response) => {
                    // Convert HTTP error status to AppError
                    if let Err(_) = response.error_for_status_ref() {
                        let status = response.status();

                        // [REMOVED] 不再"剥离 project 后偷偷重试"：403 即为账号真实不可用信号，
                        // 直接走标记禁用/验证封锁的真实路径（对齐上游行为，避免掩盖 USER_PROJECT_DENIED 等真实错误）。
                        if status == rquest::StatusCode::FORBIDDEN {
                            let text = response.text().await.unwrap_or_default();
                            crate::modules::logger::log_warn(&format!(
                                "Account unauthorized (403 Forbidden): {}",
                                text
                            ));
                            let mut q = QuotaData::new();
                            q.is_forbidden = true;
                            q.forbidden_reason = Some(text.clone());
                            q.subscription_tier = subscription_tier.clone();

                            if let Some(id) = account_id {
                                let text_lower = text.to_lowercase();
                                let is_validation = text_lower.contains("validation_required")
                                    || text_lower.contains("verify your account")
                                    || text_lower.contains("validation_url")
                                    || text_lower.contains("appeal_url");

                                if is_validation {
                                    let block_until = chrono::Utc::now().timestamp() + (10 * 60);
                                    let _ = crate::modules::account::mark_account_validation_blocked(
                                        id,
                                        block_until,
                                        &text,
                                    );
                                }
                            }

                            return Ok((q, project_id.clone()));
                        }

                        let text = response.text().await.unwrap_or_default();

                        // 429/5xx: fallback to next endpoint
                        if has_next
                            && (status == rquest::StatusCode::TOO_MANY_REQUESTS
                                || status.is_server_error())
                        {
                            crate::modules::logger::log_warn(&format!(
                                "Quota API {} returned {}, falling back to next endpoint",
                                ep_url, status
                            ));
                            last_error =
                                Some(AppError::Unknown(format!("HTTP {} - {}", status, text)));
                            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                            continue; // 换下一个 endpoint
                        }

                        return Err(AppError::Unknown(format!(
                            "API Error: {} - {}",
                            status, text
                        )));
                    }

                    if ep_idx > 0 {
                        crate::modules::logger::log_info(&format!(
                            "Quota API fallback succeeded at endpoint #{}",
                            ep_idx + 1
                        ));
                    }

                    let quota_response: QuotaResponse =
                        response.json().await.map_err(AppError::from)?;

                    let mut quota_data = QuotaData::new();

                    // Use debug level for detailed info to avoid console noise
                    tracing::debug!("Quota API returned {} models", quota_response.models.len());

                    for (name, info) in quota_response.models {
                        // 动态注册服务端下发的官方 model_enum 与 maxOutputTokens，保证新模型标签零延迟对齐
                        crate::proxy::model_specs::register_dynamic_model_metadata(
                            &name,
                            info.model_enum.as_deref(),
                            info.max_output_tokens.filter(|&v| v > 0).map(|v| v as u64),
                        );

                        if let Some(quota_info) = info.quota_info {
                            let percentage = quota_info
                                .remaining_fraction
                                .map(crate::modules::quota_ledger::fraction_to_pct)
                                .unwrap_or(0);

                            let reset_time = quota_info.reset_time.clone().unwrap_or_default();

                            // Only keep models we care about (exclude internal chat models)
                            if name.starts_with("gemini")
                                || name.starts_with("claude")
                                || name.starts_with("gpt")
                                || name.starts_with("image")
                                || name.starts_with("imagen")
                            {
                                let model_quota = crate::models::quota::ModelQuota {
                                    name,
                                    percentage,
                                    reset_time,
                                    display_name: info.display_name,
                                    supports_images: info.supports_images,
                                    supports_thinking: info.supports_thinking,
                                    thinking_budget: info.thinking_budget,
                                    recommended: info.recommended,
                                    max_tokens: info.max_tokens,
                                    max_output_tokens: info.max_output_tokens,
                                    supported_mime_types: info.supported_mime_types,
                                };
                                quota_data.add_model(model_quota);
                            }
                        }
                    }

                    // Parse deprecated model routing rules
                    if let Some(deprecated) = quota_response.deprecated_model_ids {
                        for (old_id, info) in deprecated {
                            // Register forwarding rules (including those mapping to gemini-pro-agent)
                            quota_data
                                .model_forwarding_rules
                                .insert(old_id, info.new_model_id);
                        }
                    }

                    // Set subscription tier
                    quota_data.subscription_tier = subscription_tier.clone();

                    // Best-effort: fetch grouped quota summary (weekly + 5h windows).
                    // 在 fetchAvailableModels 与 retrieveUserQuotaSummary 之间插入 150..=350ms 微抖动，
                    // 避免两条配额元数据接口 0ms 瞬发连击；失败不阻塞主配额返回。
                    let micro_jitter_ms: u64 = {
                        use rand::Rng;
                        rand::thread_rng().gen_range(150..=350)
                    };
                    tokio::time::sleep(std::time::Duration::from_millis(micro_jitter_ms)).await;
                    quota_data.quota_groups =
                        fetch_quota_summary(access_token, email, project_id.as_deref(), account_id)
                            .await;

                    return Ok((quota_data, project_id.clone()));
                }
                Err(e) => {
                    crate::modules::logger::log_warn(&format!(
                        "Quota API request failed at {}: {}",
                        ep_url, e
                    ));
                    if let crate::proxy::proxy_pool::EgressRoute::Pool { entry_id } = &route {
                        if let Some(pool) = crate::proxy::proxy_pool::get_global_proxy_pool() {
                            pool.mark_proxy_unhealthy(entry_id).await;
                        }
                        // 代理隧道网络报错时已将该节点置 RED，不再在死隧道上重试备用端点
                        return Err(AppError::Network(e, None));
                    }
                    last_error = Some(AppError::Network(e, None));
                    if has_next {
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                    continue; // 网络错误时继续尝试下一个 endpoint
                }
            }
        }

    Err(last_error.unwrap_or_else(|| {
        AppError::Unknown("Quota fetch failed: all endpoints exhausted".to_string())
    }))
}

/// Fetch grouped quota summary (weekly + 5h windows) via retrieveUserQuotaSummary.
///
/// Best-effort: returns `None` on any failure so that the primary 5h quota fetch
/// (fetchAvailableModels) is never blocked by this auxiliary endpoint.
async fn fetch_quota_summary(
    access_token: &str,
    email: &str,
    project_id: Option<&str>,
    account_id: Option<&str>,
) -> Option<Vec<crate::models::quota::QuotaGroup>> {
    if let Some(id) = account_id {
        if let Some(pool) = crate::proxy::proxy_pool::get_global_proxy_pool() {
            if !pool.is_account_proxy_available(id).await {
                return None;
            }
            if let Some(elapsed) = pool.dedicated_recovery_elapsed_secs(id) {
                if elapsed < crate::proxy::rate_limit::EGRESS_SETTLE_ALL_TRAFFIC_SECS {
                    return None;
                }
            }
        }
    }

    let (client, route) = match create_standard_client(account_id, 15).await {
        Ok(res) => res,
        Err(e) => {
            crate::modules::logger::log_warn(&format!(
                "跳过 QuotaSummary 抓取，代理不可用: {}",
                e
            ));
            return None;
        }
    };
    let payload = build_quota_project_payload(project_id);

    for ep_url in QUOTA_SUMMARY_ENDPOINTS.iter() {
        let Ok((rb, go_egress, via_go)) = crate::utils::go_transport::post_with_sidecar_or_fallback(
            &client,
            *ep_url,
            account_id,
            "h1",
            false,
            Some(15_000),
        )
        .await else {
            continue;
        };
        let fallback_pid = match &route {
            crate::proxy::proxy_pool::EgressRoute::Pool { entry_id } => Some(entry_id.as_str()),
            _ => None,
        };
        let effective_pid = go_egress.as_deref().or(fallback_pid);

        let res = crate::utils::go_transport::send_checked(
            rb.header(
                rquest::header::USER_AGENT,
                crate::constants::get_account_user_agent(account_id).as_str(),
            )
            .bearer_auth(access_token)
            .header(rquest::header::CONTENT_TYPE, "application/json")
            .json(&payload),
            via_go,
            effective_pid,
        )
        .await;

        match res {
            Ok(response) => {
                let status = response.status();
                if !status.is_success() {
                    crate::modules::logger::log_warn(&format!(
                        "QuotaSummary API {} returned {}, trying next endpoint",
                        ep_url, status
                    ));
                    // 4xx (非 429) 通常所有端点行为一致,直接退出避免无谓重试
                    if status.is_client_error() && status != rquest::StatusCode::TOO_MANY_REQUESTS {
                        return None;
                    }
                    continue;
                }

                let summary: QuotaSummaryResponse = match response.json().await {
                    Ok(s) => s,
                    Err(e) => {
                        crate::modules::logger::log_warn(&format!(
                            "QuotaSummary JSON parse failed for {}: {}",
                            email, e
                        ));
                        return None;
                    }
                };

                let groups: Vec<crate::models::quota::QuotaGroup> = summary
                    .groups
                    .into_iter()
                    .map(|g| crate::models::quota::QuotaGroup {
                        display_name: g.display_name.unwrap_or_default(),
                        description: g.description,
                        buckets: g
                            .buckets
                            .into_iter()
                            .map(|b| crate::models::quota::QuotaBucket {
                                bucket_id: b.bucket_id.unwrap_or_default(),
                                window: b.window.unwrap_or_default(),
                                remaining_fraction: b.remaining_fraction.unwrap_or(0.0),
                                reset_time: b.reset_time.unwrap_or_default(),
                                display_name: b.display_name,
                                description: b.description,
                            })
                            .collect(),
                    })
                    .collect();

                tracing::debug!("[{}] QuotaSummary fetched {} groups", email, groups.len());
                return Some(groups);
            }
            Err(e) => {
                crate::modules::logger::log_warn(&format!(
                    "QuotaSummary API request failed at {}: {}",
                    ep_url, e
                ));
                continue;
            }
        }
    }

    None
}

/// Internal fetch quota logic
#[allow(dead_code)]
pub async fn fetch_quota_inner(
    access_token: &str,
    email: &str,
) -> crate::error::AppResult<(QuotaData, Option<String>)> {
    fetch_quota_with_cache(access_token, email, None, None).await
}

/// Batch fetch all account quotas (backup functionality)
#[allow(dead_code)]
pub async fn fetch_all_quotas(
    accounts: Vec<(String, String, String)>,
) -> Vec<(String, crate::error::AppResult<QuotaData>)> {
    let mut results = Vec::new();
    for (id, email, access_token) in accounts {
        let res = fetch_quota(&access_token, &email, Some(&id)).await;
        results.push((email, res.map(|(q, _)| q)));
    }
    results
}

/// Get valid token (auto-refresh if expired, synced with TokenManager in-memory pool)
pub async fn get_valid_token_for_warmup(
    account: &crate::models::account::Account,
) -> Result<(String, String), String> {
    let mut account = account.clone();
    let mut refreshed_now = false;

    // 0. 优先与内存 TokenManager 同步最新 Token 与 Project ID，避免重复并发换 Token
    if let Some(tm) = crate::proxy::server::try_get_shared_token_manager() {
        if let Some(mem_tok) = tm.get_token_by_id(&account.id) {
            if !mem_tok.access_token.is_empty()
                && mem_tok.timestamp > account.token.expiry_timestamp
            {
                account.token.access_token = mem_tok.access_token.clone();
                account.token.expires_in = mem_tok.expires_in;
                account.token.expiry_timestamp = mem_tok.timestamp;
            }
            if account
                .token
                .project_id
                .as_deref()
                .map_or(true, |s| s.trim().is_empty())
                && mem_tok
                    .project_id
                    .as_deref()
                    .map_or(false, |s| !s.trim().is_empty())
            {
                account.token.project_id = mem_tok.project_id.clone();
            }
            let now = chrono::Utc::now().timestamp();
            if now
                >= account.token.expiry_timestamp
                    - crate::modules::oauth::TOKEN_REFRESH_SKEW_SECONDS
                || account.token.access_token.is_empty()
            {
                match tm
                    .ensure_token_valid_with_skew(
                        mem_tok,
                        crate::modules::oauth::TOKEN_REFRESH_SKEW_SECONDS,
                    )
                    .await
                {
                    Ok(refreshed_mem) => {
                        if refreshed_mem.access_token != account.token.access_token {
                            refreshed_now = true;
                        }
                        account.token.access_token = refreshed_mem.access_token;
                        account.token.expires_in = refreshed_mem.expires_in;
                        account.token.expiry_timestamp = refreshed_mem.timestamp;
                        account.token.refresh_token = refreshed_mem.refresh_token;
                        if account
                            .token
                            .project_id
                            .as_deref()
                            .map_or(true, |s| s.trim().is_empty())
                        {
                            account.token.project_id = refreshed_mem.project_id;
                        }
                    }
                    Err(e) => {
                        if e.contains("invalid_grant") {
                            account.disabled = true;
                            account.disabled_at = Some(chrono::Utc::now().timestamp());
                            account.disabled_reason = Some(format!("invalid_grant: {}", e));
                            let _ = crate::modules::account::save_account(&account);
                            crate::proxy::server::trigger_account_reload(&account.id);
                        }
                        return Err(e);
                    }
                }
            }
        }
    }

    // Check and auto-refresh token
    let new_token = match crate::modules::oauth::ensure_fresh_token(&account.token, Some(&account.id)).await {
        Ok(t) => t,
        Err(e) => {
            if e.contains("invalid_grant") {
                account.disabled = true;
                account.disabled_at = Some(chrono::Utc::now().timestamp());
                account.disabled_reason = Some(format!("invalid_grant: {}", e));
                let _ = crate::modules::account::save_account(&account);
                crate::proxy::server::trigger_account_reload(&account.id);
            }
            return Err(e);
        }
    };

    // If token changed (meant refreshed), save it
    if new_token.access_token != account.token.access_token {
        refreshed_now = true;
        account.token = new_token;
        if let Err(e) = crate::modules::account::save_account(&account) {
            crate::modules::logger::log_warn(&format!(
                "[Warmup] Failed to save refreshed token: {}",
                e
            ));
        } else {
            crate::modules::logger::log_info(&format!(
                "[Warmup] Successfully refreshed and saved new token for {}",
                account.email
            ));
        }
    }

    if refreshed_now {
        let settle_ms: u64 = {
            use rand::Rng;
            rand::thread_rng().gen_range(300..=700)
        };
        tokio::time::sleep(std::time::Duration::from_millis(settle_ms)).await;
    }

    // Prefer cached project_id when present; only call loadCodeAssist when missing.
    let cached_pid = account
        .token
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let final_pid = if let Some(pid) = cached_pid {
        pid
    } else {
        let (project_id, _) = fetch_project_id(
            &account.token.access_token,
            &account.email,
            Some(&account.id),
        )
        .await;
        project_id.unwrap_or_else(|| "aicode-consumers".to_string())
    };

    Ok((account.token.access_token, final_pid))
}

/// 按官方计费组 (gemini / claude) 去重，每个计费组最多挑选 1 个 100% 代表模型进行预热，
/// 彻底避免单账号并发轰炸 10~15 个细分模型。
fn select_representative_warmup_models(
    models: &[crate::models::quota::ModelQuota],
) -> Vec<(String, String, i32)> {
    let mut best_by_group: std::collections::BTreeMap<String, (String, i32, bool)> =
        std::collections::BTreeMap::new();

    for m in models {
        if m.percentage < 100 {
            continue;
        }
        let lower = m.name.to_lowercase();
        if lower.contains("2.5-") || lower.contains("2-5-") {
            continue;
        }
        let group = crate::proxy::common::model_mapping::normalize_to_billing_group(&m.name)
            .unwrap_or_else(|| m.name.clone());
        let is_image = lower.contains("image");
        match best_by_group.get(&group) {
            None => {
                best_by_group.insert(group, (m.name.clone(), m.percentage, is_image));
            }
            Some((_, _, existing_is_image)) if *existing_is_image && !is_image => {
                // 优先选择同计费组内的标准对话模型而非生图模型
                best_by_group.insert(group, (m.name.clone(), m.percentage, false));
            }
            _ => {}
        }
    }

    best_by_group
        .into_iter()
        .map(|(group, (model_name, pct, _))| (group, model_name, pct))
        .collect()
}

/// Send warmup request via proxy internal API
pub async fn warmup_model_directly(
    access_token: &str,
    model_name: &str,
    project_id: &str,
    email: &str,
    percentage: i32,
    account_id: Option<&str>,
) -> bool {
    // Get currently configured proxy port
    let port = config::load_app_config()
        .map(|c| c.proxy.port)
        .unwrap_or(8045);

    let warmup_url = format!("http://127.0.0.1:{}/internal/warmup", port);
    let mut body = json!({
        "email": email,
        "model": model_name,
        "access_token": access_token,
        "project_id": project_id
    });
    if let Some(id) = account_id.map(str::trim).filter(|s| !s.is_empty()) {
        body["account_id"] = json!(id);
    }

    // Use a no-proxy client for local loopback requests
    // This prevents Docker environments from routing localhost through external proxies
    let client = rquest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .no_proxy()
        .build()
        .unwrap_or_else(|_| rquest::Client::new());
    let resp = client
        .post(&warmup_url)
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await;

    match resp {
        Ok(response) => {
            let status = response.status();
            if status.is_success() {
                crate::modules::logger::log_info(&format!(
                    "[Warmup] ✓ Triggered {} for {} (was {}%)",
                    model_name, email, percentage
                ));
                true
            } else {
                let text = response.text().await.unwrap_or_default();
                crate::modules::logger::log_warn(&format!(
                    "[Warmup] ✗ {} for {} (was {}%): HTTP {} - {}",
                    model_name, email, percentage, status, text
                ));
                false
            }
        }
        Err(e) => {
            crate::modules::logger::log_warn(&format!(
                "[Warmup] ✗ {} for {} (was {}%): {}",
                model_name, email, percentage, e
            ));
            false
        }
    }
}

/// Smart warmup for all accounts
pub async fn warm_up_all_accounts() -> Result<String, String> {
    let mut retry_count = 0;

    loop {
        let all_accounts = crate::modules::account::list_accounts().unwrap_or_default();
        // [FIX] 过滤掉禁用反代/硬禁用以及两个计费组均已在 4h 冷却期内的账号（避免先发网络请求再过滤）
        let target_accounts: Vec<_> = all_accounts
            .into_iter()
            .filter(|a| {
                if a.disabled || a.proxy_disabled || a.is_hard_forbidden() {
                    return false;
                }
                let gemini_cool = crate::modules::scheduler::check_cooldown(
                    &format!("{}:billing:gemini:100", a.email),
                    14400,
                );
                let claude_cool = crate::modules::scheduler::check_cooldown(
                    &format!("{}:billing:claude:100", a.email),
                    14400,
                );
                !(gemini_cool && claude_cool)
            })
            .collect();

        if target_accounts.is_empty() {
            return Ok("No accounts available (or all in 4h warmup cooldown)".to_string());
        }

        crate::modules::logger::log_info(&format!(
            "[Warmup] Screening models for {} accounts...",
            target_accounts.len()
        ));

        let mut warmup_items = Vec::new();
        let mut has_near_ready_models = false;

        // Concurrently fetch quotas (batch size 3, with 1.5~3.0s jitter between batches)
        let batch_size = 3;
        let total_batches = (target_accounts.len() + batch_size - 1) / batch_size;
        for (batch_idx, batch) in target_accounts.chunks(batch_size).enumerate() {
            let mut handles = Vec::new();
            for account in batch {
                let account = account.clone();
                let handle = tokio::spawn(async move {
                    let (token, pid) = match get_valid_token_for_warmup(&account).await {
                        Ok(t) => t,
                        Err(_) => return None,
                    };
                    let existing_tier = account
                        .quota
                        .as_ref()
                        .and_then(|q| q.subscription_tier.clone())
                        .filter(|s| !s.trim().is_empty());
                    let quota = fetch_quota_with_cache(
                        &token,
                        &account.email,
                        Some(&pid),
                        Some(&account.id),
                    )
                    .await
                    .ok()
                    .map(|(mut q, p)| {
                        if q.subscription_tier.is_none() && existing_tier.is_some() {
                            q.subscription_tier = existing_tier;
                        }
                        (q, p)
                    });
                    Some((account.id.clone(), account.email.clone(), token, pid, quota))
                });
                handles.push(handle);
            }

            for handle in handles {
                if let Ok(Some((id, email, token, pid, Some((fresh_quota, _))))) = handle.await {
                    // [FIX] 预热阶段检测到 403 时，使用统一禁用逻辑，确保账号文件和索引同时更新
                    if fresh_quota.is_forbidden {
                        crate::modules::logger::log_warn(&format!(
                            "[Warmup] Account {} returned 403 Forbidden during quota fetch, marking as forbidden",
                            email
                        ));
                        let _ = crate::modules::account::mark_account_forbidden(
                            &id,
                            "Warmup: 403 Forbidden - quota fetch denied",
                        );
                        continue;
                    }
                    // 顺手将已拉取到的最新配额落盘保存，避免白刷一次配额接口
                    let _ = crate::modules::account::update_account_quota(&id, fresh_quota.clone());

                    if fresh_quota
                        .models
                        .iter()
                        .any(|m| m.percentage < 100 && m.percentage >= NEAR_READY_THRESHOLD)
                    {
                        has_near_ready_models = true;
                    }

                    // 按计费组去重：每个账号每个计费组 (gemini / claude) 最多只预热 1 个代表模型
                    for (group, model_to_ping, pct) in
                        select_representative_warmup_models(&fresh_quota.models)
                    {
                        warmup_items.push((
                            id.clone(),
                            email.clone(),
                            group,
                            model_to_ping,
                            token.clone(),
                            pid.clone(),
                            pct,
                        ));
                    }
                }
            }

            if batch_idx + 1 < total_batches {
                let jitter_ms: u64 = {
                    use rand::Rng;
                    rand::thread_rng().gen_range(1500..=3000)
                };
                tokio::time::sleep(tokio::time::Duration::from_millis(jitter_ms)).await;
            }
        }

        if !warmup_items.is_empty() {
            let total_before = warmup_items.len();

            // Filter out billing groups / models warmed up within 4 hours
            warmup_items.retain(|(_, email, group, model, _, _, _)| {
                let group_key = format!("{}:billing:{}:100", email, group);
                let model_key = format!("{}:{}:100", email, model);
                !crate::modules::scheduler::check_cooldown(&group_key, 14400)
                    && !crate::modules::scheduler::check_cooldown(&model_key, 14400)
            });

            if warmup_items.is_empty() {
                let skipped = total_before;
                crate::modules::logger::log_info(&format!(
                    "[Warmup] Returning to frontend: All models in cooldown, skipped {}",
                    skipped
                ));
                return Ok(format!(
                    "All models are in cooldown, skipped {} items",
                    skipped
                ));
            }

            let total = warmup_items.len();
            let skipped = total_before - total;

            if skipped > 0 {
                crate::modules::logger::log_info(&format!(
                    "[Warmup] Skipped {} models in cooldown, preparing to warmup {}",
                    skipped, total
                ));
            }

            crate::modules::logger::log_info(&format!(
                "[Warmup] 🔥 Starting manual warmup for {} billing-group representatives",
                total
            ));

            tokio::spawn(async move {
                let mut success = 0;

                // 严格串行错峰预热（每次间隔 2~4s 随机抖动），绝不对同一账号并发齐射多发 streamGenerateContent
                for (idx, (id, email, group, model, token, pid, pct)) in
                    warmup_items.into_iter().enumerate()
                {
                    if idx > 0 {
                        let jitter_ms: u64 = {
                            use rand::Rng;
                            rand::thread_rng().gen_range(2000..=4000)
                        };
                        tokio::time::sleep(tokio::time::Duration::from_millis(jitter_ms)).await;
                    }
                    if warmup_model_directly(&token, &model, &pid, &email, pct, Some(&id)).await {
                        success += 1;
                        let now_ts = chrono::Utc::now().timestamp();
                        crate::modules::scheduler::record_warmup_history(
                            &format!("{}:billing:{}:100", email, group),
                            now_ts,
                        );
                        crate::modules::scheduler::record_warmup_history(
                            &format!("{}:{}:100", email, model),
                            now_ts,
                        );
                    }
                }

                crate::modules::logger::log_info(&format!(
                    "[Warmup] Warmup task completed: success {}/{}",
                    success, total
                ));
            });
            crate::modules::logger::log_info(&format!(
                "[Warmup] Returning to frontend: Warmup task triggered for {} models",
                total
            ));
            return Ok(format!("Warmup task triggered for {} models", total));
        }

        if has_near_ready_models && retry_count < MAX_RETRIES {
            retry_count += 1;
            crate::modules::logger::log_info(&format!(
                "[Warmup] Critical recovery model detected, waiting {}s to retry ({}/{})",
                RETRY_DELAY_SECS, retry_count, MAX_RETRIES
            ));
            tokio::time::sleep(tokio::time::Duration::from_secs(RETRY_DELAY_SECS)).await;
            continue;
        }

        return Ok("No models need warmup".to_string());
    }
}

/// Warmup for single account
pub async fn warm_up_account(account_id: &str) -> Result<String, String> {
    let accounts = crate::modules::account::list_accounts().unwrap_or_default();
    let account_owned = accounts
        .iter()
        .find(|a| a.id == account_id)
        .cloned()
        .ok_or_else(|| "Account not found".to_string())?;

    if account_owned.disabled || account_owned.proxy_disabled {
        return Err("Account is disabled".to_string());
    }

    let email = account_owned.email.clone();
    let (token, pid) = get_valid_token_for_warmup(&account_owned).await?;
    let (fresh_quota, _) =
        fetch_quota_with_cache(&token, &email, Some(&pid), Some(&account_owned.id))
            .await
            .map_err(|e| format!("Failed to fetch quota: {}", e))?;

    // [FIX] 预热阶段检测到 403 时，使用统一的 mark_account_forbidden 逻辑，
    // 确保账号文件和索引文件同时更新，且前端刷新后能感知到禁用状态
    if fresh_quota.is_forbidden {
        crate::modules::logger::log_warn(&format!(
            "[Warmup] Account {} returned 403 Forbidden during quota fetch, marking as forbidden",
            email
        ));
        let reason = "Warmup: 403 Forbidden - quota fetch denied";
        let _ = crate::modules::account::mark_account_forbidden(account_id, reason);
        return Err("Account is forbidden (403)".to_string());
    }

    // 顺手保存最新配额，避免白刷一次接口
    let mut fresh_quota = fresh_quota;
    if fresh_quota.subscription_tier.is_none() {
        fresh_quota.subscription_tier = account_owned
            .quota
            .as_ref()
            .and_then(|q| q.subscription_tier.clone());
    }
    let _ = crate::modules::account::update_account_quota(account_id, fresh_quota.clone());

    // 按官方计费组 (gemini / claude) 去重，每个计费组最多预热 1 个代表模型
    let models_to_warm = select_representative_warmup_models(&fresh_quota.models);

    if models_to_warm.is_empty() {
        return Ok("No warmup needed".to_string());
    }

    let warmed_count = models_to_warm.len();
    let account_id_clone = account_id.to_string();

    tokio::spawn(async move {
        for (idx, (group, name, pct)) in models_to_warm.into_iter().enumerate() {
            if idx > 0 {
                let jitter_ms: u64 = {
                    use rand::Rng;
                    rand::thread_rng().gen_range(2000..=4000)
                };
                tokio::time::sleep(tokio::time::Duration::from_millis(jitter_ms)).await;
            }
            if warmup_model_directly(&token, &name, &pid, &email, pct, Some(&account_id_clone))
                .await
            {
                let now_ts = chrono::Utc::now().timestamp();
                crate::modules::scheduler::record_warmup_history(
                    &format!("{}:billing:{}:100", email, group),
                    now_ts,
                );
                crate::modules::scheduler::record_warmup_history(
                    &format!("{}:{}:100", email, name),
                    now_ts,
                );
            }
        }
    });

    Ok(format!(
        "Successfully triggered warmup for {} model series",
        warmed_count
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_quota_project_payload_fallback() {
        assert_eq!(
            build_quota_project_payload(None),
            json!({ "project": "aicode-consumers" })
        );
        assert_eq!(
            build_quota_project_payload(Some("  ")),
            json!({ "project": "aicode-consumers" })
        );
        assert_eq!(
            build_quota_project_payload(Some("custom-proj-123")),
            json!({ "project": "custom-proj-123" })
        );
    }

    #[test]
    fn test_fraction_to_pct_rounds_instead_of_truncating() {
        assert_eq!(crate::modules::quota_ledger::fraction_to_pct(0.9466701), 95);
        assert_eq!(crate::modules::quota_ledger::fraction_to_pct(0.996), 100);
        assert_eq!(crate::modules::quota_ledger::fraction_to_pct(0.004), 0);
        assert_eq!(crate::modules::quota_ledger::fraction_to_pct(0.24319573), 24);
    }

    #[test]
    fn test_select_representative_warmup_models_dedups_by_billing_group() {
        use crate::models::quota::ModelQuota;

        let mk = |name: &str, pct: i32| -> ModelQuota {
            serde_json::from_value(json!({
                "name": name,
                "percentage": pct,
                "reset_time": ""
            }))
            .unwrap()
        };
        let models = vec![
            mk("gemini-2.5-flash", 100),
            mk("gemini-3-pro-image", 100),
            mk("gemini-3-flash", 100),
            mk("gemini-3.1-pro-high", 100),
            mk("claude-sonnet-4-6", 100),
            mk("claude-opus-4-6-thinking", 100),
            mk("gpt-oss-120b-medium", 100),
        ];

        let selected = select_representative_warmup_models(&models);
        assert_eq!(selected.len(), 2, "must select at most 1 per billing group");
        let groups: Vec<&str> = selected.iter().map(|(g, _, _)| g.as_str()).collect();
        assert_eq!(groups, vec!["claude", "gemini"]);
        // Gemini group should prefer non-image model over gemini-3-pro-image
        let gemini_model = &selected[1].1;
        assert!(
            !gemini_model.contains("image") && !gemini_model.contains("2.5-"),
            "expected non-image non-2.5 gemini model, got {}",
            gemini_model
        );
    }
}
