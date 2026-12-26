use crate::catalog::{Model, Profile};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::Arc};

pub(super) const FUSION: &str = "hydra-gpt-fusion";

pub(super) fn base(id: &str) -> &str {
    id.strip_suffix("-fast").unwrap_or(id)
}

pub(super) fn is_gpt(id: &str) -> bool {
    id.get(..4).is_some_and(|s| s.eq_ignore_ascii_case("gpt-"))
}

pub(super) fn needs_restored_tier(params: &Value) -> bool {
    let Some(id) = params["model"].as_str() else {
        return true;
    };
    is_gpt(id.strip_prefix("hydra-chatgpt/").unwrap_or(id))
        && params["inference"]["contextTier"].is_null()
}

#[derive(Clone)]
pub(super) struct Catalog(pub Arc<[Model]>);

fn native(row: &Value) -> bool {
    row["customModel"].is_null()
        && row["custom_model"].is_null()
        && matches!(
            row["provider"]["type"].as_str(),
            None | Some("copilot" | "capi")
        )
}

fn intersect_efforts(row: &mut Value, model: &Model, fields: &[&str]) {
    for field in fields {
        if let Some(efforts) = row.pointer_mut(field).and_then(Value::as_array_mut) {
            efforts.retain(|item| model.efforts.iter().any(|e| item == e));
        }
    }
    if let Some(default) = row["defaultReasoningEffort"].as_str()
        && fields
            .iter()
            .find_map(|field| row.pointer(field).and_then(Value::as_array))
            .is_some_and(|levels| !levels.iter().any(|item| item == default))
        && let Some(fields) = row.as_object_mut()
    {
        fields.remove("defaultReasoningEffort");
    }
}

impl Catalog {
    pub fn find(&self, id: &str) -> Result<&Model> {
        self.0
            .iter()
            .find(|model| model.slug == id)
            .context("此 GPT 不在 ChatGPT 订阅目录中，请重新选择模型或运行 vscode setup")
    }

    pub fn list(&self, session: bool, result: &mut Value) -> Result<()> {
        let key = if session { "list" } else { "models" };
        let rows = result[key]
            .as_array_mut()
            .context("Copilot 模型目录格式无效")?;
        rows.retain(|row| {
            row["id"].as_str().is_none_or(|id| {
                !native(row) || !is_gpt(id) || self.0.iter().any(|model| model.slug == id)
            })
        });
        let mut variants = Vec::new();
        let mut fusion = None;
        let mut fusion_vision = true;
        for row in rows.iter_mut().filter(|row| native(row)) {
            let Some(id) = row["id"].as_str().filter(|id| is_gpt(id)) else {
                continue;
            };
            let model = self.find(id)?;
            if let Some(limits) = row.pointer_mut("/capabilities/limits") {
                apply_limits(limits, &model.profile("max", "auto")?)?;
            }
            // VS Code 从这两个档位生成上下文菜单。全局目录为 SDK 结构，会话目录为 CAPI 原始结构。
            for (field, window) in [
                ("/billing/tokenPrices/maxPromptTokens", model.window),
                (
                    "/billing/tokenPrices/longContext/maxPromptTokens",
                    model.max_window,
                ),
                (
                    "/billing/token_prices/default/max_prompt_tokens",
                    model.window,
                ),
                (
                    "/billing/token_prices/long_context/max_prompt_tokens",
                    model.max_window,
                ),
            ] {
                if let Some(value) = row.pointer_mut(field).filter(|v| v.is_number()) {
                    *value = window.into();
                }
            }
            if !model.vision
                && let Some(vision) = row
                    .pointer_mut("/capabilities/supports/vision")
                    .filter(|v| **v == true)
            {
                *vision = false.into();
            }
            intersect_efforts(
                row,
                model,
                &[
                    "/supportedReasoningEfforts",
                    "/capabilities/supports/reasoning_effort",
                ],
            );
            if row["utility"] == true
                || row["model_picker_enabled"] == false
                || row["capabilities"]["supports"]["tool_calls"] == false
                || row["capabilities"]["supports"]["toolCalls"] == false
                || (!row["policy"].is_null() && row["policy"]["state"] != "enabled")
                || model.slug.ends_with("-fast")
            {
                continue;
            }
            // 路由发生在粘贴之后，不能只看目录里第一个 GPT 的图片能力。
            fusion_vision &= model.vision && row["capabilities"]["supports"]["vision"] == true;
            fusion.get_or_insert_with(|| {
                let mut entry = json!({"id":FUSION,"name":"HydraFusion · GPT",
                    "capabilities":{"supports":{"tool_calls":true,"streaming":true}}});
                for key in [
                    "vendor",
                    "provider",
                    "policy",
                    "object",
                    "model_picker_enabled",
                ] {
                    if let Some(value) = row.get(key) {
                        entry[key] = value.clone();
                    }
                }
                entry
            });
            if model.supports_fast {
                let mut fast = row.clone();
                fast["id"] = format!("{}-fast", model.slug).into();
                variants.push(fast);
            }
        }
        let has_fast = !variants.is_empty();
        for variant in variants {
            if !rows.iter().any(|row| row["id"] == variant["id"]) {
                rows.push(variant);
            }
        }
        if let Some(mut entry) = fusion
            && !rows
                .iter()
                .any(|r| r["id"] == FUSION || r["id"] == "hydra-gpt-fusion-fast")
        {
            let efforts: Vec<_> = ["high", "max"]
                .into_iter()
                .filter(|tier| {
                    result["auto"]["tiers"].as_array().is_some_and(|tiers| {
                        tiers.iter().any(|t| {
                            t["fusionTier"] == *tier
                                && t["status"]["enabled"] == true
                                && t["status"]["pickerVisible"] != false
                        })
                    })
                })
                .collect();
            if !efforts.is_empty() {
                entry["capabilities"]["supports"]["vision"] = fusion_vision.into();
                entry["supportedReasoningEfforts"] = json!(efforts);
                entry["defaultReasoningEffort"] = efforts[0].into();
                if session {
                    entry["capabilities"]["supports"]["reasoning_effort"] = json!(efforts);
                    entry["capabilities"]["type"] = "chat".into();
                    entry["capabilities"]["family"] = FUSION.into();
                }
                let rows = result[key]
                    .as_array_mut()
                    .context("Copilot 模型目录格式无效")?;
                rows.push(entry.clone());
                if has_fast {
                    entry["id"] = format!("{FUSION}-fast").into();
                    rows.push(entry);
                }
            }
        }
        Ok(())
    }

