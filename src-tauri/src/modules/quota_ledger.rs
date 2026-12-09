//! Local quota ledger helpers: burn formula + protection from estimated %.
//! Billing keys are official big buckets: `gemini` | `claude` (see model_mapping).

use crate::models::quota::{QuotaBucket, QuotaData, QuotaGroup};
use crate::models::{Account, EstimatedModelQuota, QuotaLedgerConfig, QuotaProtectionConfig};
use crate::proxy::common::model_mapping::{
    migrate_protected_models_set, migrate_to_billing_group_id, normalize_to_billing_group,
    BILLING_CLAUDE, BILLING_GEMINI,
};
use std::collections::HashMap;

/// Apply quota_protection using dual-window (5h & 7d weekly) estimated percentages.
/// Uses `<=` threshold so reserve at exactly threshold is protected.
/// If 5h is triggered, limiting_window is "5h"; if weekly is triggered, limiting_window is "weekly" (weekly has higher severity).
pub fn apply_protection_from_percentages(
    account: &mut Account,
    percentages: &HashMap<String, i32>,
    protection: &QuotaProtectionConfig,
) {
    if !protection.enabled {
        return;
    }
    let threshold = protection.threshold_percentage as i32;

    // Ensure protected_models only contains billing groups going forward
    account.protected_models = migrate_protected_models_set(&account.protected_models);

    for raw_id in &protection.monitored_models {
        let Some(billing_id) = migrate_to_billing_group_id(raw_id) else {
            continue;
        };

        let (p_5h, p_weekly) = if let Some(est) = account.estimated_quotas.get(&billing_id) {
            (est.percentage_5h, est.percentage_weekly)
        } else {
            let p = percentages.get(&billing_id).cloned().unwrap_or(100);
            (p, p)
        };

        let hit_5h = p_5h <= threshold;
        let hit_weekly = p_weekly <= threshold;
        let should_protect = hit_5h || hit_weekly;

        if let Some(est) = account.estimated_quotas.get_mut(&billing_id) {
            if hit_weekly {
                est.limiting_window = Some("weekly".to_string());
                est.percentage = p_weekly;
            } else if hit_5h {
                est.limiting_window = Some("5h".to_string());
                est.percentage = p_5h;
            } else {
                est.limiting_window = Some("5h".to_string());
                est.percentage = p_5h.min(p_weekly);
            }
        }

        if should_protect {
            if !account.protected_models.contains(&billing_id) {
                let reason = if hit_weekly {
                    format!("Weekly {}% <= Thres {}%", p_weekly, threshold)
                } else {
                    format!("5h {}% <= Thres {}%", p_5h, threshold)
                };
                crate::modules::logger::log_info(&format!(
                    "[QuotaLedger] Triggering model protection: {} (Group: {} Reason: {})",
                    account.email, billing_id, reason
                ));
                account.protected_models.insert(billing_id);
            }
        } else if account.protected_models.contains(&billing_id) {
            crate::modules::logger::log_info(&format!(
                "[QuotaLedger] Model protection recovered: {} (Group: {} 5h: {}% Weekly: {}% > Thres: {}%)",
                account.email, billing_id, p_5h, p_weekly, threshold
            ));
            account.protected_models.remove(&billing_id);
        }
    }

    if account.proxy_disabled
        && account
            .proxy_disabled_reason
            .as_ref()
            .map_or(false, |r| r == "quota_protection")
    {
        crate::modules::logger::log_info(&format!(
            "[QuotaLedger] Migrating account {} from account-level to model-level protection",
            account.email
        ));
        account.proxy_disabled = false;
        account.proxy_disabled_reason = None;
        account.proxy_disabled_at = None;
    }
}

/// 时间滑动自愈逻辑：检测 5h 与周限额重置时间。
/// 当本地时间超过 reset_time 时，无需发起网络请求即可自动恢复相应窗口为 100%，
/// 并在没有触发其它限额时解除相应保护。
pub fn check_time_recovery(account: &mut Account, now: i64) -> bool {
    let mut modified = false;
    for (billing, est) in account.estimated_quotas.iter_mut() {
        // 5h 恢复
        if let Some(r5h) = est.reset_time_5h {
            if now >= r5h && est.percentage_5h < 100 {
                // [DEFENSE] 周限额水位线压制：5h 窗口恢复时，最高不可超过当前周限额水位线（总水库约束分水池）
                // 防止周限额只剩 50% 时 5h 盲目报满 100% 造成调度误判和虚假满血
                let ceiling = est.percentage_weekly.clamp(0, 100);
                let new_5h = 100.min(ceiling);
                if est.percentage_5h < new_5h {
                    crate::modules::logger::log_info(&format!(
                        "[QuotaLedger] 5h window reset reached for {} ({}): recovering 5h to {}% (capped by weekly {}%)",
                        account.email, billing, new_5h, ceiling
                    ));
                    est.percentage_5h = new_5h;
                    modified = true;
                }
                est.reset_time_5h = Some(now + 5 * 3600);
            }
        }
        // 周限额恢复
        if let Some(rw) = est.reset_time_weekly {
            if now >= rw && est.percentage_weekly < 100 {
                crate::modules::logger::log_info(&format!(
                    "[QuotaLedger] Weekly window reset reached for {} ({}): auto-recovering weekly to 100%",
                    account.email, billing
                ));
                est.percentage_weekly = 100;
                est.reset_time_weekly = Some(now + 7 * 86400);
                modified = true;
            }
        }
        if modified {
            est.percentage = est.percentage_5h.min(est.percentage_weekly);
            if est.percentage_weekly <= 0 || est.percentage_weekly < est.percentage_5h {
                est.limiting_window = Some("weekly".to_string());
            } else {
                est.limiting_window = Some("5h".to_string());
            }

            // [FIX P0] 检查并解除受保护模型标记，彻底打破时间自愈死锁闭环
            // 当恢复后的有效配额高于安全阈值（10%）时，将该计费组从受保护列表中移除
            let effective = est.percentage;
            if effective > 10 {
                let removed_count = account.protected_models.len();
                account.protected_models.retain(|m| m != billing && !m.starts_with(&format!("{}:", billing)));
                if account.protected_models.len() < removed_count {
                    crate::modules::logger::log_info(&format!(
                        "[QuotaLedger] Account {} billing group {} recovered to {}%: automatically cleared protection lock",
                        account.email, billing, effective
                    ));
                }
            }
        }
    }
    modified
}

