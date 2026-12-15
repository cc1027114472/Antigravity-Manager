// Gemini v1internal 包装/解包
use serde_json::{json, Value};
use tracing::{debug, error, info};

/// 包装请求体为 v1internal 格式
pub fn wrap_request_v2(
    body: &Value,
    project_id: &str,
    mapped_model: &str,
    account_id: Option<&str>,
    session_id: Option<&str>,
    token: Option<&crate::proxy::token_manager::ProxyToken>, // [NEW] 动态规格注入
    token_manager: Option<&std::sync::Arc<crate::proxy::TokenManager>>,
) -> Value {
    // 优先使用传入的 mapped_model，其次尝试从 body 获取
    let original_model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or(mapped_model);

    // 如果 mapped_model 是空的，则使用 original_model
    let final_model_name = if !mapped_model.is_empty() {
        mapped_model
    } else {
        original_model
    };

    // [ADDED v4.1.24] 计算 message_count 供 requestId 使用
    let message_count = body
        .get("contents")
        .and_then(|c| c.as_array())
        .map(|a| a.len())
        .unwrap_or(1);

    // 复制 body 以便修改
    let mut inner_request = body.clone();

    // 深度清理 [undefined] 字符串 (Cherry Studio 等客户端常见注入)
    crate::proxy::mappers::common_utils::deep_clean_undefined(&mut inner_request, 0);

    let compression_level = crate::proxy::config::get_global_compression_level();

    let mut compression_applied = false;
    if compression_level == "high" {
        let tm = token_manager;
        let context_limit = if final_model_name.contains("flash") {
            1_000_000
        } else {
            2_000_000
        };

        let raw_estimated =
            crate::proxy::mappers::context_manager::ContextManager::estimate_gemini_token_usage(
                &inner_request,
            );
        let calibrator = crate::proxy::mappers::estimation_calibrator::get_calibrator();
        let mut estimated_usage = calibrator.calibrate(raw_estimated);
        let mut usage_ratio = estimated_usage as f32 / context_limit as f32;

        let threshold_l1 = crate::proxy::config::get_global_threshold_l1();
        let threshold_l2 = crate::proxy::config::get_global_threshold_l2();
        let threshold_l3 = crate::proxy::config::get_global_threshold_l3();

        let trace_id = format!(
            "gemini_req_{}",
            chrono::Utc::now().timestamp_subsec_millis()
        );

        tracing::info!(
            "[{}] [ContextManager] [Gemini] Context pressure: {:.1}% (raw: {}, calibrated: {} / {}), Calibration factor: {:.2}",
            trace_id, usage_ratio * 100.0, raw_estimated, estimated_usage, context_limit, calibrator.get_factor()
        );

        // ===== Layer 1: Tool Message Trimming =====
        if usage_ratio > threshold_l1 && !compression_applied {
            if crate::proxy::mappers::context_manager::ContextManager::trim_gemini_tool_messages(
                &mut inner_request,
                5,
            ) {
                tracing::info!(
                    "[{}] [Layer-1] [Gemini] Tool trimming triggered (usage: {:.1}%, threshold: {:.1}%)",
                    trace_id, usage_ratio * 100.0, threshold_l1 * 100.0
                );
                compression_applied = true;

                let new_raw = crate::proxy::mappers::context_manager::ContextManager::estimate_gemini_token_usage(&inner_request);
                let new_usage = calibrator.calibrate(new_raw);
                let new_ratio = new_usage as f32 / context_limit as f32;

                tracing::info!(
                    "[{}] [Layer-1] [Gemini] Compression result: {:.1}% → {:.1}% (saved {} tokens)",
                    trace_id,
                    usage_ratio * 100.0,
                    new_ratio * 100.0,
                    estimated_usage - new_usage
                );

                if new_ratio < 0.7 {
                    estimated_usage = new_usage;
                    usage_ratio = new_ratio;
                } else {
                    usage_ratio = new_ratio;
                    compression_applied = false;
                }
            }
        }

        // ===== Layer 2: Thinking Content Compression =====
        if usage_ratio > threshold_l2 && !compression_applied {
            tracing::info!(
                "[{}] [Layer-2] [Gemini] Thinking compression triggered (usage: {:.1}%, threshold: {:.1}%)",
                trace_id, usage_ratio * 100.0, threshold_l2 * 100.0
            );

            if crate::proxy::mappers::context_manager::ContextManager::compress_gemini_thinking_preserve_signature(
                &mut inner_request,
                4,
            ) {
                compression_applied = true;

                let new_raw = crate::proxy::mappers::context_manager::ContextManager::estimate_gemini_token_usage(&inner_request);
                let new_usage = calibrator.calibrate(new_raw);
                let new_ratio = new_usage as f32 / context_limit as f32;

                tracing::info!(
                    "[{}] [Layer-2] [Gemini] Compression result: {:.1}% → {:.1}% (saved {} tokens)",
                    trace_id, usage_ratio * 100.0, new_ratio * 100.0, estimated_usage - new_usage
                );

                usage_ratio = new_ratio;
            }
        }

        // ===== Layer 3: Fork Conversation + XML Summary =====
        if usage_ratio > threshold_l3 && !compression_applied {
            tracing::info!(
                "[{}] [Layer-3] [Gemini] Context pressure ({:.1}%) exceeded threshold ({:.1}%), spawning Fork+Summary in background",
                trace_id, usage_ratio * 100.0, threshold_l3 * 100.0
            );

            let tm_opt = tm.cloned();
            let sid_str = session_id.unwrap_or_default().to_string();
            let body_clone = inner_request.clone();
            let trace_id_clone = trace_id.clone();
            let proj_clone = project_id.to_string();
            let acc_clone = account_id.unwrap_or_default().to_string();

            if let Some(tm_arc) = tm_opt {
                tokio::spawn(async move {
                    match try_compress_gemini_with_summary(
                        &body_clone,
                        &trace_id_clone,
                        &tm_arc,
                        &sid_str,
                        &proj_clone,
                        &acc_clone,
                    )
                    .await
                    {
                        Ok(_) => {
                            tracing::info!(
                                "[{}] [Layer-3] [Gemini] Background Fork+Summary completed successfully",
                                trace_id_clone
                            );
                        }
                        Err(e) => {
                            tracing::error!(
                                "[{}] [Layer-3] [Gemini] Background Fork+Summary failed: {}",
                                trace_id_clone,
                                e
                            );
                        }
                    }
                });
            }
        }
    }

    if compression_level != "disabled" {
        if let Some(contents) = inner_request
            .get_mut("contents")
            .and_then(|c| c.as_array_mut())
        {
            let total_turns = contents.len();
            let protected_last_n = 4;
            let start_protection_idx = total_turns.saturating_sub(protected_last_n);

            for (i, content) in contents.iter_mut().enumerate() {
                if let Some(parts) = content.get_mut("parts").and_then(|p| p.as_array_mut()) {
                    for part in parts {
                        if let Some(obj) = part.as_object_mut() {
                            if compression_level == "medium" || compression_level == "high" {
                                if i < start_protection_idx {
                                    if let Some(text_val) =
                                        obj.get_mut("text").and_then(|t| t.as_str())
                                    {
                                        let cleaned = crate::proxy::mappers::caveman_cleaner::CavemanCleaner::clean(text_val);
                                        if cleaned != text_val {
                                            obj.insert("text".to_string(), json!(cleaned));
                                        }
                                    }
                                }
                            }
                            if let Some(fr) = obj.get_mut("functionResponse") {
                                if let Some(resp_obj) =
                                    fr.get_mut("response").and_then(|r| r.as_object_mut())
                                {
                                    for (_key, val) in resp_obj.iter_mut() {
                                        if let Some(s) = val.as_str() {
                                            let cleaned = crate::proxy::mappers::rtk_cleaner::RtkCleaner::clean(s, 48);
                                            if cleaned != s {
                                                *val = json!(cleaned);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some(contents) = inner_request
        .get_mut("contents")
        .and_then(|c| c.as_array_mut())
    {
        crate::proxy::mappers::common_utils::ensure_paired_tool_call_ids(
            contents,
            "[Gemini-Wrap]",
        );

        let mut used_legacy_session_sig = false;
        let mut used_tool_sigs = std::collections::HashSet::new();

        for content in contents.iter_mut() {
            if let Some(parts) = content.get_mut("parts").and_then(|p| p.as_array_mut()) {
                // 官方并行 functionCall 抓包特征：同一 model 轮次中仅首个 functionCall 携带 thoughtSignature
                let mut turn_has_fc_sig = parts.iter().any(|p| {
                    p.get("functionCall").is_some()
                        && (p.get("thoughtSignature").is_some() || p.get("thought_signature").is_some())
                });
                for part in parts {
                    if let Some(obj) = part.as_object_mut() {
                        // 1. 统一 functionResponse.response 结构为官方 UTF-8 字符串输出
                        if let Some(fr) = obj.get_mut("functionResponse") {
                            if let Some(fr_obj) = fr.as_object_mut() {
                                let resp_val = fr_obj
                                    .entry("response")
                                    .or_insert_with(|| json!({ "output": "" }));
                                crate::proxy::mappers::common_utils::normalize_function_response_object(
                                    resp_val,
                                );
                            }
                        }

                        // 3. 处理 thoughtSignature (兼容客户端传入 thought_signature，但发往上游只保留官方标准驼峰 thoughtSignature)
                        if obj.contains_key("functionCall") {
                            let sig_opt = obj
                                .get("thoughtSignature")
                                .or(obj.get("thought_signature"))
                                .cloned();
                            obj.remove("thought_signature");
                            if let Some(sig) = sig_opt {
                                let normalized_sig = match sig.as_str() {
                                    Some(crate::proxy::mappers::common_utils::RAW_SKIP_THOUGHT_SIGNATURE_VALIDATOR) => {
                                        if final_model_name.to_lowercase().contains("claude") {
                                            None
                                        } else {
                                            Some(json!(crate::proxy::mappers::common_utils::SKIP_THOUGHT_SIGNATURE_VALIDATOR))
                                        }
                                    }
                                    _ => Some(sig),
                                };
                                match normalized_sig {
                                    Some(s) => {
                                        obj.insert("thoughtSignature".to_string(), s);
                                        turn_has_fc_sig = true;
                                    }
                                    None => {
                                        obj.remove("thoughtSignature");
                                    }
                                }
                            } else if !turn_has_fc_sig {
                                // 优先按 functionCall.id 1:1 精确找回该轮次原产的唯一 thoughtSignature（如客户端剥离了签名但保留了 call id）
                                let exact_tool_sig = obj
                                    .get("functionCall")
                                    .and_then(|fc| fc.get("id"))
                                    .and_then(|v| v.as_str())
                                    .filter(|id| !id.is_empty())
                                    .and_then(|fc_id| {
                                        crate::proxy::SignatureCache::global()
                                            .get_tool_signature(fc_id)
                                    })
                                    .filter(|sig| used_tool_sigs.insert(sig.clone()));

                                if let Some(exact_sig) = exact_tool_sig {
                                    obj.insert("thoughtSignature".to_string(), json!(exact_sig));
                                    turn_has_fc_sig = true;
                                } else {
                                    // 严禁把单条 get_session_signature 跨轮克隆到多个历史 functionCall 上（官方抓包 0/146 重复真签名）：
                                    // Flash 与新代际 Gemini 模型统一注入官方 Base64 跳过校验哨兵。
                                    let lower_model = final_model_name.to_lowercase();
                                    let is_modern_gemini =
                                        crate::proxy::mappers::common_utils::is_modern_thinking_level_model(&lower_model)
                                            && !lower_model.contains("claude");
                                    let is_flash_or_modern_gemini =
                                        lower_model.contains("gemini-3-flash")
                                            || lower_model.contains("gemini-3.1-flash")
                                            || is_modern_gemini;
                                    if is_flash_or_modern_gemini {
                                        obj.insert(
                                            "thoughtSignature".to_string(),
                                            json!(crate::proxy::mappers::common_utils::SKIP_THOUGHT_SIGNATURE_VALIDATOR),
                                        );
                                        turn_has_fc_sig = true;
                                        tracing::debug!("[Gemini-Wrap] Injected official Base64 sentinel signature for unsigned functionCall");
                                    } else if !lower_model.contains("claude")
                                        && !used_legacy_session_sig
                                    {
                                        if let Some(s_id) = session_id {
                                            if let Some(sig) = crate::proxy::SignatureCache::global()
                                                .get_session_signature(s_id)
                                            {
                                                obj.insert("thoughtSignature".to_string(), json!(sig));
                                                turn_has_fc_sig = true;
                                                used_legacy_session_sig = true;
                                            }
                                        }
                                    }
                                }
                            }
                        } else if obj.get("thought_signature").is_some() {
                            if let Some(sig) = obj.remove("thought_signature") {
                                if obj.get("thoughtSignature").is_none() {
                                    obj.insert("thoughtSignature".to_string(), sig);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // [FIX Issue #1355] Gemini Flash thinking budget capping
    // [CONFIGURABLE] 现在改为遵循全局 Thinking Budget 配置
    // [FIX #1557] Also apply to Pro/Thinking models to ensure budget processing
    // [FIX #1557] Auto-inject thinkingConfig if missing for these models
    let lower_model = final_model_name.to_lowercase();
    let is_modern_thinking =
        crate::proxy::mappers::common_utils::is_modern_thinking_level_model(&lower_model);
    if lower_model.contains("flash")
        || lower_model.contains("pro")
        || lower_model.contains("thinking")
        || is_modern_thinking
    {
        // [NEW] Extract OpenAI-style max_tokens before mutably borrowing gen_config
        let req_max_tokens = inner_request.get("max_tokens").and_then(|v| v.as_u64());

        // Determine model family and capability beforehand to avoid borrow checker conflicts
        let is_claude = lower_model.contains("claude");
        let is_preview = lower_model.contains("preview");
        let should_inject = is_modern_thinking
            || lower_model.contains("thinking")
            || (lower_model.contains("gemini-2.0-pro") && !is_preview)
            || (lower_model.contains("gemini-3-pro") && !is_preview)
            || (lower_model.contains("gemini-3.1-pro") && !is_preview);

        if should_inject {
            // Scope for borrowing inner_request/gen_config
            let mut has_thinking = inner_request
                .get("generationConfig")
                .and_then(|v| v.as_object())
                .map_or(false, |gc| gc.get("thinkingConfig").is_some());
            if is_claude {
                has_thinking = has_thinking || inner_request.get("thinking").is_some();
            }

            if !has_thinking {
                tracing::debug!(
                    "[Gemini-Wrap] Auto-injecting default thinking for {}",
                    final_model_name
                );

                let gen_config = inner_request
                    .as_object_mut()
                    .unwrap()
                    .entry("generationConfig")
                    .or_insert(json!({}))
                    .as_object_mut()
                    .unwrap();

                if is_modern_thinking {
                    let default_level =
                        crate::proxy::mappers::common_utils::resolve_modern_thinking_level_value(
                            final_model_name,
                            None,
                            "MEDIUM",
                        );
                    gen_config.insert(
                        "thinkingConfig".to_string(),
                        json!({
                            "includeThoughts": true,
                            "thinkingLevel": default_level
                        }),
                    );
                } else {
                    let default_budget =
                        crate::proxy::model_specs::get_thinking_budget(final_model_name, token);
                    gen_config.insert(
                        "thinkingConfig".to_string(),
                        json!({
                            "includeThoughts": true,
                            "thinkingBudget": default_budget
                        }),
                    );
                }
            }
        }

        // Re-acquire gen_config to satisfy borrow checker and scope requirements for later logic
        let gen_config = inner_request
            .as_object_mut()
            .unwrap()
            .entry("generationConfig")
            .or_insert(json!({}))
            .as_object_mut()
            .unwrap();

        // [FIXED] Official Antigravity client never sends topK or topP in generationConfig;
        // do not force-inject topK=40 / topP=1.0 to avoid protocol fingerprint mismatch.

        if let Some(thinking_config) = gen_config.get_mut("thinkingConfig") {
            if is_modern_thinking {
                // 现代模型：-xhigh 输出整型 100，其余输出大写 thinkingLevel (MINIMAL/LOW/MEDIUM/HIGH)，且不发送 thinkingBudget
                let explicit_owned = thinking_config.get("thinkingLevel").and_then(|v| {
                    if let Some(s) = v.as_str() {
                        Some(s.to_string())
                    } else if v.as_u64() == Some(100) {
                        Some("xhigh".to_string())
                    } else {
                        None
                    }
                });
                let level =
                    crate::proxy::mappers::common_utils::resolve_modern_thinking_level_value(
                        final_model_name,
                        explicit_owned.as_deref(),
                        "MEDIUM",
                    );

                if let Some(tc) = thinking_config.as_object_mut() {
                    tc.insert("thinkingLevel".to_string(), level);
                    tc.insert("includeThoughts".to_string(), json!(true));
                    tc.remove("thinkingBudget");
                }
            } else if let Some(level) = thinking_config
                .get("thinkingLevel")
                .and_then(|v| v.as_str())
                .map(|s| s.to_uppercase())
            {
                // 旧模型：将客户端传入的 thinkingLevel 转为 thinkingBudget
                let thinking_budget_cap =
                    crate::proxy::model_specs::get_thinking_budget(final_model_name, token);
                let budget: i64 = match level.as_str() {
                    "NONE" => 0,
                    "LOW" => (thinking_budget_cap / 4).max(4096) as i64,
                    "MEDIUM" => (thinking_budget_cap / 2).max(8192) as i64,
                    "HIGH" => thinking_budget_cap as i64,
                    _ => (thinking_budget_cap / 2).max(8192) as i64,
                };
                tracing::info!(
                    "[Gemini-Wrap] Converting thinkingLevel '{}' to thinkingBudget {} for legacy model",
                    level,
                    budget
                );
                if let Some(tc) = thinking_config.as_object_mut() {
                    tc.remove("thinkingLevel");
                    tc.insert("thinkingBudget".to_string(), json!(budget));
                }
            }
        }

        if let Some(thinking_config) = gen_config.get_mut("thinkingConfig") {
            if let Some(budget_val) = thinking_config.get("thinkingBudget") {
                if let Some(budget_i64) = budget_val.as_i64() {
                    // [NEW] -1 indicates native dynamic mode, skip capping
                    if budget_i64 != -1 {
                        let budget = budget_i64 as u64;
                        let thinking_budget_cap =
                            crate::proxy::model_specs::get_thinking_budget(final_model_name, token);
                        let tb_config = crate::proxy::config::get_thinking_budget_config();
                        let final_budget = match tb_config.mode {
                            crate::proxy::config::ThinkingBudgetMode::Passthrough => budget,
                            crate::proxy::config::ThinkingBudgetMode::Custom => {
                                let val = tb_config.custom_value as u64;
                                let is_limited = (final_model_name.contains("gemini")
                                    || final_model_name.contains("thinking"))
                                    && !final_model_name.contains("-image");

                                if is_limited && val > thinking_budget_cap {
                                    thinking_budget_cap
                                } else {
                                    val
                                }
                            }
                            crate::proxy::config::ThinkingBudgetMode::Auto => {
                                let is_limited = (final_model_name.contains("gemini")
                                    || final_model_name.contains("thinking"))
                                    && !final_model_name.contains("-image");

                                if is_limited && budget > thinking_budget_cap {
                                    thinking_budget_cap
                                } else {
                                    budget
                                }
                            }
                            crate::proxy::config::ThinkingBudgetMode::Adaptive => budget,
                        };

                        if final_budget != budget {
                            thinking_config["thinkingBudget"] = json!(final_budget);
                        }
                    }
                }
            }
        }

        // [FIX #1747] Ensure max_tokens (maxOutputTokens) is greater than thinking_budget
        // Google v1internal requires maxOutputTokens > thinkingBudget.
        // [FIX #1825] Handle adaptive fallback (incl. -1 and thinkingLevel)
        let thinking_config_opt = gen_config.get("thinkingConfig");
        let is_adaptive = thinking_config_opt.map_or(false, |t| {
            t.get("thinkingLevel").is_some()
                || t.get("thinkingBudget").and_then(|v| v.as_i64()) == Some(-1)
        }) || (thinking_config_opt
            .and_then(|t| t.get("thinkingBudget").and_then(|v| v.as_u64()))
            == Some(32768)
            && is_claude);

        if let Some(thinking_config) = gen_config.get("thinkingConfig") {
            let budget_opt = thinking_config
                .get("thinkingBudget")
                .and_then(|v| v.as_i64());

            // For adaptive/thinkingLevel mode without a positive fixed thinkingBudget, only inject a
            // default maxOutputTokens when omitted (never overwrite client-supplied limits); when a
            // positive thinkingBudget is set, keep maxOutputTokens > thinkingBudget.
            let current_max = gen_config
                .get("maxOutputTokens")
                .and_then(|v| v.as_u64())
                .or(req_max_tokens);

            let omit_default_max =
                crate::proxy::mappers::common_utils::should_omit_default_max_output_tokens(
                    final_model_name,
                );
            if let Some(budget_i64) = budget_opt.filter(|&b| b > 0) {
                let budget = budget_i64 as u64;
                if is_adaptive {
                    if current_max.map_or(true, |m| m <= budget) {
                        let default_max =
                            crate::proxy::model_specs::get_max_output_tokens(final_model_name, token);
                        gen_config.insert("maxOutputTokens".to_string(), json!(default_max));
                    }
                } else {
                    let min_required_max = budget + 8192;
                    if current_max.map_or(true, |m| m <= budget) {
                        tracing::info!(
                            "[Gemini-Wrap] Bumping maxOutputTokens from {:?} to {} to satisfy thinkingBudget ({})",
                            current_max, min_required_max, budget
                        );
                        gen_config.insert("maxOutputTokens".to_string(), json!(min_required_max));
                    }
                }
            } else if is_adaptive {
                if current_max.is_none() && !omit_default_max {
                    let default_max =
                        crate::proxy::model_specs::get_max_output_tokens(final_model_name, token);
                    gen_config.insert("maxOutputTokens".to_string(), json!(default_max));
                }
            }
        }
    }

    // [NEW] 按模型对 maxOutputTokens 进行三层限额 (Dynamic > Static Default > 65535)
    // 修复: gemini-cli 等客户端发送的 131072 超过部分模型支持的上限，导致 v1internal 返回 400 INVALID_ARGUMENT
    {
        let final_cap = crate::proxy::model_specs::get_max_output_tokens(final_model_name, token);
        let gen_config = inner_request
            .as_object_mut()
            .unwrap()
            .entry("generationConfig")
            .or_insert(serde_json::json!({}))
            .as_object_mut()
            .unwrap();
        if let Some(current) = gen_config.get("maxOutputTokens").and_then(|v| v.as_u64()) {
            if current > final_cap {
                tracing::debug!(
                    "[Gemini-Wrap] Capped maxOutputTokens from {} to {} for model {}",
                    current,
                    final_cap,
                    final_model_name
                );
                gen_config.insert("maxOutputTokens".to_string(), serde_json::json!(final_cap));
            }
        }
    }

    // This caused upstream to return empty/invalid responses, leading to 'NoneType' object has no attribute 'strip' in Python clients.
    // relying on upstream defaults or user provided values is safer.

    // 提取 tools 列表以进行联网探测 (Gemini 风格可能是嵌套的)
    let tools_val: Option<Vec<Value>> = inner_request
        .get("tools")
        .and_then(|t| t.as_array())
        .map(|arr| arr.clone());

    // [FIX] Extract OpenAI-compatible image parameters from root (for gemini-3-pro-image)
    let size = body.get("size").and_then(|v| v.as_str());
    let quality = body.get("quality").and_then(|v| v.as_str());
    let image_size = body.get("imageSize").and_then(|v| v.as_str()); // [NEW] Direct imageSize support

    // Use shared grounding/config logic
    let config = crate::proxy::mappers::common_utils::resolve_request_config(
        original_model,
        final_model_name,
        &tools_val,
        size,       // [FIX] Pass size parameter
        quality,    // [FIX] Pass quality parameter
        image_size, // [NEW] Pass direct imageSize parameter
        Some(body), // [NEW] Pass request body for imageConfig parsing
    );

    // Clean tool declarations (remove forbidden Schema fields like multipleOf, and remove redundant search decls)
    if let Some(tools) = inner_request.get_mut("tools") {
        if let Some(tools_arr) = tools.as_array_mut() {
            for tool in tools_arr {
                if let Some(decls) = tool.get_mut("functionDeclarations") {
                    if let Some(decls_arr) = decls.as_array_mut() {
                        // 1. 过滤掉联网关键字函数
                        decls_arr.retain(|decl| {
                            if let Some(name) = decl.get("name").and_then(|v| v.as_str()) {
                                if name == "web_search" || name == "google_search" {
                                    return false;
                                }
                            }
                            true
                        });

                        // 2. 清洗剩余 Schema
                        // [FIX] Gemini CLI 使用 parametersJsonSchema，而标准 Gemini API 使用 parameters
                        // 需要将 parametersJsonSchema 重命名为 parameters
                        for decl in decls_arr {
                            // 检测并转换字段名
                            if let Some(decl_obj) = decl.as_object_mut() {
                                // 如果存在 parametersJsonSchema，将其重命名为 parameters
                                if let Some(params_json_schema) =
                                    decl_obj.remove("parametersJsonSchema")
                                {
                                    let mut params = params_json_schema;
                                    crate::proxy::common::json_schema::clean_official_tool_schema(
                                        &mut params,
                                    );
                                    decl_obj.insert("parameters".to_string(), params);
                                } else if let Some(params) = decl_obj.get_mut("parameters") {
                                    // 标准 parameters 字段
                                    crate::proxy::common::json_schema::clean_official_tool_schema(
                                        params,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    tracing::debug!(
        "[Debug] Gemini Wrap: original='{}', mapped='{}', final='{}', type='{}'",
        original_model,
        final_model_name,
        config.final_model,
        config.request_type
    );

    // Inject googleSearch tool if needed (mutually exclusive with functionDeclarations; uses official enhancedContent payload)
    if config.inject_google_search {
        crate::proxy::mappers::common_utils::inject_google_search_tool(
            &mut inner_request,
            Some(&config.final_model),
        );
    }

    // Inject imageConfig if present (for image generation models)
    if let Some(image_config) = config.image_config {
        if let Some(obj) = inner_request.as_object_mut() {
            // 1. Filter tools: remove tools for image gen
            obj.remove("tools");

            // 2. Remove systemInstruction (image generation does not support system prompts)
            obj.remove("systemInstruction");

            // [FIX] Ensure 'role' field exists for all contents (Native clients might omit it)
            if let Some(contents) = obj.get_mut("contents").and_then(|c| c.as_array_mut()) {
                for content in contents {
                    if let Some(c_obj) = content.as_object_mut() {
                        if !c_obj.contains_key("role") {
                            c_obj.insert("role".to_string(), json!("user"));
                        }
                    }
                }
            }

            // 3. Clean generationConfig (remove responseMimeType, responseModalities etc.)
            let gen_config = obj.entry("generationConfig").or_insert_with(|| json!({}));
            if let Some(gen_obj) = gen_config.as_object_mut() {
                // [NEW] 根据全局配置决定是否保留 thinkingConfig
                let image_thinking_mode = crate::proxy::config::get_image_thinking_mode();
                tracing::debug!("[Gemini-Wrap] Image thinking mode: {}", image_thinking_mode);

                if image_thinking_mode == "disabled" {
                    // [FIX] Explicitly disable thinking instead of just removing the config
                    // Removing it might cause the model to fallback to default (which might be ON)
                    gen_obj.insert(
                        "thinkingConfig".to_string(),
                        json!({
                            "includeThoughts": false
                        }),
                    );
                    tracing::debug!(
                        "[Gemini-Wrap] Image thinking mode disabled: set includeThoughts=false"
                    );
                }

                gen_obj.remove("responseMimeType");
                gen_obj.remove("responseModalities"); // Cherry Studio sends this, might conflict
                gen_obj.insert("imageConfig".to_string(), image_config);
            }
        }
    } else {
        if config.request_type != "web_search" {
            if let Some(gen_obj) = inner_request
                .get_mut("generationConfig")
                .and_then(|v| v.as_object_mut())
            {
                gen_obj.remove("temperature");
                gen_obj.remove("topP");
                gen_obj.remove("topK");
                gen_obj.remove("candidateCount");
            }
        }
        let antigravity_identity =
            crate::proxy::mappers::common_utils::default_identity_for_request_type(
                &config.request_type,
            );
        let global_prompt_config = crate::proxy::config::get_global_system_prompt();
        let global_prompt =
            if global_prompt_config.enabled && !global_prompt_config.content.trim().is_empty() {
                Some(global_prompt_config.content)
            } else {
                None
            };

        if let Some(system_instruction) = inner_request.get_mut("systemInstruction") {
            if let Some(obj) = system_instruction.as_object_mut() {
                // 官方 3322/3322 条抓包 systemInstruction 统一携带 role: "user"
                let needs_user_role = obj
                    .get("role")
                    .and_then(|v| v.as_str())
                    .map(|r| r != "user")
                    .unwrap_or(true);
                if needs_user_role {
                    obj.insert("role".to_string(), json!("user"));
                }
            }

            if let Some(parts_array) = system_instruction
                .get_mut("parts")
                .and_then(|p| p.as_array_mut())
            {
                let has_antigravity = parts_array
                    .iter()
                    .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                    .any(|s| s.contains("You are Antigravity"));

                let mut text_chunks: Vec<String> = Vec::new();
                let mut non_text_parts: Vec<Value> = Vec::new();
                let mut existing_texts: Vec<String> = Vec::new();

                for part in parts_array.iter() {
                    if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                        if !t.trim().is_empty() {
                            existing_texts.push(t.to_string());
                        }
                    } else {
                        non_text_parts.push(part.clone());
                    }
                }

                if has_antigravity {
                    if let Some(first) = existing_texts.first() {
                        text_chunks.push(first.clone());
                    }
                    if let Some(gp) = global_prompt {
                        text_chunks.push(gp);
                    }
                    text_chunks.extend(existing_texts.into_iter().skip(1));
                } else {
                    text_chunks.push(antigravity_identity.to_string());
                    if let Some(gp) = global_prompt {
                        text_chunks.push(gp);
                    }
                    text_chunks.extend(existing_texts);
                }

                let mut new_parts = Vec::new();
                if let Some(merged) =
                    crate::proxy::mappers::common_utils::merge_system_instruction_chunks(
                        &text_chunks,
                    )
                {
                    new_parts.push(json!({ "text": merged }));
                }
                new_parts.extend(non_text_parts);
                *parts_array = new_parts;
            }
        } else {
            let mut text_chunks = vec![antigravity_identity.to_string()];
            if let Some(gp) = global_prompt {
                text_chunks.push(gp);
            }
            if let Some(merged) =
                crate::proxy::mappers::common_utils::merge_system_instruction_chunks(&text_chunks)
            {
                inner_request["systemInstruction"] = json!({
                    "role": "user",
                    "parts": [{ "text": merged }]
                });
            }
        }
    }

    // [REMOVED] 官方客户端未配置 toolConfig 时从不主动注入 mode: VALIDATED，避免上游模式冲突

    // [ADDED v4.1.24] 注入基于账号的稳定 sessionId
    if let Some(account_id_str) = account_id {
        inner_request["sessionId"] = json!(crate::proxy::common::session::derive_session_id(
            account_id_str
        ));
    }

    let sid = session_id.unwrap_or("default");
    let step_index = inner_request
        .get("contents")
        .and_then(|c| c.as_array())
        .map(|arr| arr.len())
        .unwrap_or(1);

    // [NEW] 1. 深度对齐 requestId 格式与配套 request.labels (官方 5 段式: agent/{cascade_uuid}/{timestamp_ms}/{trajectory_uuid}/{step_index})
    let (official_request_id, official_labels) =
        crate::proxy::common::session::generate_official_request_id_and_labels(
            account_id,
            sid,
            step_index,
            &config.final_model,
        );

    // [FIXED] Official Antigravity client always uses "antigravity" / "ANTIGRAVITY" across all accounts
    let _ = token;
    let official_ide_type = "ANTIGRAVITY";
    let official_user_agent = "antigravity";

    // [NEW] 如果是 loadCodeAssist 请求，注入 metadata 字段对齐官方
    if final_model_name == "loadCodeAssist" || inner_request.get("metadata").is_some() {
        let metadata = inner_request
            .as_object_mut()
            .unwrap()
            .entry("metadata")
            .or_insert(json!({}));
        if let Some(m_obj) = metadata.as_object_mut() {
            if m_obj.get("ideType").is_none() {
                m_obj.insert("ideType".to_string(), json!(official_ide_type));
            }
        }
    }

    // [CONFIGURABLE] 条件注入 enabledCreditTypes
    // 默认关闭 (false)。只有在用户主动开启 G1 信用额度支持且非图像生成请求时注入。
    // 默认关闭可确保仅消耗 5 小时基础免费配额，杜绝 G1 钱包扣减，并避免账号因未配置 Overages 导致 403 / 429。
    let enable_g1_credits = crate::proxy::config::get_enable_g1_credits();
    let is_agent_request = config.request_type != "image_gen";

    // [CACHE] 重建 inner_request 字段顺序——稳定前缀在前，动态内容在后
    // 遵循 Google 官方建议："将较大且常见的内容放置在提示的开头"
    // systemInstruction (~稳定的系统提示词) → tools → toolConfig → generationConfig → contents (动态)
    let mut reordered_inner = json!({});
    // 1. systemInstruction (稳定)
    if let Some(si) = inner_request.get("systemInstruction") {
        reordered_inner["systemInstruction"] = si.clone();
    }
    // 2. tools (稳定)
    if let Some(tools) = inner_request.get("tools") {
        reordered_inner["tools"] = tools.clone();
    }
    // 3. toolConfig (稳定，与 tools 共生)
    if let Some(tc) = inner_request.get("toolConfig") {
        reordered_inner["toolConfig"] = tc.clone();
    }
    // 4. generationConfig (稳定)
    if let Some(gc) = inner_request.get("generationConfig") {
        reordered_inner["generationConfig"] = gc.clone();
    }
    // 5. 对齐官方抓包：v1internal 请求不透传 safetySettings
    // 6. sessionId (稳定，基于 account hash)
    if let Some(sid) = inner_request.get("sessionId") {
        reordered_inner["sessionId"] = sid.clone();
    }
    // 7. contents (动态 — 对话历史，每次追加，放在最后！)
    reordered_inner["contents"] = inner_request.get("contents").cloned().unwrap_or(json!([]));
    // 8. 其他字段 (metadata, cachedContent 等 — 保持原样但覆盖已有)
    for (k, v) in inner_request.as_object().iter().flat_map(|o| o.iter()) {
        if k == "safetySettings" {
            continue;
        }
        if !reordered_inner
            .as_object()
            .map(|o| o.contains_key(k))
            .unwrap_or(false)
        {
            reordered_inner[k] = v.clone();
        }
    }

    let req_type = if !is_agent_request {
        "image_gen"
    } else if config.request_type == "web_search" {
        "web_search"
    } else {
        "agent"
    };

    if req_type == "agent" && reordered_inner.get("labels").is_none() {
        reordered_inner["labels"] = official_labels;
    }

    let mut final_request_obj = crate::proxy::mappers::common_utils::build_v1internal_envelope(
        project_id,
        &official_request_id,
        reordered_inner,
        &config.final_model,
        official_user_agent,
        &req_type,
    );

    if is_agent_request && enable_g1_credits {
        if let Some(obj) = final_request_obj.as_object_mut() {
            // 注入 Google One AI 信用额度支持标号
            obj.insert("enabledCreditTypes".to_string(), json!(["GOOGLE_ONE_AI"]));
        }
    }

    final_request_obj
}

#[cfg(test)]
mod test_fixes {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_wrap_request_with_signature() {
        let session_id = "test-session-sig";
        let signature = "test-signature-must-be-longer-than-fifty-characters-to-be-cached-by-signature-cache-12345"; // > 50 chars
        crate::proxy::SignatureCache::global().cache_session_signature(
            session_id,
            signature.to_string(),
            1,
        );

        let body = json!({
            "model": "gemini-pro",
            "contents": [{
                "role": "user",
                "parts": [{
                    "functionCall": {
                        "name": "get_weather",
                        "args": {"location": "London"}
                    }
                }]
            }]
        });

        let result = wrap_request(&body, "proj", "gemini-pro", None, Some(session_id), None);
        let injected_sig = result["request"]["contents"][0]["parts"][0]["thoughtSignature"]
            .as_str()
            .unwrap();
        assert_eq!(injected_sig, signature);
    }

    #[test]
    fn test_wrap_request_with_snake_case_signature() {
        let body = json!({
            "model": "gemini-pro",
            "contents": [{
                "role": "user",
                "parts": [{
                    "functionCall": {
                        "name": "get_weather",
                        "args": {"location": "London"}
                    },
                    "thought_signature": "client-sent-signature-value-12345"
                }]
            }]
        });

        let result = wrap_request(&body, "proj", "gemini-pro", None, None, None);
        let part = &result["request"]["contents"][0]["parts"][0];
        assert_eq!(
            part["thoughtSignature"].as_str(),
            Some("client-sent-signature-value-12345")
        );
        assert!(
            part.get("thought_signature").is_none(),
            "Outgoing payload must only retain camelCase thoughtSignature"
        );
    }
}

/// 解包响应（提取 response 字段）
pub fn unwrap_response(response: &Value) -> Value {
    response.get("response").unwrap_or(response).clone()
}

/// [NEW v3.3.18] 为 Claude 模型的 Gemini 响应自动注入 Tool ID
///
/// 目点是为了让客户端（如 OpenCode/Vercel AI SDK）能感知到 ID，
/// 并在下一轮对话中原样带回，从而满足 Google v1internal 对 Claude 模型的校验。
pub fn inject_ids_to_response(response: &mut Value, model_name: &str) {
    if !model_name.to_lowercase().contains("claude") {
        return;
    }

    if let Some(candidates) = response
        .get_mut("candidates")
        .and_then(|c| c.as_array_mut())
    {
        for candidate in candidates {
            if let Some(parts) = candidate
                .get_mut("content")
                .and_then(|c| c.get_mut("parts"))
                .and_then(|p| p.as_array_mut())
            {
                let mut name_counters: std::collections::HashMap<String, usize> =
                    std::collections::HashMap::new();
                for part in parts {
                    if let Some(fc) = part.get_mut("functionCall").and_then(|f| f.as_object_mut()) {
                        if fc.get("id").is_none() {
                            let name = fc.get("name").and_then(|n| n.as_str()).unwrap_or("unknown");
                            let count = name_counters.entry(name.to_string()).or_insert(0);
                            let call_id = format!("call_{}_{}", name, count);
                            *count += 1;

                            fc.insert("id".to_string(), json!(call_id));
                            tracing::debug!("[Gemini-Wrap] Response stage: Injected synthetic call_id '{}' for client", call_id);
                        }
                    }
                }
            }
        }
    }
}

const INTERNAL_BACKGROUND_TASK: &str = "gemini-2.5-flash-lite";
const CONTEXT_SUMMARY_PROMPT: &str = r#"You are a context compression specialist. Your task is to create a structured XML snapshot of the conversation history.

This snapshot will become the Agent's ONLY memory of the past. All key details, plans, errors, and user instructions MUST be preserved.

First, think through the entire history in a private <scratchpad>. Review the user's overall goal, the agent's actions, tool outputs, file modifications, and any unresolved issues. Identify every piece of information critical for future actions.

After reasoning, generate the final <state_snapshot> XML object. Information must be extremely dense. Omit any irrelevant conversational filler.

The structure MUST be as follows:

<state_snapshot>
  <overall_goal>
    <!-- Describe the user's high-level goal in one concise sentence -->
  </overall_goal>

  <technical_context>
    <!-- Tech stack: frameworks, languages, toolchain, dependency versions -->
  </technical_context>

  <file_system_state>
    <!-- List files that were created, read, modified, or deleted. Note their status -->
  </file_system_state>

  <code_changes>
    <!-- Key code snippets (preserve function signatures and important logic) -->
  </code_changes>

  <debugging_history>
    <!-- List all errors encountered, with stack traces, and how they were fixed -->
  </debugging_history>

  <current_plan>
    <!-- Step-by-step plan. Mark completed steps -->
  </current_plan>

  <user_preferences>
    <!-- User's work preferences for this project (test commands, code style, etc.) -->
  </user_preferences>

  <key_decisions>
    <!-- Critical architectural decisions and design choices -->
  </key_decisions>

  <latest_thinking_signature>
    <!-- [CRITICAL] Preserve the last valid thinking signature -->
    <!-- Format: base64-encoded signature string -->
    <!-- This MUST be copied exactly as-is, no modifications -->
  </latest_thinking_signature>
</state_snapshot>

**IMPORTANT**:
1. Code snippets must be complete, including function signatures and key logic
2. Error messages must be preserved verbatim, including line numbers and stacks
3. File paths must use absolute paths
4. The thinking signature must be copied exactly, no modifications
"#;

async fn try_compress_gemini_with_summary(
    original_request: &Value,
    trace_id: &str,
    token_manager: &std::sync::Arc<crate::proxy::TokenManager>,
    session_id_str: &str,
    project_id: &str,
    account_id: &str,
) -> Result<Value, String> {
    info!(
        "[{}] [Layer-3] [Gemini] Starting context compression with XML summary",
        trace_id
    );

    let last_signature =
        crate::proxy::mappers::context_manager::ContextManager::extract_last_openai_valid_signature(
            session_id_str,
        );

    let signature_instruction = if let Some(ref sig) = last_signature {
        format!("\n\n**CRITICAL**: The last thinking signature is:\n```\n{}\n```\nYou MUST include this EXACTLY in the <latest_thinking_signature> section.", sig)
    } else {
        "\n\n**Note**: No thinking signature found in history. Leave <latest_thinking_signature> empty.".to_string()
    };

    let mut summary_messages = original_request
        .get("contents")
        .and_then(|c| c.as_array())
        .cloned()
        .unwrap_or_default();

    summary_messages.push(json!({
        "role": "user",
        "parts": [{
            "text": format!("{}{}", CONTEXT_SUMMARY_PROMPT, signature_instruction)
        }]
    }));

    let mut summary_request = original_request.clone();
    if let Some(obj) = summary_request.as_object_mut() {
        obj.insert("contents".to_string(), json!(summary_messages));
        obj.insert("model".to_string(), json!(INTERNAL_BACKGROUND_TASK));
        obj.remove("stream");
    }

    debug!(
        "[{}] [Layer-3] [Gemini] Calling {} for summary generation",
        trace_id, INTERNAL_BACKGROUND_TASK
    );

    let token_obj = token_manager.get_token_by_id(account_id);
    let access_token = token_obj
        .as_ref()
        .map(|t| t.access_token.clone())
        .ok_or_else(|| "No access token available".to_string())?;

    let mut wrapped_summary_body = wrap_request(
        &summary_request,
        project_id,
        INTERNAL_BACKGROUND_TASK,
        Some(account_id),
        Some(session_id_str),
        token_obj.as_ref(),
    );

    if let Some(inner) = wrapped_summary_body.get_mut("request") {
        crate::proxy::mappers::prompt_sanitizer::PromptSanitizer::sanitize_gemini_payload(inner);
        crate::proxy::mappers::common_utils::enforce_tool_mutual_exclusion(inner);
        crate::proxy::mappers::common_utils::reorder_inner_request_official(inner);
    }

    let pool = crate::proxy::proxy_pool::get_global_proxy_pool()
        .ok_or_else(|| "Proxy pool not initialized".to_string())?;

    let (client, route) = pool
        .get_effective_standard_client_with_route(Some(account_id), 60)
        .await;

    if route == crate::proxy::proxy_pool::EgressRoute::Direct {
        return Err(format!(
            "严格代理策略拦截：账号 {} 未绑定健康代理或代理不通 (RED)，Layer-3 摘要生成禁止直连！",
            account_id
        ));
    }

    let _ = project_id; // project_id is already embedded in wrapped_summary_body
    let upstream_url =
        "https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse";

    let (rb, go_egress, via_go) =
        crate::utils::go_transport::post_with_sidecar_header_timeout(
            &client,
            upstream_url,
            Some(account_id),
            "h1",
            true,
            Some(60_000),
        )
        .await?;

    let fallback_pid = match &route {
        crate::proxy::proxy_pool::EgressRoute::Pool { entry_id } => Some(entry_id.as_str()),
        _ => None,
    };
    let effective_pid = go_egress.as_deref().or(fallback_pid);

    let response = crate::utils::go_transport::send_checked(
        rb.header(
            "User-Agent",
            crate::constants::get_account_user_agent(Some(account_id)),
        )
        .header("Authorization", format!("Bearer {}", access_token))
        .header("Content-Type", "application/json")
        .json(&wrapped_summary_body),
        via_go,
        effective_pid,
    )
    .await
    .map_err(|e| format!("API call failed: {}", e))?;

    if !response.status().is_success() {
        return Err(format!(
            "API returned {}: {}",
            response.status(),
            response.text().await.unwrap_or_default()
        ));
    }

    let raw_sse = response
        .text()
        .await
        .map_err(|e| format!("Failed to read SSE response: {}", e))?;

    let xml_summary =
        crate::proxy::mappers::common_utils::extract_v1internal_sse_text(&raw_sse)
            .ok_or_else(|| "Failed to extract text from response".to_string())?;

    info!(
        "[{}] [Layer-3] [Gemini] Generated XML summary (len: {} chars)",
        trace_id,
        xml_summary.len()
    );

    let forked_messages = vec![
        json!({
            "role": "user",
            "parts": [{
                "text": format!("Context has been compressed. Here is the structured summary of our conversation history:\n\n{}", xml_summary)
            }]
        }),
        json!({
            "role": "model",
            "parts": [{
                "text": "I have reviewed the compressed context summary. I understand the current state and will continue from here."
            }]
        }),
    ];

    let mut forked_request = original_request.clone();
    if let Some(obj) = forked_request.as_object_mut() {
        let mut final_msgs = forked_messages;
        if let Some(last_msg) = original_request
            .get("contents")
            .and_then(|c| c.as_array())
            .and_then(|a| a.last())
        {
            if last_msg.get("role").and_then(|r| r.as_str()) == Some("user") {
                let has_summary_inst = last_msg
                    .get("parts")
                    .and_then(|p| p.as_array())
                    .map(|arr| {
                        arr.iter().any(|part| {
                            part.get("text")
                                .and_then(|t| t.as_str())
                                .map(|t| t.contains(CONTEXT_SUMMARY_PROMPT))
                                .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false);
                if !has_summary_inst {
                    final_msgs.push(last_msg.clone());
                }
            }
        }
        obj.insert("contents".to_string(), json!(final_msgs));
    }

    Ok(forked_request)
}

#[allow(dead_code)]
pub fn wrap_request(
    body: &Value,
    project_id: &str,
    mapped_model: &str,
    account_id: Option<&str>,
    session_id: Option<&str>,
    token: Option<&crate::proxy::token_manager::ProxyToken>,
) -> Value {
    wrap_request_v2(
        body,
        project_id,
        mapped_model,
        account_id,
        session_id,
        token,
        None,
    )
}
static TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_wrap_request() {
        let body = json!({
            "model": "gemini-2.5-flash",
            "contents": [{"role": "user", "parts": [{"text": "Hi"}]}]
        });

        let result = wrap_request(&body, "test-project", "gemini-2.5-flash", None, None, None);
        assert_eq!(result["project"], "test-project");
        assert_eq!(result["model"], "gemini-2.5-flash");
        assert!(result["requestId"].as_str().unwrap().starts_with("agent/"));
    }

    #[test]
    fn test_unwrap_response() {
        let wrapped = json!({
            "response": {
                "candidates": [{"content": {"parts": [{"text": "Hello"}]}}]
            }
        });

        let result = unwrap_response(&wrapped);
        assert!(result.get("candidates").is_some());
        assert!(result.get("response").is_none());
    }

    #[test]
    fn test_antigravity_identity_injection_with_role() {
        let body = json!({
            "model": "gemini-pro",
            "messages": []
        });

        let result = wrap_request(&body, "test-proj", "gemini-pro", None, None, None);

        // 验证 systemInstruction
        let sys = result
            .get("request")
            .unwrap()
            .get("systemInstruction")
            .unwrap();
    }

    #[test]
    fn test_gemini_flash_thinking_budget_capping() {
        // Ensure default config (Auto mode)
        crate::proxy::config::update_thinking_budget_config(
            crate::proxy::config::ThinkingBudgetConfig::default(),
        );

        let body = json!({
            "model": "gemini-2.0-flash-thinking-exp",
            "generationConfig": {
                "thinkingConfig": {
                    "includeThoughts": true,
                    "thinkingBudget": 32000
                }
            }
        });

        let _lock = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        crate::proxy::config::update_thinking_budget_config(
            crate::proxy::config::ThinkingBudgetConfig::default(),
        );

        // Test with Flash model
        let result = wrap_request(
            &body,
            "test-proj",
            "gemini-2.0-flash-thinking-exp",
            None,
            None,
            None,
        );
        let req = result.get("request").unwrap();
        let gen_config = req.get("generationConfig").unwrap();
        let budget = gen_config["thinkingConfig"]["thinkingBudget"]
            .as_u64()
            .unwrap();

        // Should be capped at 24576
        assert_eq!(budget, 24576);

        // Test with Pro model (should NOT cap)
        let body_pro = json!({
            "model": "gemini-2.0-pro-exp",
            "generationConfig": {
                "thinkingConfig": {
                    "includeThoughts": true,
                    "thinkingBudget": 32000
                }
            }
        });
        let result_pro = wrap_request(
            &body_pro,
            "test-proj",
            "gemini-2.0-pro-exp",
            None,
            None,
            None,
        );
        let budget_pro = result_pro["request"]["generationConfig"]["thinkingConfig"]
            ["thinkingBudget"]
            .as_u64()
            .unwrap();
        // [FIX #1592] Pro models now also capped to 24576 in wrap_request logic
        assert_eq!(budget_pro, 24576);
    }

    #[test]
    fn test_image_thinking_mode_disabled() {
        // 1. Set global mode to disabled
        crate::proxy::config::update_image_thinking_mode(Some("disabled".to_string()));

        // 2. Create a request for an image model (which triggers the image logic)
        // Note: resolve_request_config needs to return image_config for the logic to trigger
        // So we use a model name that resolves to image_gen
        let body = json!({
            "model": "gemini-3-pro-image-2k",
            "contents": [{"role": "user", "parts": [{"text": "Draw a cat"}]}]
        });

        let result = wrap_request(
            &body,
            "test-proj",
            "gemini-3-pro-image-2k",
            None,
            None,
            None,
        );
        let req = result.get("request").unwrap();
        let gen_config = req.get("generationConfig").unwrap();

        // 3. Verify thinkingConfig has includeThoughts: false
        let thinking_config = gen_config.get("thinkingConfig").unwrap();
        assert_eq!(thinking_config["includeThoughts"], false);

        // 4. Reset global mode
        crate::proxy::config::update_image_thinking_mode(Some("enabled".to_string()));
    }

    #[test]
    fn test_user_instruction_preservation() {
        let body = json!({
            "model": "gemini-pro",
            "systemInstruction": {
                "role": "user",
                "parts": [{"text": "User custom prompt"}]
            }
        });

        let result = wrap_request(&body, "test-proj", "gemini-pro", None, None, None);
        let sys = result
            .get("request")
            .unwrap()
            .get("systemInstruction")
            .unwrap();
        let parts = sys.get("parts").unwrap().as_array().unwrap();

        // Single-part systemInstruction containing both Antigravity identity and user instruction
        assert_eq!(parts.len(), 1);
        let merged_text = parts[0].get("text").unwrap().as_str().unwrap();
        assert!(merged_text.starts_with("<identity>\nYou are Antigravity"));
        assert!(merged_text.ends_with("User custom prompt"));
    }

    #[test]
    fn test_duplicate_prevention() {
        let body = json!({
            "model": "gemini-pro",
            "systemInstruction": {
                "parts": [{"text": "You are Antigravity..."}]
            }
        });

        let result = wrap_request(&body, "test-proj", "gemini-pro", None, None, None);
        let sys = result
            .get("request")
            .unwrap()
            .get("systemInstruction")
            .unwrap();
        let parts = sys.get("parts").unwrap().as_array().unwrap();

        // Should NOT inject duplicate, so only 1 part remains, and role defaults to "user"
        assert_eq!(sys.get("role").and_then(|v| v.as_str()), Some("user"));
        assert_eq!(parts.len(), 1);
    }

    #[test]
    fn test_image_generation_with_reference_images() {
        // Create 14 reference images + 1 text prompt
        let mut parts = Vec::new();
        parts.push(json!({"text": "Generate a variation"}));

        for _ in 0..14 {
            parts.push(json!({
                "inlineData": {
                    "mimeType": "image/jpeg",
                    "data": "base64data..."
                }
            }));
        }

        let body = json!({
            "model": "gemini-3-pro-image",
            "contents": [{"parts": parts}]
        });

        let result = wrap_request(&body, "test-proj", "gemini-3-pro-image", None, None, None);

        let request = result.get("request").unwrap();
        let contents = request.get("contents").unwrap().as_array().unwrap();
        let result_parts = contents[0].get("parts").unwrap().as_array().unwrap();

        // Verify all 15 parts (1 text + 14 images) are preserved
        assert_eq!(result_parts.len(), 15);
    }

    #[test]
    fn test_gemini_pro_thinking_budget_processing() {
        let _lock = TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        // Update global config to Custom mode to verify logic execution
        use crate::proxy::config::{
            update_thinking_budget_config, ThinkingBudgetConfig, ThinkingBudgetMode,
        };

        // Save old config (optional, but good practice if tests ran in parallel, but here it's fine)
        update_thinking_budget_config(ThinkingBudgetConfig {
            mode: ThinkingBudgetMode::Custom,
            custom_value: 1024, // Distinct value
            effort: None,
        });

        let body = json!({
            "model": "gemini-3-pro-preview",
            "generationConfig": {
                "thinkingConfig": {
                    "includeThoughts": true,
                    "thinkingBudget": 32000
                }
            }
        });

        // Test with Pro model
        let result = wrap_request(&body, "test-proj", "gemini-3-pro-preview", None, None, None);
        let req = result.get("request").unwrap();
        let gen_config = req.get("generationConfig").unwrap();

        let budget = gen_config["thinkingConfig"]["thinkingBudget"]
            .as_u64()
            .unwrap();

        // If logic executes, it sees Custom mode and sets 1024
        // If logic skipped, it keeps 32000
        assert_eq!(
            budget, 1024,
            "Budget should be overridden to 1024 by custom config, proving logic execution"
        );

        // Restore default (Auto 24576)
        update_thinking_budget_config(ThinkingBudgetConfig::default());
    }

    #[cfg(test)]
    mod test_v4_fixes {
        use super::*;
        use serde_json::json;

        #[test]
        fn test_claude_no_root_thinking_injection() {
            let _lock = super::TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
            // 验证 Claude 模型不会在根目录注入 thinking，而是注入到 generationConfig.thinkingConfig
            // 并且 budget 默认为 16000

            // 使用 Auto 模式避免干扰
            crate::proxy::config::update_thinking_budget_config(
                crate::proxy::config::ThinkingBudgetConfig {
                    mode: crate::proxy::config::ThinkingBudgetMode::Auto,
                    custom_value: 0,
                    effort: None,
                },
            );

            let body = json!({
                "model": "claude-3-7-sonnet-thinking",
                "messages": [{"role": "user", "content": "hi"}]
            });

            let result = wrap_request(
                &body,
                "proj",
                "claude-3-7-sonnet-thinking",
                None,
                None,
                None,
            );
            let req = result.get("request").unwrap();

            // 1. 确保根目录没有 thinking
            assert!(
                req.get("thinking").is_none(),
                "Root level 'thinking' should NOT be present"
            );

            // 2. 确保 generationConfig.thinkingConfig 存在
            let gen_config = req
                .get("generationConfig")
                .expect("generationConfig should be present");
            let thinking_config = gen_config
                .get("thinkingConfig")
                .expect("thinkingConfig should be injected");

            // 3. 验证 Claude 默认预算为 16000
            let budget = thinking_config["thinkingBudget"]
                .as_u64()
                .expect("thinkingBudget should be a number");
            assert_eq!(
                budget, 16000,
                "Claude default thinking budget should be 16000"
            );
        }

        #[test]
        fn test_gemini_thinking_injection_default() {
            let _lock = super::TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
            crate::proxy::config::update_thinking_budget_config(
                crate::proxy::config::ThinkingBudgetConfig::default(),
            );
            // 验证 Gemini 模型注入默认预算 24576
            let body = json!({
                "model": "gemini-2.0-flash-thinking-exp",
                "contents": [{"role": "user", "parts": [{"text": "hi"}]}]
            });

            let result = wrap_request(
                &body,
                "proj",
                "gemini-2.0-flash-thinking-exp",
                None,
                None,
                None,
            );
            let req = result.get("request").unwrap();
            let gen_config = req.get("generationConfig").unwrap();
            let thinking_config = gen_config.get("thinkingConfig").unwrap();

            let budget = thinking_config["thinkingBudget"].as_u64().unwrap();
            assert_eq!(
                budget, 24576,
                "Gemini default thinking budget should be 24576"
            );
        }
    }

    #[test]
    fn test_gemini_pro_auto_inject_thinking() {
        // Reset thinking budget to auto mode at the start to avoid interference from parallel tests
        crate::proxy::config::update_thinking_budget_config(
            crate::proxy::config::ThinkingBudgetConfig {
                mode: crate::proxy::config::ThinkingBudgetMode::Auto,
                custom_value: 24576,
                effort: None,
            },
        );

        // Request WITHOUT thinkingConfig
        let body = json!({
            "model": "gemini-3-pro-preview",
            // No generationConfig or empty one
            "generationConfig": {}
        });

        // Test with Pro-preview model (should NOT auto-inject to avoid 400)
        let result = wrap_request(&body, "test-proj", "gemini-3-pro-preview", None, None, None);
        let req = result.get("request").unwrap();
        let gen_config = req.get("generationConfig").unwrap();

        // Should NOT have auto-injected thinkingConfig
        assert!(
            gen_config.get("thinkingConfig").is_none(),
            "Should NOT auto-inject thinkingConfig for gemini-3-pro-preview to avoid 400 error"
        );

        // Test with standard gemini-3-pro (non-preview)
        let body_std = json!({
            "model": "gemini-3-pro",
            "generationConfig": {}
        });
        let result_std = wrap_request(&body_std, "test-proj", "gemini-3-pro", None, None, None);
        let gen_config_std = result_std
            .get("request")
            .unwrap()
            .get("generationConfig")
            .unwrap();

        assert!(
            gen_config_std.get("thinkingConfig").is_some(),
            "Should still auto-inject thinkingConfig for standard gemini-3-pro"
        );
    }

    #[test]
    fn test_openai_image_params_support() {
        // Test Case 1: Standard Size + Quality (HD/4K)
        let body_1 = json!({
            "model": "gemini-3-pro-image",
            "size": "1920x1080",
            "quality": "hd",
            "prompt": "Test"
        });

        let result_1 = wrap_request(&body_1, "test-proj", "gemini-3-pro-image", None, None, None);
        let req_1 = result_1.get("request").unwrap();
        let gen_config_1 = req_1.get("generationConfig").unwrap();
        let image_config_1 = gen_config_1.get("imageConfig").unwrap();

        assert_eq!(image_config_1["aspectRatio"], "16:9");
        assert_eq!(image_config_1["imageSize"], "4K");

        // Test Case 2: Aspect Ratio String + Standard Quality
        let body_2 = json!({
            "model": "gemini-3-pro-image",
            "size": "1:1",
            "quality": "standard",
             "prompt": "Test"
        });

        let result_2 = wrap_request(&body_2, "test-proj", "gemini-3-pro-image", None, None, None);
        let req_2 = result_2.get("request").unwrap();
        let image_config_2 = req_2["generationConfig"]["imageConfig"]
            .as_object()
            .unwrap();

        assert_eq!(image_config_2["aspectRatio"], "1:1");
        assert_eq!(image_config_2["imageSize"], "1K");
    }

    #[test]
    fn test_mixed_tools_injection_gemini_native() {
        // 验证 Gemini Native 协议在 Gemini 2.0+ 下支持混合工具
        let body = json!({
            "contents": [{"parts": [{"text": "Hello"}]}],
            "tools": [{"functionDeclarations": [{"name": "get_weather", "parameters": {"type": "OBJECT", "properties": {"location": {"type": "STRING"}}}}]}],
            "generationConfig": {}
        });

        // 模拟 -online 触发的 RequestConfig
        use crate::proxy::mappers::common_utils::resolve_request_config;
        let _config =
            resolve_request_config("-online", "gemini-2.0-flash", &None, None, None, None, None);

        // 实际上 wrap_request 内部会根据 config.inject_google_search 调用 inject_google_search_tool
        // 但 wrap_request 的签名不直接接受 RequestConfig，它内部逻辑如下：
        // if config.inject_google_search { ... }

        // 我们改为直接测试涉及的 wrap_request 逻辑片段。
        // 由于测试 wrap_request 比较复杂（涉及外部 config），
        // 我们可以直接验证 inject_google_search_tool 在 native 格式下的表现。

        let mut inner_request = body.clone();
        crate::proxy::mappers::common_utils::inject_google_search_tool(
            &mut inner_request,
            Some("gemini-2.0-flash"),
        );

        let tools = inner_request["tools"]
            .as_array()
            .expect("Should have tools");
        let has_functions = tools
            .iter()
            .any(|t| t.get("functionDeclarations").is_some());
        let has_google_search = tools.iter().any(|t| t.get("googleSearch").is_some());

        assert!(has_functions, "Should contain functionDeclarations");
        assert!(
            !has_google_search,
            "Should NOT contain googleSearch due to functionDeclarations presence (v1internal limit)"
        );
    }

    #[test]
    fn test_gemini_wrapper_context_compression() {
        crate::proxy::config::update_global_compression_level("high".to_string(), true);
        let body = json!({
            "contents": [
                {
                    "role": "user",
                    "parts": [{"text": "Hello there! Could you please tell me how to fix this?"}]
                },
                {
                    "role": "model",
                    "parts": [{"text": "Basically, it appears to be a bug."}]
                },
                {
                    "role": "user",
                    "parts": [{"text": "Old message 3. I was wondering if you could help."}]
                },
                {
                    "role": "user",
                    "parts": [
                        {
                            "functionResponse": {
                                "name": "run_test",
                                "response": {
                                    "output": "Progress: 10%\nProgress: 20%\nProgress: 30%\nProgress: 40%\nProgress: 50%\nError: compilation failed"
                                }
                            }
                        }
                    ]
                },
                {
                    "role": "user",
                    "parts": [{"text": "Latest message 1. Please keep this."}]
                },
                {
                    "role": "model",
                    "parts": [{"text": "Latest message 2. Of course!"}]
                }
            ],
            "model": "gemini-2.5-pro"
        });

        let wrapped = wrap_request(&body, "test-proj", "gemini-2.5-pro", None, None, None);
        println!(
            "DEBUG: wrapped = {}",
            serde_json::to_string_pretty(&wrapped).unwrap()
        );
        let contents = wrapped["request"]["contents"].as_array().unwrap();

        let text_1 = contents[0]["parts"][0]["text"].as_str().unwrap();
        assert!(!text_1.contains("please"));
        assert!(!text_1.contains("Could you please"));

        let text_2 = contents[1]["parts"][0]["text"].as_str().unwrap();
        assert!(!text_2.contains("Basically"));

        let tool_resp = contents[3]["parts"][0]["functionResponse"]["response"]["output"]
            .as_str()
            .unwrap();
        assert!(tool_resp.contains("Collapsed"));
        assert!(tool_resp.contains("Error: compilation failed"));

        let text_5 = contents[4]["parts"][0]["text"].as_str().unwrap();
        assert!(text_5.contains("Please"));
        crate::proxy::config::update_global_compression_level("disabled".to_string(), false);
    }

    #[test]
    fn test_modern_models_thinking_level_and_official_request_id() {
        crate::proxy::config::update_thinking_budget_config(
            crate::proxy::config::ThinkingBudgetConfig::default(),
        );

        let cases = [
            ("gemini-3.1-flash-lite", "LOW"),
            ("gemini-3.5-flash-lite", "LOW"),
            ("gemini-3.8-flash-medium", "MEDIUM"),
            ("gemini-4-argon-high", "HIGH"),
            ("claude-sonnet-5-5-medium", "MEDIUM"),
            ("claude-opus-5-5-high", "HIGH"),
        ];

        for (model_id, expected_level) in cases {
            let body = json!({
                "model": model_id,
                "contents": [
                    {"role": "user", "parts": [{"text": "Turn 1"}]},
                    {"role": "model", "parts": [{"text": "Reply 1"}]},
                    {"role": "user", "parts": [{"text": "Turn 2"}]}
                ]
            });

            let wrapped = wrap_request(&body, "test-proj", model_id, None, None, None);
            assert_eq!(wrapped["requestType"], "agent");
            assert_eq!(wrapped["userAgent"], "antigravity");

            let req_id = wrapped["requestId"].as_str().expect("requestId must exist");
            let segments: Vec<&str> = req_id.split('/').collect();
            assert_eq!(
                segments.len(),
                5,
                "agent requestId must be 5 segments: {}",
                req_id
            );
            assert_eq!(segments[0], "agent");
            assert_eq!(segments[4], "3", "step_index should match contents.len()");

            let tc = &wrapped["request"]["generationConfig"]["thinkingConfig"];
            assert_eq!(
                tc["includeThoughts"], true,
                "[{}] includeThoughts must be true",
                model_id
            );
            assert_eq!(
                tc["thinkingLevel"], expected_level,
                "[{}] thinkingLevel mismatch",
                model_id
            );
            assert!(
                tc.get("thinkingBudget").is_none(),
                "[{}] modern model must NOT emit thinkingBudget",
                model_id
            );
        }
    }

    #[test]
    fn test_enabled_credit_types_configurable() {
        // 保证起始状态为默认的关闭 (false)
        crate::proxy::config::update_enable_g1_credits(false);

        let body = json!({
            "model": "gemini-3.8-flash-high",
            "contents": [{
                "role": "user",
                "parts": [{"text": "Hello"}]
            }]
        });

        // 1. 默认关闭状态：不注入 enabledCreditTypes
        let wrapped_off = wrap_request(&body, "test-proj", "gemini-3.8-flash-high", None, None, None);
        assert_eq!(
            wrapped_off.get("enabledCreditTypes"),
            None,
            "Default should NOT inject enabledCreditTypes"
        );

        // 2. 开启状态：注入 ["GOOGLE_ONE_AI"]
        crate::proxy::config::update_enable_g1_credits(true);
        let wrapped_on = wrap_request(&body, "test-proj", "gemini-3.8-flash-high", None, None, None);
        assert_eq!(
            wrapped_on.get("enabledCreditTypes"),
            Some(&json!(["GOOGLE_ONE_AI"])),
            "When enabled, should inject enabledCreditTypes: [GOOGLE_ONE_AI]"
        );

        // 3. 复原为默认关闭
        crate::proxy::config::update_enable_g1_credits(false);
        let wrapped_restored = wrap_request(&body, "test-proj", "gemini-3.8-flash-high", None, None, None);
        assert_eq!(
            wrapped_restored.get("enabledCreditTypes"),
            None,
            "Restored should NOT inject enabledCreditTypes"
        );
    }

    #[test]
    fn test_gemini_native_backfills_paired_tool_ids() {
        let body = json!({
            "model": "gemini-3.8-flash-medium",
            "contents": [
                {
                    "role": "model",
                    "parts": [
                        {
                            "functionCall": {
                                "name": "list_plugin_accounts",
                                "args": {}
                            }
                        }
                    ]
                },
                {
                    "role": "user",
                    "parts": [
                        {
                            "functionResponse": {
                                "name": "list_plugin_accounts",
                                "response": { "output": "[]" }
                            }
                        }
                    ]
                }
            ]
        });

        let wrapped = wrap_request(&body, "test-proj", "gemini-3.8-flash-medium", None, None, None);
        let contents = wrapped["request"]["contents"].as_array().unwrap();
        let fc_id = contents[0]["parts"][0]["functionCall"]["id"]
            .as_str()
            .expect("functionCall must receive an id for Gemini models");
        let fr_id = contents[1]["parts"][0]["functionResponse"]["id"]
            .as_str()
            .expect("functionResponse must receive a paired id for Gemini models");
        assert!(!fc_id.is_empty());
        assert_eq!(fc_id, fr_id);
    }

    #[test]
    fn test_parallel_fc_only_first_gets_sig_and_tiered_omits_default_max_tokens() {
        let body = json!({
            "model": "gemini-3.8-flash-tiered",
            "contents": [
                {
                    "role": "model",
                    "parts": [
                        { "functionCall": { "id": "c1", "name": "t1", "args": {} } },
                        { "functionCall": { "id": "c2", "name": "t2", "args": {} } }
                    ]
                },
                {
                    "role": "user",
                    "parts": [
                        { "functionResponse": { "id": "c1", "name": "t1", "response": { "output": "ok1" } } },
                        { "functionResponse": { "id": "c2", "name": "t2", "response": { "output": "ok2" } } }
                    ]
                }
            ]
        });

        let wrapped = wrap_request(
            &body,
            "test-proj",
            "gemini-3.8-flash-tiered",
            None,
            Some("sess-parallel-tiered"),
            None,
        );
        let model_parts = wrapped["request"]["contents"][0]["parts"].as_array().unwrap();
        assert_eq!(
            model_parts[0].get("thoughtSignature").and_then(|v| v.as_str()),
            Some(crate::proxy::mappers::common_utils::SKIP_THOUGHT_SIGNATURE_VALIDATOR)
        );
        assert!(
            model_parts[1].get("thoughtSignature").is_none(),
            "second parallel functionCall must not carry duplicate thoughtSignature"
        );

        let gen_config = &wrapped["request"]["generationConfig"];
        assert!(gen_config.get("thinkingConfig").is_some());
        assert!(
            gen_config.get("maxOutputTokens").is_none(),
            "gemini-3.8-flash-tiered without explicit maxOutputTokens must omit maxOutputTokens"
        );
    }

    #[test]
    fn test_native_function_response_normalized_to_output_string() {
        let body = json!({
            "model": "gemini-3.1-flash-lite",
            "contents": [
                {
                    "role": "model",
                    "parts": [
                        { "functionCall": { "name": "run_cmd", "args": { "cmd": "ls" } } }
                    ]
                },
                {
                    "role": "user",
                    "parts": [
                        {
                            "functionResponse": {
                                "name": "run_cmd",
                                "response": { "result": { "exit_code": 0, "stdout": "ok" } }
                            }
                        }
                    ]
                }
            ]
        });

        let wrapped = wrap_request(&body, "test-proj", "gemini-3.1-flash-lite", None, Some("sess-fr"), None);
        let resp = &wrapped["request"]["contents"][1]["parts"][0]["functionResponse"]["response"];
        assert!(resp.get("result").is_none(), "legacy result key must be migrated");
        assert_eq!(
            resp.get("output").and_then(|v| v.as_str()),
            Some(r#"{"exit_code":0,"stdout":"ok"}"#)
        );
        assert_eq!(
            wrapped["request"]["generationConfig"]["thinkingConfig"],
            json!({ "includeThoughts": true, "thinkingLevel": "LOW" })
        );
        assert_eq!(
            wrapped["request"]["generationConfig"]["maxOutputTokens"],
            json!(65535)
        );
    }

    #[test]
    fn test_adaptive_preserves_explicit_max_output_tokens_and_aligns_flash_levels() {
        // Explicit maxOutputTokens on thinkingLevel/adaptive models must be preserved
        let explicit_body = json!({
            "model": "gemini-3.8-flash-medium",
            "generationConfig": { "maxOutputTokens": 4096 },
            "contents": [{ "role": "user", "parts": [{ "text": "Hi" }] }]
        });
        let explicit_wrapped = wrap_request(
            &explicit_body,
            "test-proj",
            "gemini-3.8-flash-medium",
            None,
            Some("sess-explicit-max"),
            None,
        );
        assert_eq!(
            explicit_wrapped["request"]["generationConfig"]["maxOutputTokens"],
            json!(4096)
        );
        assert_eq!(
            explicit_wrapped["request"]["generationConfig"]["thinkingConfig"],
            json!({ "includeThoughts": true, "thinkingLevel": "MEDIUM" })
        );

        let warmup_like_body = json!({
            "model": "gemini-3.1-flash-lite",
            "generationConfig": { "maxOutputTokens": 128 },
            "contents": [{ "role": "user", "parts": [{ "text": "ping" }] }]
        });
        let warmup_wrapped = wrap_request(
            &warmup_like_body,
            "test-proj",
            "gemini-3.1-flash-lite",
            None,
            Some("sess-explicit-128"),
            None,
        );
        assert_eq!(
            warmup_wrapped["request"]["generationConfig"]["maxOutputTokens"],
            json!(128)
        );

        // Omitted maxOutputTokens still injects model default cap
        let omitted_body = json!({
            "model": "gemini-3.8-flash-medium",
            "contents": [{ "role": "user", "parts": [{ "text": "Hi" }] }]
        });
        let omitted_wrapped = wrap_request(
            &omitted_body,
            "test-proj",
            "gemini-3.8-flash-medium",
            None,
            Some("sess-omitted-max"),
            None,
        );
        assert_eq!(
            omitted_wrapped["request"]["generationConfig"]["maxOutputTokens"],
            json!(65536)
        );

        // gemini-2.5-flash -> LOW (65535); gemini-3-flash -> HIGH (65536)
        let f25_wrapped = wrap_request(
            &json!({ "contents": [{ "role": "user", "parts": [{ "text": "Hi" }] }] }),
            "test-proj",
            "gemini-2.5-flash",
            None,
            Some("sess-25f"),
            None,
        );
        assert_eq!(
            f25_wrapped["request"]["generationConfig"]["thinkingConfig"],
            json!({ "includeThoughts": true, "thinkingLevel": "LOW" })
        );
        assert_eq!(
            f25_wrapped["request"]["generationConfig"]["maxOutputTokens"],
            json!(65535)
        );
        assert_eq!(
            f25_wrapped["request"]["labels"]["model_enum"],
            "MODEL_GOOGLE_GEMINI_2_5_FLASH"
        );

        let f3_wrapped = wrap_request(
            &json!({ "contents": [{ "role": "user", "parts": [{ "text": "Hi" }] }] }),
            "test-proj",
            "gemini-3-flash",
            None,
            Some("sess-3f"),
            None,
        );
        assert_eq!(
            f3_wrapped["request"]["generationConfig"]["thinkingConfig"],
            json!({ "includeThoughts": true, "thinkingLevel": "HIGH" })
        );
        assert_eq!(
            f3_wrapped["request"]["generationConfig"]["maxOutputTokens"],
            json!(65536)
        );
        assert_eq!(
            f3_wrapped["request"]["labels"]["model_enum"],
            "MODEL_PLACEHOLDER_M18"
        );
    }

    #[test]
    fn test_gemini_official_outer_and_inner_key_order() {
        let body = json!({
            "contents": [{ "role": "user", "parts": [{ "text": "Inspect" }] }],
            "tools": [{
                "functionDeclarations": [{
                    "name": "list_dir",
                    "description": "List directory",
                    "parameters": { "type": "object", "properties": {} }
                }]
            }],
            "toolConfig": { "functionCallingConfig": { "mode": "VALIDATED" } }
        });
        let wrapped = wrap_request(
            &body,
            "test-proj",
            "gemini-3.8-flash-high",
            None,
            Some("sess-order"),
            None,
        );
        let outer_keys: Vec<&str> = wrapped
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            outer_keys,
            vec![
                "project",
                "requestId",
                "request",
                "model",
                "userAgent",
                "requestType"
            ]
        );

        let inner_keys: Vec<&str> = wrapped["request"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            inner_keys,
            vec![
                "contents",
                "systemInstruction",
                "tools",
                "toolConfig",
                "labels",
                "generationConfig"
            ]
        );

        let ws = wrap_request(
            &json!({ "contents": [{ "role": "user", "parts": [{ "text": "Latest rust release" }] }] }),
            "test-proj",
            "gemini-2.5-flash-online",
            None,
            Some("sess-ws-order"),
            None,
        );
        let ws_outer_keys: Vec<&str> = ws
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            ws_outer_keys,
            vec!["project", "request", "model", "userAgent", "requestType"]
        );
        assert_eq!(ws["request"]["tools"].as_array().unwrap().len(), 1);
        assert!(ws["request"]["tools"][0].get("googleSearch").is_some());

        // Bare Gemini agent request without tools gets 14 official default tools without fabricated <tool_availability>
        let bare = wrap_request(
            &json!({ "contents": [{ "role": "user", "parts": [{ "text": "Explain HTTP keepalive" }] }] }),
            "test-proj",
            "gemini-3.8-flash-high",
            None,
            Some("sess-bare-tools"),
            None,
        );
        assert_eq!(bare["request"]["tools"].as_array().unwrap().len(), 14);
        assert!(!bare["request"]["systemInstruction"]["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("<tool_availability>"));
        let bare_keys: Vec<&str> = bare["request"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            bare_keys,
            vec![
                "contents",
                "systemInstruction",
                "tools",
                "labels",
                "generationConfig"
            ]
        );
    }

    #[test]
    fn test_replay_186_hydrogen_sonar_json_mode_no_tools() {
        // 1:1 replay of 186 node id=3b6197ee:
        // Gemini native request, gemini-4-hydrogen-sonar, single-turn, no tools,
        // generationConfig: {"responseMimeType": "application/json"}, omitted maxOutputTokens.
        let body = json!({
            "contents": [{
                "role": "user",
                "parts": [{ "text": "Extract product modules from the specification." }]
            }],
            "generationConfig": {
                "responseMimeType": "application/json"
            }
        });

        let wrapped = wrap_request(
            &body,
            "proj-186-replay",
            "gemini-4-hydrogen-sonar",
            None,
            Some("sess-3b6197ee"),
            None,
        );

        let inner = &wrapped["request"];
        assert_eq!(wrapped["model"], "gemini-4-hydrogen-sonar");
        assert_eq!(wrapped["requestType"], "agent");
        // 14 official IDE fallback tools injected
        assert_eq!(inner["tools"].as_array().unwrap().len(), 14);
        // Official model_enum for gemini-4-hydrogen-sonar
        assert_eq!(inner["labels"]["model_enum"], "MODEL_PLACEHOLDER_M578");
        // generationConfig strictly whitelisted & ordered {maxOutputTokens, thinkingConfig}
        let gen_obj = inner["generationConfig"].as_object().unwrap();
        assert!(gen_obj.get("responseMimeType").is_none());
        let gen_keys: Vec<&str> = gen_obj.keys().map(String::as_str).collect();
        assert_eq!(gen_keys, vec!["maxOutputTokens", "thinkingConfig"]);
        let tc_keys: Vec<&str> = gen_obj["thinkingConfig"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(tc_keys, vec!["includeThoughts", "thinkingLevel"]);
        assert_eq!(gen_obj["maxOutputTokens"], 65536);
        assert_eq!(gen_obj["thinkingConfig"]["includeThoughts"], true);
        // JSON output instruction preserved on user prompt
        let user_text = inner["contents"][0]["parts"][0]["text"].as_str().unwrap();
        assert!(user_text.contains("Respond with valid JSON only"));
    }

    #[test]
    fn test_replay_186_dec05_toolconfig_auto_and_cross_account_handoff() {
        // Replay of 154.44.1.151 request carrying non-official toolConfig + foreign account thoughtSignature
        let mut body = json!({
            "contents": [
                { "role": "user", "parts": [{ "text": "<compacted-summary>previous turns</compacted-summary>\nContinue task." }] },
                {
                    "role": "model",
                    "parts": [
                        { "text": "Account A private reasoning", "thought": true, "thoughtSignature": "Zm9yZWlnbl9zaWdfYQ==" },
                        { "functionCall": { "name": "list_dir", "args": { "path": "." } }, "thoughtSignature": "Zm9yZWlnbl9zaWdfYQ==" }
                    ]
                },
                {
                    "role": "user",
                    "parts": [
                        { "functionResponse": { "name": "list_dir", "response": { "result": "ok" } } }
                    ]
                }
            ],
            "tools": [{
                "functionDeclarations": [{
                    "name": "list_dir",
                    "description": "List dir",
                    "parameters": { "type": "object", "properties": {} }
                }]
            }],
            "toolConfig": {
                "functionCallingConfig": { "mode": "AUTO" },
                "includeServerSideToolInvocations": true
            }
        });

        // Prompt sanitizer strips <compacted-summary>
        crate::proxy::mappers::prompt_sanitizer::PromptSanitizer::sanitize_gemini_payload(&mut body);
        let mut wrapped = wrap_request(
            &body,
            "proj-186-replay",
            "gemini-4-hydrogen-medium",
            None,
            Some("sess-dec05"),
            None,
        );
        // Simulate handoff to Account B: sanitize foreign thought & thoughtSignature
        let replaced =
            crate::proxy::mappers::common_utils::sanitize_foreign_account_signatures(
                &mut wrapped,
                "sess-dec05",
                "account-b",
                "gemini-4-hydrogen-medium",
            );

        let inner = &wrapped["request"];
        assert!(replaced > 0);
        // toolConfig with AUTO + includeServerSideToolInvocations must be stripped completely
        assert!(inner.get("toolConfig").is_none());
        // Account A thought: true stripped; functionCall signature replaced with official base64 sentinel
        let model_parts = inner["contents"][1]["parts"].as_array().unwrap();
        assert!(model_parts.iter().all(|p| p.get("thought") != Some(&json!(true))));
        let fc_part = model_parts
            .iter()
            .find(|p| p.get("functionCall").is_some())
            .expect("functionCall part must be preserved");
        assert_eq!(
            fc_part["thoughtSignature"],
            crate::proxy::mappers::common_utils::SKIP_THOUGHT_SIGNATURE_VALIDATOR
        );
        // Official model_enum & 262144 maxOutputTokens for gemini-4-hydrogen-medium
        assert_eq!(inner["labels"]["model_enum"], "MODEL_PLACEHOLDER_M526");
        assert_eq!(inner["generationConfig"]["maxOutputTokens"], 262144);
    }

    #[test]
    fn test_replay_openai_json_object_no_tools_carbon_medium() {
        let req: crate::proxy::mappers::openai::OpenAIRequest = serde_json::from_value(json!({
            "model": "gemini-4-carbon-medium",
            "messages": [
                { "role": "user", "content": "Return {\"status\": \"ok\"}" }
            ],
            "response_format": { "type": "json_object" },
            "max_tokens": 262144
        }))
        .unwrap();

        let (out, _, _, _) = crate::proxy::mappers::openai::transform_openai_request(
            &req,
            "proj-openai-json",
            "gemini-4-carbon-medium",
            None,
        );

        let inner = &out["request"];
        assert_eq!(inner["tools"].as_array().unwrap().len(), 14);
        assert_eq!(inner["labels"]["model_enum"], "MODEL_PLACEHOLDER_M437");
        let gen_obj = inner["generationConfig"].as_object().unwrap();
        assert!(gen_obj.get("responseMimeType").is_none());
        assert!(gen_obj.keys().all(|k| k == "thinkingConfig" || k == "maxOutputTokens"));
        assert_eq!(gen_obj["maxOutputTokens"], 262144);
        let user_text = inner["contents"][0]["parts"][0]["text"].as_str().unwrap();
        assert!(user_text.contains("Respond with valid JSON only"));
    }

    #[test]
    fn test_replay_xhigh_thinking_level_across_all_three_protocols() {
        // 1. Gemini protocol
        let gem = wrap_request(
            &json!({ "contents": [{ "role": "user", "parts": [{ "text": "Solve" }] }] }),
            "proj-xhigh",
            "gemini-4-neon-xhigh",
            None,
            Some("sess-xhigh-gem"),
            None,
        );
        assert_eq!(gem["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"], 100);
        assert_eq!(gem["request"]["generationConfig"]["maxOutputTokens"], 262144);
        assert_eq!(gem["request"]["labels"]["model_enum"], "MODEL_PLACEHOLDER_M535");

        // Tiered-high vs tiered-xhigh suffix disambiguation
        let tiered_high = wrap_request(
            &json!({ "contents": [{ "role": "user", "parts": [{ "text": "Solve" }] }] }),
            "proj-th",
            "gemini-4-hydrogen-tiered-high",
            None,
            Some("sess-th"),
            None,
        );
        assert_eq!(tiered_high["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"], "HIGH");
        assert_eq!(tiered_high["request"]["labels"]["model_enum"], "MODEL_PLACEHOLDER_M530");

        let tiered_xhigh = wrap_request(
            &json!({ "contents": [{ "role": "user", "parts": [{ "text": "Solve" }] }] }),
            "proj-txh",
            "gemini-4-hydrogen-tiered-xhigh",
            None,
            Some("sess-txh"),
            None,
        );
        assert_eq!(tiered_xhigh["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"], 100);
        assert_eq!(tiered_xhigh["request"]["labels"]["model_enum"], "MODEL_PLACEHOLDER_M531");

        // 2. OpenAI protocol
        let oai_req: crate::proxy::mappers::openai::OpenAIRequest = serde_json::from_value(json!({
            "model": "gemini-4-neon-xhigh",
            "messages": [{ "role": "user", "content": "Solve" }],
            "max_tokens": 262144
        }))
        .unwrap();
        let (oai, _, _, _) = crate::proxy::mappers::openai::transform_openai_request(
            &oai_req,
            "proj-xhigh",
            "gemini-4-neon-xhigh",
            None,
        );
        assert_eq!(oai["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"], 100);
        assert_eq!(oai["request"]["generationConfig"]["maxOutputTokens"], 262144);
        assert_eq!(oai["request"]["labels"]["model_enum"], "MODEL_PLACEHOLDER_M535");

        // 3. Claude protocol
        let claude_req: crate::proxy::mappers::claude::ClaudeRequest = serde_json::from_value(json!({
            "model": "gemini-4-neon-xhigh",
            "max_tokens": 262144,
            "thinking": { "type": "enabled", "budget_tokens": 16000 },
            "messages": [{ "role": "user", "content": "Solve" }]
        }))
        .unwrap();
        let claude = crate::proxy::mappers::claude::transform_claude_request_in(
            &claude_req,
            "proj-xhigh",
            false,
            None,
            "gemini-4-neon-xhigh",
            None,
        )
        .unwrap();
        assert_eq!(claude["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"], 100);
        assert_eq!(claude["request"]["generationConfig"]["maxOutputTokens"], 262144);
        assert_eq!(claude["request"]["labels"]["model_enum"], "MODEL_PLACEHOLDER_M535");
    }

    #[test]
    fn test_replay_forced_tool_choice_validated_only() {
        let gem = wrap_request(
            &json!({
                "contents": [{ "role": "user", "parts": [{ "text": "Run tool" }] }],
                "tools": [{
                    "functionDeclarations": [{
                        "name": "ping",
                        "description": "Ping",
                        "parameters": { "type": "object", "properties": {} }
                    }]
                }],
                "toolConfig": {
                    "functionCallingConfig": { "mode": "ANY" },
                    "includeServerSideToolInvocations": true
                }
            }),
            "proj-forced",
            "gemini-4-hydrogen-high",
            None,
            Some("sess-forced"),
            None,
        );
        assert_eq!(
            gem["request"]["toolConfig"],
            json!({ "functionCallingConfig": { "mode": "VALIDATED" } })
        );
    }

    #[test]
    fn test_dynamic_model_enum_and_official_capture_dump_contract() {
        // 1. Dynamic registration from fetchAvailableModels overrides fallback
        crate::proxy::model_specs::register_dynamic_model_metadata(
            "gemini-9-future-test",
            Some("MODEL_PLACEHOLDER_M999"),
            Some(196608),
        );
        let future = wrap_request(
            &json!({ "contents": [{ "role": "user", "parts": [{ "text": "Hi" }] }] }),
            "proj-dyn",
            "gemini-9-future-test",
            None,
            Some("sess-dyn"),
            None,
        );
        assert_eq!(future["request"]["labels"]["model_enum"], "MODEL_PLACEHOLDER_M999");

        // 2. Contract check against local official capture_out/antigravity_dump.jsonl if present
        let dump_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("capture_out")
            .join("antigravity_dump.jsonl");
        if let Ok(content) = std::fs::read_to_string(&dump_path) {
            let mut official_agent_inner_keys = std::collections::BTreeSet::new();
            let mut official_agent_gencfg_keys = std::collections::BTreeSet::new();
            let mut checked_models = 0usize;

            for line in content.lines() {
                let Ok(rec) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let url = rec
                    .get("request")
                    .and_then(|r| r.get("path").or_else(|| r.get("url")))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if url.contains("fetchAvailableModels") {
                    if let Some(resp_body) = rec.get("response").and_then(|r| r.get("body")) {
                        let parsed = if let Some(s) = resp_body.as_str() {
                            serde_json::from_str::<Value>(s).ok()
                        } else {
                            Some(resp_body.clone())
                        };
                        if let Some(models) = parsed
                            .as_ref()
                            .and_then(|v| v.get("models"))
                            .and_then(Value::as_object)
                        {
                            for (mid, info) in models {
                                if let Some(official_enum) =
                                    info.get("model").and_then(Value::as_str)
                                {
                                    if mid.starts_with("gemini-4-")
                                        || mid.starts_with("gemini-pro-orchestrator")
                                        || mid == "gemini-flash-worker-agy"
                                    {
                                        assert_eq!(
                                            crate::proxy::common::session::resolve_official_model_enum(mid),
                                            official_enum,
                                            "Static model_enum mismatch against official fetchAvailableModels for {mid}"
                                        );
                                        checked_models += 1;
                                    }
                                }
                            }
                        }
                    }
                } else if url.contains("GenerateContent") {
                    if let Some(req_body) = rec.get("request").and_then(|r| r.get("body")) {
                        let parsed = if let Some(s) = req_body.as_str() {
                            serde_json::from_str::<Value>(s).ok()
                        } else {
                            Some(req_body.clone())
                        };
                        if let Some(b) = parsed {
                            if b.get("requestType").and_then(Value::as_str) == Some("agent") {
                                if let Some(inner) = b.get("request").and_then(Value::as_object) {
                                    for k in inner.keys() {
                                        official_agent_inner_keys.insert(k.clone());
                                    }
                                    if let Some(gc) =
                                        inner.get("generationConfig").and_then(Value::as_object)
                                    {
                                        for gk in gc.keys() {
                                            official_agent_gencfg_keys.insert(gk.clone());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            assert!(checked_models >= 15, "Expected >= 15 gemini-4 models verified from dump");
            assert!(!official_agent_inner_keys.is_empty());
            assert!(!official_agent_gencfg_keys.is_empty());

            // Verify our wrapped 186 replay packet is a strict subset of official capture keys
            let replay = wrap_request(
                &json!({
                    "contents": [{ "role": "user", "parts": [{ "text": "Check contract" }] }],
                    "generationConfig": { "responseMimeType": "application/json", "temperature": 0.2 },
                    "toolConfig": { "functionCallingConfig": { "mode": "AUTO" }, "includeServerSideToolInvocations": true }
                }),
                "proj-contract",
                "gemini-4-hydrogen-sonar",
                None,
                Some("sess-contract"),
                None,
            );
            for k in replay["request"].as_object().unwrap().keys() {
                assert!(
                    official_agent_inner_keys.contains(k),
                    "Unexpected non-official inner key in wrapped agent request: {k}"
                );
            }
            for gk in replay["request"]["generationConfig"]
                .as_object()
                .unwrap()
                .keys()
            {
                assert!(
                    official_agent_gencfg_keys.contains(gk),
                    "Unexpected non-official generationConfig key in wrapped agent request: {gk}"
                );
            }
        }
    }

    #[test]
    fn test_replay_trulalipskar_multiturn_no_cloned_signatures_and_fr_role_parity() {
        let sig_cache = crate::proxy::SignatureCache::global();
        let real_session_sig = format!("E{}", "a".repeat(95));
        let real_tool_sig_154 = format!("E{}", "b".repeat(95));
        let real_dup_client_sig = format!("E{}", "c".repeat(95));

        sig_cache.cache_session_signature("sid-trulalipskar-test", real_session_sig.clone(), 12);
        sig_cache.cache_tool_signature("call_owned_154", real_tool_sig_154.clone());

        let synthetic_req = json!({
            "model": "gemini-4-hydrogen-medium",
            "generationConfig": {
                "maxOutputTokens": 32768
            },
            "toolConfig": {
                "functionCallingConfig": { "mode": "AUTO" },
                "includeServerSideToolInvocations": true
            },
            "tools": [{
                "functionDeclarations": [{
                    "name": "run_code",
                    "description": "Execute JavaScript",
                    "parametersJsonSchema": {
                        "type": "object",
                        "properties": {
                            "code": { "type": "string" }
                        },
                        "required": ["code"]
                    }
                }]
            }],
            "contents": [
                { "role": "user", "parts": [{ "text": "Start task" }] },
                // Unsigned historical functionCall #1 (no cached tool_id) -> must get Base64 sentinel, NOT session sig
                { "role": "model", "parts": [{ "functionCall": { "id": "call_hist_1", "name": "run_code", "args": { "code": "1" } } }] },
                { "role": "user", "parts": [{ "functionResponse": { "id": "call_hist_1", "name": "run_code", "response": { "output": "ok1" } } }] },
                // Unsigned historical functionCall #2 -> must ALSO get Base64 sentinel (zero session-sig cloning)
                { "role": "model", "parts": [{ "functionCall": { "id": "call_hist_2", "name": "run_code", "args": { "code": "2" } } }] },
                { "role": "user", "parts": [{ "functionResponse": { "id": "call_hist_2", "name": "run_code", "response": { "output": "ok2" } } }] },
                // Raw ASCII sentinel on both functionCall and plain text -> functionCall upgrades to Base64 sentinel, text strips sentinel
                { "role": "model", "parts": [
                    { "text": "narrating", "thoughtSignature": "skip_thought_signature_validator" },
                    { "functionCall": { "id": "call_raw_sentinel", "name": "run_code", "args": { "code": "3" } }, "thoughtSignature": "skip_thought_signature_validator" }
                ]},
                { "role": "user", "parts": [{ "functionResponse": { "id": "call_raw_sentinel", "name": "run_code", "response": { "output": "ok3" } } }] },
                // Unsigned functionCall whose call_id IS in SignatureCache -> recovers exact 1:1 real signature
                { "role": "model", "parts": [{ "functionCall": { "id": "call_owned_154", "name": "run_code", "args": { "code": "4" } } }] },
                { "role": "user", "parts": [{ "functionResponse": { "id": "call_owned_154", "name": "run_code", "response": { "output": "ok4" } } }] },
                // Duplicate real signature sent across two turns -> turn A keeps it, turn B must downgrade to Base64 sentinel
                { "role": "model", "parts": [{ "functionCall": { "id": "call_dup_a", "name": "run_code", "args": { "code": "5" } }, "thoughtSignature": real_dup_client_sig }] },
                { "role": "user", "parts": [{ "functionResponse": { "id": "call_dup_a", "name": "run_code", "response": { "output": "ok5" } } }] },
                { "role": "model", "parts": [{ "functionCall": { "id": "call_dup_b", "name": "run_code", "args": { "code": "6" } }, "thoughtSignature": real_dup_client_sig }] },
                { "role": "user", "parts": [{ "functionResponse": { "id": "call_dup_b", "name": "run_code", "response": { "output": "ok6" } } }] }
            ]
        });

        let wrapped = wrap_request(
            &synthetic_req,
            "proj-trula",
            "gemini-4-hydrogen-medium",
            None,
            Some("sid-trulalipskar-test"),
            None,
        );

        // 1. Official spec maxOutputTokens enforced on gemini-4-* (32768 -> 262144), toolConfig stripped
        assert_eq!(
            wrapped["request"]["generationConfig"],
            json!({
                "maxOutputTokens": 262144,
                "thinkingConfig": {
                    "includeThoughts": true,
                    "thinkingLevel": "MEDIUM"
                }
            })
        );
        assert!(wrapped["request"].get("toolConfig").is_none());
        assert!(
            wrapped["request"]["tools"][0]["functionDeclarations"][0]
                .get("parametersJsonSchema")
                .is_none()
        );
        assert_eq!(
            wrapped["request"]["tools"][0]["functionDeclarations"][0]["parameters"]["type"],
            "OBJECT"
        );

        let contents = wrapped["request"]["contents"].as_array().unwrap();
        let sentinel = crate::proxy::mappers::common_utils::SKIP_THOUGHT_SIGNATURE_VALIDATOR;

        // 2. Unsigned historical calls get Base64 sentinel, NEVER cloned session signature
        assert_eq!(contents[1]["parts"][0]["thoughtSignature"], sentinel);
        assert_eq!(contents[3]["parts"][0]["thoughtSignature"], sentinel);
        // Raw sentinel on text stripped; raw sentinel on functionCall converted to Base64 sentinel
        assert!(contents[5]["parts"][0].get("thoughtSignature").is_none());
        assert_eq!(contents[5]["parts"][1]["thoughtSignature"], sentinel);
        // Exact 1:1 tool_id cache recovery works
        assert_eq!(
            contents[7]["parts"][0]["thoughtSignature"],
            real_tool_sig_154
        );
        // Duplicate real signature across turns: first kept, second downgraded to sentinel
        assert_eq!(
            contents[9]["parts"][0]["thoughtSignature"],
            real_dup_client_sig
        );
        assert_eq!(contents[11]["parts"][0]["thoughtSignature"], sentinel);

        // 3. All pure functionResponse turns on Gemini model use official `role: "model"` (16,991/16,991 captures)
        for idx in [2usize, 4, 6, 8, 10, 12] {
            assert_eq!(
                contents[idx]["role"], "model",
                "Gemini pure functionResponse turn {idx} must have role == 'model'"
            );
        }

        // 4. Verify zero duplicate real signatures across entire request
        let mut real_sigs_seen = std::collections::HashSet::new();
        for turn in contents {
            for p in turn["parts"].as_array().unwrap() {
                if let Some(sig) = p.get("thoughtSignature").and_then(Value::as_str) {
                    assert_ne!(sig, "skip_thought_signature_validator");
                    assert_ne!(
                        sig, real_session_sig,
                        "Session signature must never be cloned onto historical unsigned turns"
                    );
                    if sig != sentinel {
                        assert!(
                            real_sigs_seen.insert(sig.to_string()),
                            "Duplicate real thoughtSignature detected across turns: {sig}"
                        );
                    }
                }
            }
        }

        // 5. Claude model invariance: pure functionResponse turns MUST remain `role: "user"`
        let claude_wrapped = wrap_request(
            &synthetic_req,
            "proj-claude",
            "claude-sonnet-5-5-high",
            None,
            Some("sid-claude-fr-role"),
            None,
        );
        let claude_contents = claude_wrapped["request"]["contents"].as_array().unwrap();
        for idx in [2usize, 4, 6, 8, 10, 12] {
            assert_eq!(
                claude_contents[idx]["role"], "user",
                "Claude pure functionResponse turn {idx} must preserve role == 'user'"
            );
        }
        // Duplicate real signature on Claude turn 11 must be stripped (no Gemini Base64 sentinel on Claude)
        assert!(claude_contents[11]["parts"][0]
            .get("thoughtSignature")
            .is_none());

        // 6. If the real 428KB 209-turn trulalipskar 403 packet is present locally, replay it through
        //    the exact Gemini handler pipeline (wrap_request -> sanitize_foreign_account_signatures -> PromptSanitizer)
        //    even when SignatureCache holds a cached real session signature for that exact session!
        let real_packet_path = std::path::Path::new(
            r"C:\Users\Administrator\.gemini\antigravity\brain\3d0769cc-e890-4f6e-a4c6-ffa951ac096b\scratch\trulalipskar_403_req.json",
        );
        if real_packet_path.exists() {
            let row_raw = std::fs::read_to_string(real_packet_path).unwrap();
            let row_json: Value = serde_json::from_str(&row_raw).unwrap();
            let req_body_str = row_json["request_body"].as_str().unwrap();
            let client_body: Value = serde_json::from_str(req_body_str).unwrap();

            // Simulate the exact bug trigger: session already has trulalipskar's own real signature cached!
            let trula_owned_sig = format!("E{}", "d".repeat(95));
            sig_cache.cache_thinking_family(
                trula_owned_sig.clone(),
                "gemini-4-hydrogen-medium".to_string(),
            );
            sig_cache.cache_signature_owner(&trula_owned_sig, "acct-trulalipskar");
            sig_cache.cache_session_signature(
                "sid-9ae8ee6254a01a96",
                trula_owned_sig.clone(),
                200,
            );
            // Suppose 1 recent tool call had its own unique signature cached 1:1 by call_id
            let first_fc_id = client_body["contents"]
                .as_array()
                .unwrap()
                .iter()
                .find_map(|c| {
                    c["parts"]
                        .as_array()?
                        .iter()
                        .find_map(|p| p.get("functionCall")?.get("id")?.as_str())
                })
                .unwrap()
                .to_string();
            let exact_fc_sig = format!("E{}", "e".repeat(95));
            sig_cache.cache_thinking_family(
                exact_fc_sig.clone(),
                "gemini-4-hydrogen-medium".to_string(),
            );
            sig_cache.cache_signature_owner(&exact_fc_sig, "acct-trulalipskar");
            sig_cache.cache_tool_signature(&first_fc_id, exact_fc_sig.clone());

            let mut replayed = wrap_request(
                &client_body,
                "proj-186",
                "gemini-4-hydrogen-medium",
                None,
                Some("sid-9ae8ee6254a01a96"),
                None,
            );
            crate::proxy::mappers::common_utils::sanitize_foreign_account_signatures(
                &mut replayed,
                "sid-9ae8ee6254a01a96",
                "acct-trulalipskar",
                "gemini-4-hydrogen-medium",
            );
            crate::proxy::mappers::prompt_sanitizer::PromptSanitizer::sanitize_gemini_payload(
                &mut replayed,
            );

            assert_eq!(
                replayed["request"]["generationConfig"],
                json!({
                    "maxOutputTokens": 262144,
                    "thinkingConfig": {
                        "includeThoughts": true,
                        "thinkingLevel": "MEDIUM"
                    }
                })
            );
            assert!(replayed["request"].get("toolConfig").is_none());

            let rep_contents = replayed["request"]["contents"].as_array().unwrap();
            assert_eq!(rep_contents.len(), 209);

            let mut fc_total = 0usize;
            let mut fr_total = 0usize;
            let mut unique_real_sigs = std::collections::HashSet::new();
            for (ti, turn) in rep_contents.iter().enumerate() {
                let parts = turn["parts"].as_array().unwrap();
                let is_pure_fr =
                    !parts.is_empty() && parts.iter().all(|p| p.get("functionResponse").is_some());
                if is_pure_fr {
                    fr_total += 1;
                    assert_eq!(
                        turn["role"], "model",
                        "Real 209-turn replay: functionResponse turn {ti} must be role='model'"
                    );
                }
                for p in parts {
                    if p.get("functionCall").is_some() {
                        fc_total += 1;
                        let sig = p["thoughtSignature"]
                            .as_str()
                            .expect("Every Gemini functionCall in 209-turn replay must have thoughtSignature");
                        assert_ne!(sig, "skip_thought_signature_validator");
                        assert_ne!(
                            sig, trula_owned_sig,
                            "Session signature must NOT be cloned onto any unsigned functionCall in 209-turn replay"
                        );
                        if sig != sentinel {
                            assert!(
                                unique_real_sigs.insert(sig.to_string()),
                                "Duplicate real signature in 209-turn replay at turn {ti}"
                            );
                        }
                    } else {
                        assert!(
                            p.get("thoughtSignature").is_none(),
                            "Non-functionCall part at turn {ti} must not retain sentinel signature"
                        );
                    }
                }
            }
            assert_eq!(fc_total, 87);
            assert_eq!(fr_total, 87);
            assert_eq!(
                unique_real_sigs.len(),
                1,
                "Exactly the 1 call_id-matched signature should be restored; all other 86 unsigned/sentinel calls use Base64 sentinel"
            );
            assert!(unique_real_sigs.contains(&exact_fc_sig));
        }
    }
}