    pub fn native_ids(&self, result: &Value) -> HashSet<String> {
        result["list"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| native(row))
            .filter_map(|row| row["id"].as_str())
            .filter(|id| is_gpt(id) && self.0.iter().any(|m| m.slug == *id))
            .map(str::to_owned)
            .collect()
    }

    pub fn selection_policy(&self, result: &mut Value, known: &HashSet<String>) {
        if result["ready"] != true {
            return;
        }
        for row in result["models"].as_array_mut().into_iter().flatten() {
            if row["providerId"].is_null()
                && native(row)
                && let Some(id) = row["modelId"].as_str().filter(|id| known.contains(*id))
                && let Some(model) = self.0.iter().find(|m| m.slug == id)
            {
                intersect_efforts(row, model, &["/reasoningEfforts"]);
            }
        }
    }

    pub fn request(&self, method: &str, params: &mut Value) -> Result<bool> {
        let switch = method == "session.model.switchTo";
        let field = if switch { "modelId" } else { "model" };
        let Some(id) = params[field].as_str() else {
            return Ok(false);
        };
        if method == "session.create" && id == "fusion" {
            ensure!(
                params["github"].is_null() || params["github"].is_object(),
                "SDK github 配置无效"
            );
            let capi = &mut params["github"]["capi"];
            ensure!(capi.is_null() || capi.is_object(), "SDK CAPI 配置无效");
            if capi["autoTier"].is_null() && capi["fusionTier"].is_null() {
                capi["fusionTier"] = "high".into();
                return Ok(true);
            }
            return Ok(false);
        }
        // 只迁移旧版本保存的选择，不注册提供商，也不改动其他 BYOK 模型。
        let original = id;
        let id = id.strip_prefix("hydra-chatgpt/").unwrap_or(id);
        let legacy = id != original;
        if !is_gpt(id) {
            return Ok(false);
        }
        let model = self.find(id)?;
        if legacy {
            params[field] = model.slug.clone().into();
        }
        if method == "session.resume" && params["inference"]["contextTier"].is_null() {
            return Ok(legacy);
        }
        let (options, key) = if switch {
            (params, "modelCapabilities")
        } else {
            (&mut params["inference"], "capabilities")
        };
        ensure!(
            options.is_null() || options.is_object(),
            "SDK inference 格式无效"
        );
        let window = match &options["contextTier"] {
            Value::Null => "auto",
            tier if tier == "default" => "auto",
            tier if tier == "long_context" => "max",
            _ => anyhow::bail!("不支持此 Copilot 上下文档位"),
        };
        let profile = model.profile(window, "auto")?;
        ensure!(
            options[key].is_null() || options[key].is_object(),
            "模型能力格式无效"
        );
        apply_limits(&mut options[key]["limits"], &profile)?;
        Ok(true)
    }
}

fn apply_limits(limits: &mut Value, profile: &Profile) -> Result<()> {
    ensure!(
        limits.is_null() || limits.is_object(),
        "模型窗口限制格式无效"
    );
    for (key, budget) in [
        ("max_context_window_tokens", profile.selected.context),
        ("max_prompt_tokens", profile.prompt()),
        ("max_output_tokens", profile.output),
    ] {
        // 宿主显式传来的更低上限仍然有效。
        let value = &limits[key];
        if value.is_null() || value.as_u64().is_some_and(|n| n > u64::from(budget)) {
            limits[key] = budget.into();
        }
    }
    Ok(())
}