/// Build percentage map from estimated_quotas (preferred) or empty.
pub fn estimated_percentage_map(account: &Account) -> HashMap<String, i32> {
    account
        .estimated_quotas
        .iter()
        .filter_map(|(k, v)| {
            let billing = migrate_to_billing_group_id(k).unwrap_or_else(|| k.clone());
            Some((billing, v.percentage))
        })
        .fold(HashMap::new(), |mut acc, (k, pct)| {
            // If duplicates after migration, keep min (conservative)
            let entry = acc.entry(k).or_insert(pct);
            if pct < *entry {
                *entry = pct;
            }
            acc
        })
}

/// Resolve a quota summary bucket (and its parent group display name) to a canonical
/// billing group (`"gemini"` | `"claude"`).
///
/// Official Pro accounts expose a separate `"Gemini 4 Argon"` group
/// (`bucketId: "gemini-argon-wtu-weekly"`). Official docs note Argon quota is separate on Pro plans,
/// so Argon-scoped buckets must not overwrite the shared Flash/Pro `gemini` billing bucket.
fn resolve_quota_group_bucket_billing(group_display_name: &str, bucket_id: &str) -> Option<String> {
    let id = bucket_id.to_lowercase();
    let dn = group_display_name.to_lowercase();
    if id.contains("argon") || dn.contains("argon") {
        return None;
    }
    if id.starts_with("gemini") || id.contains("gemini") {
        return Some(BILLING_GEMINI.to_string());
    }
    if id.starts_with("3p") || id.contains("3p") || id.contains("claude") {
        return Some(BILLING_CLAUDE.to_string());
    }
    if dn.contains("gemini") {
        Some(BILLING_GEMINI.to_string())
    } else if dn.contains("claude") || dn.contains("gpt") || dn.contains("3p") {
        Some(BILLING_CLAUDE.to_string())
    } else {
        None
    }
}

/// Map official quota_groups buckets → billing group percentages.
/// Prefers `5h` window; when weekly is exhausted (<=0%), prefers weekly (aligns with quotaDisplay.ts).
pub fn billing_percentages_from_quota_groups(groups: &[QuotaGroup]) -> HashMap<String, i32> {
    // billing -> (preferred_pct from 5h, weekly_pct, fallback_pct)
    let mut five_h: HashMap<String, i32> = HashMap::new();
    let mut weekly: HashMap<String, i32> = HashMap::new();
    let mut fallback: HashMap<String, i32> = HashMap::new();

    for group in groups {
        for bucket in &group.buckets {
            if let Some(billing) =
                resolve_quota_group_bucket_billing(&group.display_name, &bucket.bucket_id)
            {
                let pct = fraction_to_pct(bucket.remaining_fraction);
                let is_5h = bucket.window.eq_ignore_ascii_case("5h")
                    || bucket.bucket_id.to_lowercase().contains("5h");
                let is_weekly = bucket.window.eq_ignore_ascii_case("weekly")
                    || bucket.bucket_id.to_lowercase().contains("weekly");
                if is_5h {
                    five_h.insert(billing, pct);
                } else if is_weekly {
                    weekly.insert(billing, pct);
                } else {
                    fallback.entry(billing).or_insert(pct);
                }
            }
        }
    }

    let mut out = fallback;
    for (k, v) in five_h {
        out.insert(k, v);
    }
    for (billing, pct) in weekly {
        if pct <= 0 {
            out.insert(billing, pct);
        } else if !out.contains_key(&billing) {
            out.insert(billing, pct);
        }
    }
    out
}

pub fn parse_rfc3339_timestamp(s: &str) -> Option<i64> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(trimmed)
        .map(|dt| dt.timestamp())
        .ok()
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%SZ")
                .map(|dt| dt.and_utc().timestamp())
                .ok()
        })
}

#[derive(Debug, Clone)]
pub struct OnlineDualWindowBucket {
    pub pct_5h: i32,
    pub pct_weekly: i32,
    pub reset_5h: Option<i64>,
    pub reset_weekly: Option<i64>,
}

pub fn extract_dual_window_online_map(quota: &QuotaData) -> HashMap<String, OnlineDualWindowBucket> {
    let mut map: HashMap<String, OnlineDualWindowBucket> = HashMap::new();
    if let Some(ref groups) = quota.quota_groups {
        for group in groups {
            for bucket in &group.buckets {
                let Some(billing) =
                    resolve_quota_group_bucket_billing(&group.display_name, &bucket.bucket_id)
                else {
                    continue;
                };
                let id = bucket.bucket_id.to_lowercase();

                let entry = map.entry(billing).or_insert(OnlineDualWindowBucket {
                    pct_5h: 100,
                    pct_weekly: 100,
                    reset_5h: None,
                    reset_weekly: None,
                });

                let pct = fraction_to_pct(bucket.remaining_fraction);
                let ts = parse_rfc3339_timestamp(&bucket.reset_time);
                let is_5h = bucket.window.eq_ignore_ascii_case("5h") || id.contains("5h");
                let is_weekly = bucket.window.eq_ignore_ascii_case("weekly") || id.contains("weekly");
                if is_5h {
                    entry.pct_5h = pct;
                    entry.reset_5h = ts;
                } else if is_weekly {
                    entry.pct_weekly = pct;
                    entry.reset_weekly = ts;
                }
            }
        }
    }

    // Fallback if quota_groups was absent
    if map.is_empty() {
        map = fallback_model_billing_groups(&quota.models);
    }

    map
}

/// Fallback: aggregate `fetchAvailableModels` entries by billing group (min = conservative).
/// Isolates `gemini-4-argon-*` from the shared Flash/Pro `gemini` bucket whenever any
/// non-Argon Gemini model is present on the account.
fn fallback_model_billing_groups(
    models: &[crate::models::quota::ModelQuota],
) -> HashMap<String, OnlineDualWindowBucket> {
    let mut map: HashMap<String, OnlineDualWindowBucket> = HashMap::new();
    let has_non_argon_gemini = models.iter().any(|m| {
        !m.name.to_lowercase().contains("argon")
            && normalize_to_billing_group(&m.name).as_deref() == Some(BILLING_GEMINI)
    });

    for model in models {
        let lower = model.name.to_lowercase();
        let Some(billing) = normalize_to_billing_group(&model.name) else {
            continue;
        };
        if has_non_argon_gemini && billing == BILLING_GEMINI && lower.contains("argon") {
            continue;
        }
        let ts = parse_rfc3339_timestamp(&model.reset_time);
        let entry = map.entry(billing).or_insert(OnlineDualWindowBucket {
            pct_5h: model.percentage,
            pct_weekly: model.percentage,
            reset_5h: ts,
            reset_weekly: None,
        });
        if model.percentage < entry.pct_5h {
            entry.pct_5h = model.percentage;
            entry.pct_weekly = model.percentage;
            entry.reset_5h = ts;
        }
    }
    map
}

/// 检测 Google 对已被暗封 (`TOS_VIOLATION`) 账号在 `retrieveUserQuotaSummary` 返回的“假 100% 满血”幻象：
/// 当账号此前周配额已处于低水位 (`<= 15%`)、原定周重置时间尚未到期（剩余 `> 1h`），
/// 却突然返回 `5h == 100% && weekly == 100%` 且新周重置时间被异常推迟到原重置时间之后 `> 1h`（通常为 `now + 7d`）时触发。
pub fn is_suspected_phantom_full_quota_recovery(
    prev: &EstimatedModelQuota,
    online: &OnlineDualWindowBucket,
    now: i64,
) -> bool {
    if prev.percentage_weekly > 15 {
        return false;
    }
    if online.pct_weekly < 100 || online.pct_5h < 100 {
        return false;
    }
    let Some(prev_reset_weekly) = prev.reset_time_weekly else {
        return false;
    };
    // 只有原定周重置时间尚未到期（距离原重置还有 > 1 小时）才可能属于未到期异常跳满
    if prev_reset_weekly <= now + 3600 {
        return false;
    }
    match online.reset_weekly {
        // 新返回的周重置时间比原定周重置时间向后推迟超过 1 小时（典型特征：每次刷新都变成 now + 7d）
        Some(new_reset_weekly) => new_reset_weekly > prev_reset_weekly + 3600,
        None => false,
    }
}

/// 执行双窗口在线校准，精确记录本地估算与远程实际的偏差 (delta)，用于防风控保守校验与自学习
pub fn calibrate_account_dual_window(account: &mut Account, quota: &QuotaData) {
    let now = chrono::Utc::now().timestamp();
    let dual_map = extract_dual_window_online_map(quota);
    for (billing_id, online) in dual_map {
        let prev = account.estimated_quotas.get(&billing_id).cloned();
        if let Some(ref p) = prev {
            if is_suspected_phantom_full_quota_recovery(p, &online, now) {
                crate::modules::logger::log_warn(&format!(
                    "[QuotaLedger] Suspected phantom 100% quota on {} ({}): weekly jumped {}% -> 100% while prev reset ({:?}) is still in future and shifted to {:?}. Preserving low quota & protection lock.",
                    account.email,
                    billing_id,
                    p.percentage_weekly,
                    p.reset_time_weekly,
                    online.reset_weekly
                ));
                account.protected_models.insert(billing_id.clone());
                // 同步压制 account.quota 内的展示百分比，避免面板显示假 100% 误导人工开启
                if let Some(ref mut q_mut) = account.quota {
                    let preserved_pct = p.percentage_weekly.clamp(0, 100);
                    let preserved_frac = (preserved_pct as f64) / 100.0;
                    for m in q_mut.models.iter_mut() {
                        if normalize_to_billing_group(&m.name).as_deref()
                            == Some(billing_id.as_str())
                        {
                            m.percentage = preserved_pct;
                        }
                    }
                    if let Some(ref mut groups) = q_mut.quota_groups {
                        for g in groups.iter_mut() {
                            for b in g.buckets.iter_mut() {
                                if resolve_quota_group_bucket_billing(&g.display_name, &b.bucket_id)
                                    .as_deref()
                                    == Some(billing_id.as_str())
                                {
                                    b.remaining_fraction = preserved_frac;
                                }
                            }
                        }
                    }
                }
                continue;
            }

            let d5 = p.percentage_5h - online.pct_5h;
            let dw = p.percentage_weekly - online.pct_weekly;
            crate::modules::logger::log_info(&format!(
                "[QuotaLedger] Calibration delta for {} ({}): 5h delta = {}% (local was {}%, actual is {}%), weekly delta = {}% (local was {}%, actual is {}%)",
                account.email, billing_id, d5, p.percentage_5h, online.pct_5h, dw, p.percentage_weekly, online.pct_weekly
            ));
        }
        let next_entry = crate::models::quota::EstimatedModelQuota::from_online_dual(
            billing_id.clone(),
            online.pct_5h,
            online.pct_weekly,
            online.reset_5h,
            online.reset_weekly,
            now,
            prev.as_ref(),
        );
        account.estimated_quotas.insert(billing_id, next_entry);
    }
}

pub(crate) fn fraction_to_pct(fraction: f64) -> i32 {
    ((fraction * 100.0).round() as i32).clamp(0, 100)
}

/// Build percentage map from online sources using official billing groups.
/// Prefer `quota_groups` (5h); fall back to per-model min within each billing group.
pub fn online_percentage_map(account: &Account) -> HashMap<String, i32> {
    let Some(ref q) = account.quota else {
        return HashMap::new();
    };
    online_percentage_map_from_quota(q)
}

pub fn online_percentage_map_from_quota(quota: &QuotaData) -> HashMap<String, i32> {
    if let Some(ref groups) = quota.quota_groups {
        let from_groups = billing_percentages_from_quota_groups(groups);
        if !from_groups.is_empty() {
            return from_groups;
        }
    }

    fallback_model_billing_groups(&quota.models)
        .into_iter()
        .map(|(billing, bucket)| (billing, bucket.pct_5h))
        .collect()
}

/// Percentages used for protection/selection when ledger may be on/off.
pub fn effective_percentage_map(
    account: &Account,
    ledger: &QuotaLedgerConfig,
) -> HashMap<String, i32> {
    if ledger.enabled && !account.estimated_quotas.is_empty() {
        estimated_percentage_map(account)
    } else {
        online_percentage_map(account)
    }
}

/// Merge legacy fine-grained estimated_quotas into billing-group keys (min remaining).
pub fn migrate_estimated_quotas(
    estimated: HashMap<String, EstimatedModelQuota>,
) -> HashMap<String, EstimatedModelQuota> {
    let mut merged: HashMap<String, EstimatedModelQuota> = HashMap::new();
    for (key, est) in estimated {
        let Some(billing) = migrate_to_billing_group_id(&key) else {
            continue;
        };
        match merged.get_mut(&billing) {
            Some(existing) => {
                if est.percentage < existing.percentage {
                    existing.percentage = est.percentage;
                    existing.percentage_5h = est.percentage_5h;
                    existing.percentage_weekly = est.percentage_weekly;
                    existing.limiting_window = est.limiting_window;
                }
                // Keep more recent calibration metadata when present
                match (existing.last_calibrated_at, est.last_calibrated_at) {
                    (Some(a), Some(b)) if b >= a => {
                        existing.last_online_pct = est.last_online_pct.or(existing.last_online_pct);
                        existing.last_calibrated_at = est.last_calibrated_at;
                    }
                    (None, Some(_)) => {
                        existing.last_online_pct = est.last_online_pct;
                        existing.last_calibrated_at = est.last_calibrated_at;
                    }
                    _ => {}
                }
                existing.model = billing.clone();
            }
            None => {
                merged.insert(
                    billing.clone(),
                    EstimatedModelQuota {
                        model: billing,
                        percentage: est.percentage,
                        percentage_5h: est.percentage_5h,
                        percentage_weekly: est.percentage_weekly,
                        reset_time_5h: est.reset_time_5h,
                        reset_time_weekly: est.reset_time_weekly,
                        delta_5h: est.delta_5h,
                        delta_weekly: est.delta_weekly,
                        limiting_window: est.limiting_window,
                        last_online_pct: est.last_online_pct,
                        last_calibrated_at: est.last_calibrated_at,
                        pending_cu_5h: est.pending_cu_5h,
                        pending_cu_weekly: est.pending_cu_weekly,
                    },
                );
            }
        }
    }
    merged
}

/// Cooldown between online calibrations triggered by local ledger crossing the
/// protection threshold (per account + billing group).
pub const THRESHOLD_CALIBRATE_COOLDOWN_SECS: i64 = 600;

/// Decision for a single burn against the protection threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThresholdCrossDecision {
    /// Local % crossed from above threshold to `<= threshold`.
    pub crossed: bool,
    /// Persist / memory protect immediately (no pending calibrate).
    pub should_protect_now: bool,
    /// Spawn async online calibrate before deciding protection.
    pub should_trigger_calibrate: bool,
}

/// Evaluate burn vs protection threshold.
///
/// - Crossing (`current > threshold` → `new <= threshold`) with protect on:
///   delay protect and trigger calibrate unless cooldown is active (then protect
///   on local estimate as fallback).
/// - Already at/below threshold: protect now, no calibrate.
/// - Protection off: never protect / calibrate from this path.
pub fn evaluate_threshold_cross(
    protection_on: bool,
    current_pct: i32,
    new_pct: i32,
    threshold: i32,
    in_cooldown: bool,
) -> ThresholdCrossDecision {
    if !protection_on {
        return ThresholdCrossDecision {
            crossed: false,
            should_protect_now: false,
            should_trigger_calibrate: false,
        };
    }

    let crossed = current_pct > threshold && new_pct <= threshold;
    if crossed {
        if in_cooldown {
            ThresholdCrossDecision {
                crossed: true,
                should_protect_now: true,
                should_trigger_calibrate: false,
            }
        } else {
            ThresholdCrossDecision {
                crossed: true,
                should_protect_now: false,
                should_trigger_calibrate: true,
            }
        }
    } else {
        ThresholdCrossDecision {
            crossed: false,
            should_protect_now: new_pct <= threshold,
            should_trigger_calibrate: false,
        }
    }
}

/// Whether a previous calibrate timestamp is still inside the cooldown window.
pub fn is_calibrate_cooldown_active(
    last_ts: Option<i64>,
    now_ts: i64,
    cooldown_secs: i64,
) -> bool {
    match last_ts {
        Some(last) => now_ts.saturating_sub(last) < cooldown_secs,
        None => false,
    }
}

pub fn threshold_calibrate_cooldown_key(account_id: &str, billing_group: &str) -> String {
    format!("{}:{}", account_id, billing_group)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::QuotaLedgerConfig;

    #[test]
    fn test_accumulate_and_burn_micro_requests() {
        let cfg = QuotaLedgerConfig::default();
        // 200 input tokens on Claude (multiplier 3.0, w_in 1.0, conservative 1.05)
        // weighted = 200, delta_cu = (200/1000) * 3.0 * 1.05 = 0.63 CU.
        // Sprint capacity = 2500 CU -> 1% = 25.0 CU.
        // 1st request: 0.63 CU -> burn 0%, remainder 0.63 CU.
        let (burn_5h, rem_5h, burn_w, rem_w) = cfg.accumulate_and_burn_dual(
            0.0, 0.0,
            "claude-3-7-sonnet",
            Some(200), Some(0), None,
        );
        assert_eq!(burn_5h, 0);
        assert!((rem_5h - 0.63).abs() < 1e-6);
        assert_eq!(burn_w, 0);
        assert!((rem_w - 0.63).abs() < 1e-6);

        // 39 more identical requests (total 40 * 0.63 = 25.20 CU):
        // 25.20 / 25.0 = 1.008 -> burn 1%, remainder 0.20 CU.
        let (burn_5h_final, rem_5h_final, _, _) = cfg.accumulate_and_burn_dual(
            rem_5h * 39.0, 0.0,
            "claude-3-7-sonnet",
            Some(200), Some(0), None,
        );
        assert_eq!(burn_5h_final, 1);
        assert!((rem_5h_final - 0.20).abs() < 1e-6);
    }

    #[test]
    fn burn_without_usage_uses_min() {
        let cfg = QuotaLedgerConfig::default();
        // default min_burn_pct is 0% (abolished forced 1% floor)
        assert_eq!(cfg.compute_burn_pct("gemini-3.1-pro", None, None, None), 0);
        assert_eq!(
            cfg.compute_burn_pct("gemini-3.1-pro", Some(0), Some(0), Some(0)),
            0
        );

        let mut cfg_custom = QuotaLedgerConfig::default();
        cfg_custom.min_burn_pct = 1;
        assert_eq!(cfg_custom.compute_burn_pct("gemini-3.1-pro", None, None, None), 1);
    }

    #[test]
    fn burn_pro_input_1000_is_one_pct() {
        let cfg = QuotaLedgerConfig::default();
        // ΔCU = 1000/1000 × 1.0 = 1 → ceil(1/500*100) = 1
        assert_eq!(
            cfg.compute_burn_pct("gemini-3.1-pro", Some(1000), Some(0), Some(0)),
            1
        );
    }

    #[test]
    fn burn_cache_subset_not_double_counted() {
        let cfg = QuotaLedgerConfig::default();
        // billable_in=600, cache=400 → (600*1 + 400*0.15)/1000 = 0.66 CU → 1%
        let with_cache =
            cfg.compute_burn_pct("gemini-3.1-pro", Some(1000), Some(0), Some(400));
        assert_eq!(with_cache, 1);

        // Same tokens all as non-cached input would be 1 CU → 1%
        // Larger burn when cache is NOT subtracted (verify subset path is cheaper than full input)
        let mut no_subset = QuotaLedgerConfig::default();
        no_subset.cache_is_subset_of_input = false;
        let double =
            no_subset.compute_burn_pct("gemini-3.1-pro", Some(1000), Some(0), Some(400));
        // (1000*1 + 400*0.15)/1000 = 1.06 CU → ceil(1.06/500*100)=1 still
        // Use bigger numbers to see difference:
        let subset_big =
            cfg.compute_burn_pct("gemini-3.1-pro", Some(200_000), Some(0), Some(160_000));
        // billable=40000 + cache*0.05=8000 → 48 CU * 1.05 conservative = 50.4 CU → ceil(50.4/2500*100)=3
        assert_eq!(subset_big, 3);
        let full_big =
            no_subset.compute_burn_pct("gemini-3.1-pro", Some(200_000), Some(0), Some(160_000));
        // 200k + 8k = 208 CU * 1.05 = 218.4 CU → ceil(218.4/2500*100)=9
        assert_eq!(full_big, 9);
        assert!(full_big > subset_big);
    }

    #[test]
    fn burn_flash_cheaper_than_pro_opus_more() {
        let cfg = QuotaLedgerConfig::default();
        // in=50000, out=0 → weighted CU base = 50 (* 1.05 conservative = 52.5 CU)
        let pro = cfg.compute_burn_pct("gemini-3.1-pro-high", Some(50_000), Some(0), None);
        let flash = cfg.compute_burn_pct("gemini-3-flash", Some(50_000), Some(0), None);
        let opus =
            cfg.compute_burn_pct("claude-opus-4-6-thinking", Some(50_000), Some(0), None);
        // Pro: 52.5 CU → 3%; Flash 0.25× → 13.125 CU → 1%; Opus 8× → 420 CU → 17%
        assert_eq!(pro, 3);
        assert_eq!(flash, 1);
        assert_eq!(opus, 17);
        assert!(flash < pro);
        assert!(opus > pro);
    }

    #[test]
    fn resolve_multiplier_exact_family_fallback() {
        let cfg = QuotaLedgerConfig::default();
        assert!((cfg.resolve_model_multiplier("gemini-3-flash") - 0.25).abs() < 1e-9);
        assert!((cfg.resolve_model_multiplier("claude-sonnet-4-6-thinking") - 3.0).abs() < 1e-9);
        // Family: sonnet via keyword when not exact... wait exact exists for thinking.
        assert!((cfg.resolve_model_multiplier("gemini-4-hydrogen-sonar") - 0.25).abs() < 1e-9);
        assert!((cfg.resolve_model_multiplier("gemini-4-custom") - 0.5).abs() < 1e-9);
        // Unknown model → fallback 1.0
        assert!((cfg.resolve_model_multiplier("some-unknown-model-xyz") - 1.0).abs() < 1e-9);
        // Family flash-lite before flash
        assert!((cfg.resolve_model_multiplier("gemini-custom-flash-lite") - 0.1).abs() < 1e-9);
        // Prefix strip
        assert!(
            (cfg.resolve_model_multiplier("antigravity/gemini-3-flash") - 0.25).abs() < 1e-9
        );
        // image before pro for unmatched image ids
        assert!((cfg.resolve_model_multiplier("nano-banana-image") - 2.0).abs() < 1e-9);
    }

    #[test]
    fn burn_tiny_nonzero_compute_burn_pct_ceils_to_one() {
        let cfg = QuotaLedgerConfig::default();
        // Note: compute_burn_pct calculates standalone burn without an accumulator,
        // so a tiny non-zero delta_cu still ceils to 1%.
        // In actual usage through TokenManager, accumulate_and_burn_dual accumulates micro-CU
        // in pending_cu until >= 1% (5 CU sprint / 15 CU weekly) threshold is reached.
        assert_eq!(
            cfg.compute_burn_pct("gemini-3.1-pro", Some(10), Some(0), None),
            1
        );
    }

    #[test]
    fn burn_output_weighted_higher() {
        let cfg = QuotaLedgerConfig::default();
        // 50_000 out × 3.5 / 1000 = 175 CU * 1.05 = 183.75 CU → ceil(183.75/2500*100) = 8%
        // 50_000 in → 50 CU * 1.05 = 52.5 CU → 3%
        let out_burn =
            cfg.compute_burn_pct("gemini-3.1-pro", Some(0), Some(50_000), None);
        let in_burn =
            cfg.compute_burn_pct("gemini-3.1-pro", Some(50_000), Some(0), None);
        assert_eq!(in_burn, 3);
        assert!(out_burn > in_burn);
        assert_eq!(out_burn, 8);
    }

    #[test]
    fn threshold_cross_delays_protect_and_triggers_calibrate() {
        let d = evaluate_threshold_cross(true, 15, 8, 10, false);
        assert!(d.crossed);
        assert!(!d.should_protect_now);
        assert!(d.should_trigger_calibrate);
    }

    #[test]
    fn threshold_cross_in_cooldown_protects_without_calibrate() {
        let d = evaluate_threshold_cross(true, 15, 8, 10, true);
        assert!(d.crossed);
        assert!(d.should_protect_now);
        assert!(!d.should_trigger_calibrate);
    }

    #[test]
    fn already_below_threshold_protects_no_calibrate() {
        let d = evaluate_threshold_cross(true, 8, 5, 10, false);
        assert!(!d.crossed);
        assert!(d.should_protect_now);
        assert!(!d.should_trigger_calibrate);
    }

    #[test]
    fn protection_off_never_calibrates() {
        let d = evaluate_threshold_cross(false, 15, 8, 10, false);
        assert!(!d.crossed);
        assert!(!d.should_protect_now);
        assert!(!d.should_trigger_calibrate);
    }

    #[test]
    fn calibrate_cooldown_window() {
        assert!(!is_calibrate_cooldown_active(None, 1000, 600));
        assert!(is_calibrate_cooldown_active(Some(500), 1000, 600));
        assert!(!is_calibrate_cooldown_active(Some(300), 1000, 600));
        assert!(is_calibrate_cooldown_active(
            Some(1000),
            1000 + THRESHOLD_CALIBRATE_COOLDOWN_SECS - 1,
            THRESHOLD_CALIBRATE_COOLDOWN_SECS
        ));
        assert!(!is_calibrate_cooldown_active(
            Some(1000),
            1000 + THRESHOLD_CALIBRATE_COOLDOWN_SECS,
            THRESHOLD_CALIBRATE_COOLDOWN_SECS
        ));
    }

    #[test]
    fn protection_uses_le_threshold() {
        let mut account = Account::new(
            "a1".into(),
            "a@test.com".into(),
            crate::models::TokenData::new(
                "x".into(),
                "y".into(),
                3600,
                Some("a@test.com".into()),
                None,
                None,
                false,
                None,
            ),
        );
        let mut pcts = HashMap::new();
        pcts.insert("claude".to_string(), 10);
        let protection = QuotaProtectionConfig {
            enabled: true,
            threshold_percentage: 10,
            monitored_models: vec!["claude".to_string()],
        };
        apply_protection_from_percentages(&mut account, &pcts, &protection);
        assert!(account.protected_models.contains("claude"));

        pcts.insert("claude".to_string(), 11);
        apply_protection_from_percentages(&mut account, &pcts, &protection);
        assert!(!account.protected_models.contains("claude"));
    }

    #[test]
    fn calibrate_from_quota_groups_prefers_5h() {
        use crate::models::quota::{QuotaBucket, QuotaGroup};
        use crate::models::{QuotaData, TokenData};

        let mut account = Account::new(
            "a1".into(),
            "a@test.com".into(),
            TokenData::new(
                "x".into(),
                "y".into(),
                3600,
                Some("a@test.com".into()),
                None,
                None,
                false,
                None,
            ),
        );

        let mut quota = QuotaData::new();
        quota.quota_groups = Some(vec![
            QuotaGroup {
                display_name: "Gemini Models".into(),
                description: None,
                buckets: vec![
                    QuotaBucket {
                        bucket_id: "gemini-weekly".into(),
                        window: "weekly".into(),
                        remaining_fraction: 0.9,
                        reset_time: String::new(),
                        display_name: None,
                        description: None,
                    },
                    QuotaBucket {
                        bucket_id: "gemini-5h".into(),
                        window: "5h".into(),
                        remaining_fraction: 0.42,
                        reset_time: String::new(),
                        display_name: None,
                        description: None,
                    },
                ],
            },
            QuotaGroup {
                display_name: "Claude and GPT models".into(),
                description: None,
                buckets: vec![QuotaBucket {
                    bucket_id: "3p-5h".into(),
                    window: "5h".into(),
                    remaining_fraction: 0.77,
                    reset_time: String::new(),
                    display_name: None,
                    description: None,
                }],
            },
        ]);

        account.calibrate_estimated_from_quota(&quota);
        assert_eq!(
            account.estimated_quotas.get("gemini").map(|e| e.percentage),
            Some(42)
        );
        assert_eq!(
            account.estimated_quotas.get("claude").map(|e| e.percentage),
            Some(77)
        );
    }

    #[test]
    fn calibrate_fallback_models_uses_billing_min() {
        use crate::models::quota::ModelQuota;
        use crate::models::{QuotaData, TokenData};

        let mut account = Account::new(
            "a1".into(),
            "a@test.com".into(),
            TokenData::new(
                "x".into(),
                "y".into(),
                3600,
                Some("a@test.com".into()),
                None,
                None,
                false,
                None,
            ),
        );

        let mut quota = QuotaData::new();
        quota.add_model(ModelQuota {
            name: "gemini-3-flash".into(),
            percentage: 20,
            reset_time: String::new(),
            display_name: None,
            supports_images: None,
            supports_thinking: None,
            thinking_budget: None,
            recommended: None,
            max_tokens: None,
            max_output_tokens: None,
            supported_mime_types: None,
        });
        quota.add_model(ModelQuota {
            name: "gemini-3.1-pro-high".into(),
            percentage: 80,
            reset_time: String::new(),
            display_name: None,
            supports_images: None,
            supports_thinking: None,
            thinking_budget: None,
            recommended: None,
            max_tokens: None,
            max_output_tokens: None,
            supported_mime_types: None,
        });
        quota.add_model(ModelQuota {
            name: "claude-sonnet-4-6".into(),
            percentage: 42,
            reset_time: String::new(),
            display_name: None,
            supports_images: None,
            supports_thinking: None,
            thinking_budget: None,
            recommended: None,
            max_tokens: None,
            max_output_tokens: None,
            supported_mime_types: None,
        });

        account.calibrate_estimated_from_quota(&quota);
        assert_eq!(
            account.estimated_quotas.get("gemini").map(|e| e.percentage),
            Some(20)
        );
        assert_eq!(
            account.estimated_quotas.get("claude").map(|e| e.percentage),
            Some(42)
        );
    }

    #[test]
    fn migrate_estimated_takes_min() {
        let mut legacy = HashMap::new();
        legacy.insert(
            "gemini-3-flash".into(),
            EstimatedModelQuota::from_online("gemini-3-flash".into(), 10, 1),
        );
        legacy.insert(
            "gemini-3-pro-high".into(),
            EstimatedModelQuota::from_online("gemini-3-pro-high".into(), 50, 2),
        );
        let migrated = migrate_estimated_quotas(legacy);
        assert_eq!(migrated.len(), 1);
        assert_eq!(migrated.get("gemini").map(|e| e.percentage), Some(10));
    }

    #[test]
    fn test_weekly_exhausted_overrides_5h_bucket() {
        let groups = vec![QuotaGroup {
            display_name: "Gemini Models".into(),
            description: None,
            buckets: vec![
                QuotaBucket {
                    bucket_id: "gemini-weekly".into(),
                    window: "weekly".into(),
                    remaining_fraction: 0.0,
                    reset_time: "2026-10-01T00:00:00Z".into(),
                    display_name: None,
                    description: None,
                },
                QuotaBucket {
                    bucket_id: "gemini-5h".into(),
                    window: "5h".into(),
                    remaining_fraction: 1.0,
                    reset_time: "2026-09-24T05:00:00Z".into(),
                    display_name: None,
                    description: None,
                },
            ],
        }];

        let map = billing_percentages_from_quota_groups(&groups);
        // Weekly is 0%, so it must override the 5h 100%
        assert_eq!(map.get("gemini"), Some(&0));
    }

    #[test]
    fn test_weekly_healthy_prefers_5h_bucket() {
        let groups = vec![QuotaGroup {
            display_name: "Gemini Models".into(),
            description: None,
            buckets: vec![
                QuotaBucket {
                    bucket_id: "gemini-weekly".into(),
                    window: "weekly".into(),
                    remaining_fraction: 0.5, // 50% weekly remaining
                    reset_time: "2026-10-01T00:00:00Z".into(),
                    display_name: None,
                    description: None,
                },
                QuotaBucket {
                    bucket_id: "gemini-5h".into(),
                    window: "5h".into(),
                    remaining_fraction: 0.85, // 85% in current 5h window
                    reset_time: "2026-09-24T05:00:00Z".into(),
                    display_name: None,
                    description: None,
                },
            ],
        }];

        let map = billing_percentages_from_quota_groups(&groups);
        // Weekly is healthy (50% > 0%), so daily 5h Sprint (85%) must be preferred
        assert_eq!(map.get("gemini"), Some(&85));
    }

    #[test]
    fn test_weekly_exhausted_triggers_protection() {
        use crate::models::TokenData;

        let mut account = Account::new(
            "acc1".into(),
            "test@example.com".into(),
            TokenData::new(
                "x".into(),
                "y".into(),
                3600,
                Some("test@example.com".into()),
                None,
                None,
                false,
                None,
            ),
        );
        let groups = vec![QuotaGroup {
            display_name: "Gemini Models".into(),
            description: None,
            buckets: vec![
                QuotaBucket {
                    bucket_id: "gemini-weekly".into(),
                    window: "weekly".into(),
                    remaining_fraction: 0.0,
                    reset_time: "2026-10-01T00:00:00Z".into(),
                    display_name: None,
                    description: None,
                },
                QuotaBucket {
                    bucket_id: "gemini-5h".into(),
                    window: "5h".into(),
                    remaining_fraction: 1.0,
                    reset_time: "2026-09-24T05:00:00Z".into(),
                    display_name: None,
                    description: None,
                },
            ],
        }];
        let mut quota = QuotaData::default();
        quota.quota_groups = Some(groups);
        account.quota = Some(quota.clone());

        // Calibrate from online quota
        account.calibrate_estimated_from_quota(&quota);
        assert_eq!(account.estimated_quotas.get("gemini").map(|e| e.percentage), Some(0));

        // Protection config with 16% threshold
        let protection = QuotaProtectionConfig {
            enabled: true,
            threshold_percentage: 16,
            monitored_models: vec!["gemini".into(), "claude".into()],
        };

        let percentages = effective_percentage_map(&account, &QuotaLedgerConfig::default());
        apply_protection_from_percentages(&mut account, &percentages, &protection);

        // Gemini should now be protected
        assert!(account.protected_models.contains("gemini"));
    }

    #[test]
    fn test_argon_separate_weekly_bucket_does_not_overwrite_gemini_group() {
        let groups = vec![
            QuotaGroup {
                display_name: "Gemini Models".into(),
                description: None,
                buckets: vec![
                    QuotaBucket {
                        bucket_id: "gemini-weekly".into(),
                        window: "weekly".into(),
                        remaining_fraction: 0.92,
                        reset_time: "2026-11-10T15:42:31Z".into(),
                        display_name: None,
                        description: None,
                    },
                    QuotaBucket {
                        bucket_id: "gemini-5h".into(),
                        window: "5h".into(),
                        remaining_fraction: 0.95,
                        reset_time: "2026-11-04T20:24:19Z".into(),
                        display_name: None,
                        description: None,
                    },
                ],
            },
            QuotaGroup {
                display_name: "Claude and GPT models".into(),
                description: None,
                buckets: vec![
                    QuotaBucket {
                        bucket_id: "3p-weekly".into(),
                        window: "weekly".into(),
                        remaining_fraction: 0.91,
                        reset_time: "2026-11-11T15:49:42Z".into(),
                        display_name: None,
                        description: None,
                    },
                    QuotaBucket {
                        bucket_id: "3p-5h".into(),
                        window: "5h".into(),
                        remaining_fraction: 0.82,
                        reset_time: "2026-11-04T20:49:42Z".into(),
                        display_name: None,
                        description: None,
                    },
                ],
            },
            QuotaGroup {
                display_name: "Gemini 4 Argon".into(),
                description: Some("For paid Pro plans, Argon quota is separate.".into()),
                buckets: vec![QuotaBucket {
                    bucket_id: "gemini-argon-wtu-weekly".into(),
                    window: "weekly".into(),
                    remaining_fraction: 0.0,
                    reset_time: "2026-11-10T15:17:45Z".into(),
                    display_name: None,
                    description: None,
                }],
            },
        ];

        let map = billing_percentages_from_quota_groups(&groups);
        assert_eq!(map.get("gemini"), Some(&95));
        assert_eq!(map.get("claude"), Some(&82));

        let mut quota = QuotaData::default();
        quota.quota_groups = Some(groups);
        let dual = extract_dual_window_online_map(&quota);
        let gemini_dual = dual.get("gemini").expect("gemini dual bucket");
        assert_eq!(gemini_dual.pct_5h, 95);
        assert_eq!(gemini_dual.pct_weekly, 92);
    }

    #[test]
    fn fallback_models_isolate_exhausted_argon_from_shared_gemini_bucket() {
        let mk_model = |name: &str, percentage: i32, reset_time: &str| {
            crate::models::quota::ModelQuota {
                name: name.into(),
                percentage,
                reset_time: reset_time.into(),
                display_name: None,
                supports_images: None,
                supports_thinking: None,
                thinking_budget: None,
                recommended: None,
                max_tokens: None,
                max_output_tokens: None,
                supported_mime_types: None,
            }
        };
        let mut quota = QuotaData::default();
        quota.models = vec![
            mk_model("gemini-3.8-flash-medium", 95, "2026-11-04T20:24:19Z"),
            mk_model("gemini-4-argon-medium", 0, "2026-11-10T15:17:45Z"),
            mk_model("claude-sonnet-4-6", 88, "2026-11-04T20:49:42Z"),
        ];

        let pct_map = online_percentage_map_from_quota(&quota);
        assert_eq!(pct_map.get("gemini"), Some(&95));
        assert_eq!(pct_map.get("claude"), Some(&88));

        let dual = extract_dual_window_online_map(&quota);
        let gemini_dual = dual.get("gemini").expect("gemini dual bucket");
        assert_eq!(gemini_dual.pct_5h, 95);
        assert_eq!(gemini_dual.pct_weekly, 95);
    }

    #[test]
    fn starter_tier_burn_scales_without_affecting_pro_or_ultra() {
        let cfg = QuotaLedgerConfig::default();

        // 1. Pro / Pro · Trial / Ultra / None must behave 100% identically to legacy accumulate_and_burn_dual
        let base = cfg.accumulate_and_burn_dual(
            0.0,
            0.0,
            "gemini-4-hydrogen-sonar",
            Some(50_000),
            Some(4_000),
            None,
        );
        for tier in [
            Some("Google AI Pro"),
            Some("Google AI Pro · Trial"),
            Some("Google AI Ultra"),
            None,
        ] {
            let got = cfg.accumulate_and_burn_dual_for_tier(
                0.0,
                0.0,
                "gemini-4-hydrogen-sonar",
                Some(50_000),
                Some(4_000),
                None,
                tier,
            );
            assert_eq!(got, base, "Pro/Ultra tier {tier:?} must have zero behavior change");
        }

        // 2. Starter tier ("Antigravity Starter Quota") must cross 12% weekly protection within ~15 heavy requests
        let mut pct_weekly = 100i32;
        let mut rem_5h = 0.0f64;
        let mut rem_w = 0.0f64;
        let mut requests_until_protected = 0usize;
        for i in 1..=20 {
            let (_b5, r5, bw, rw) = cfg.accumulate_and_burn_dual_for_tier(
                rem_5h,
                rem_w,
                "gemini-4-hydrogen-sonar",
                Some(50_000),
                Some(4_000),
                None,
                Some("Antigravity Starter Quota"),
            );
            rem_5h = r5;
            rem_w = rw;
            pct_weekly = (pct_weekly - bw).max(0);
            if pct_weekly <= 12 && requests_until_protected == 0 {
                requests_until_protected = i;
            }
        }
        assert!(
            (6..=18).contains(&requests_until_protected),
            "Starter tier should cross 12% protection before exhaustion, got step {requests_until_protected} (pct_weekly={pct_weekly})"
        );
    }

    #[test]
    fn phantom_tos_ban_full_quota_is_blocked_while_due_weekly_reset_recovers() {
        use crate::models::quota::{QuotaBucket, QuotaGroup};
        use crate::models::{QuotaData, TokenData};

        let now = chrono::Utc::now().timestamp();
        let future_6d_rfc = chrono::DateTime::from_timestamp(now + 6 * 86400, 0)
            .unwrap()
            .to_rfc3339();
        let future_7d_rfc = chrono::DateTime::from_timestamp(now + 7 * 86400, 0)
            .unwrap()
            .to_rfc3339();
        let future_5h_rfc = chrono::DateTime::from_timestamp(now + 5 * 3600, 0)
            .unwrap()
            .to_rfc3339();

        let mut account = Account::new(
            "starter-1".into(),
            "starter@test.com".into(),
            TokenData::new(
                "x".into(),
                "y".into(),
                3600,
                Some("starter@test.com".into()),
                None,
                None,
                false,
                None,
            ),
        );

        let protection = QuotaProtectionConfig {
            enabled: true,
            threshold_percentage: 12,
            monitored_models: vec!["gemini".to_string()],
        };

        // Step 1: Account hits 0% weekly quota with 6 days remaining until weekly reset
        let mut exhausted_quota = QuotaData::default();
        exhausted_quota.subscription_tier = Some("Antigravity Starter Quota".into());
        exhausted_quota.quota_groups = Some(vec![QuotaGroup {
            display_name: "Gemini Models".into(),
            description: None,
            buckets: vec![
                QuotaBucket {
                    bucket_id: "gemini-weekly".into(),
                    window: "weekly".into(),
                    remaining_fraction: 0.0,
                    reset_time: future_6d_rfc,
                    display_name: None,
                    description: None,
                },
                QuotaBucket {
                    bucket_id: "gemini-5h".into(),
                    window: "5h".into(),
                    remaining_fraction: 1.0,
                    reset_time: future_5h_rfc.clone(),
                    display_name: None,
                    description: None,
                },
            ],
        }]);
        account.update_quota(exhausted_quota.clone());
        account.calibrate_estimated_from_quota(&exhausted_quota);
        let pcts = effective_percentage_map(&account, &QuotaLedgerConfig::default());
        apply_protection_from_percentages(&mut account, &pcts, &protection);
        assert!(account.protected_models.contains("gemini"));
        assert_eq!(account.estimated_quotas["gemini"].percentage_weekly, 0);

        // Step 2: Overnight TOS ban causes retrieveUserQuotaSummary to return fake 100% + (now + 7d)
        let mut phantom_quota = QuotaData::default();
        phantom_quota.subscription_tier = Some("Antigravity Starter Quota".into());
        phantom_quota.models = vec![crate::models::quota::ModelQuota {
            name: "gemini-4-hydrogen-sonar".into(),
            percentage: 100,
            reset_time: future_5h_rfc.clone(),
            display_name: None,
            supports_images: None,
            supports_thinking: None,
            thinking_budget: None,
            recommended: None,
            max_tokens: None,
            max_output_tokens: None,
            supported_mime_types: None,
        }];
        phantom_quota.quota_groups = Some(vec![QuotaGroup {
            display_name: "Gemini Models".into(),
            description: None,
            buckets: vec![
                QuotaBucket {
                    bucket_id: "gemini-weekly".into(),
                    window: "weekly".into(),
                    remaining_fraction: 1.0,
                    reset_time: future_7d_rfc.clone(),
                    display_name: None,
                    description: None,
                },
                QuotaBucket {
                    bucket_id: "gemini-5h".into(),
                    window: "5h".into(),
                    remaining_fraction: 1.0,
                    reset_time: future_5h_rfc.clone(),
                    display_name: None,
                    description: None,
                },
            ],
        }]);
        account.update_quota(phantom_quota.clone());
        account.calibrate_estimated_from_quota(&phantom_quota);
        let pcts_after_phantom = effective_percentage_map(&account, &QuotaLedgerConfig::default());
        apply_protection_from_percentages(&mut account, &pcts_after_phantom, &protection);

        // Must BLOCK phantom 100% recovery, keep protection lock, and clamp UI display quota back to 0%
        assert!(account.protected_models.contains("gemini"));
        assert_eq!(account.estimated_quotas["gemini"].percentage_weekly, 0);
        assert_eq!(account.quota.as_ref().unwrap().models[0].percentage, 0);

        // Step 3: When the real weekly reset time HAS arrived (reset_time_weekly <= now), 100% recovery MUST succeed
        account
            .estimated_quotas
            .get_mut("gemini")
            .unwrap()
            .reset_time_weekly = Some(now - 60);
        account.update_quota(phantom_quota.clone());
        account.calibrate_estimated_from_quota(&phantom_quota);
        let pcts_after_real_reset =
            effective_percentage_map(&account, &QuotaLedgerConfig::default());
        apply_protection_from_percentages(&mut account, &pcts_after_real_reset, &protection);

        assert!(!account.protected_models.contains("gemini"));
        assert_eq!(account.estimated_quotas["gemini"].percentage_weekly, 100);
    }
}
