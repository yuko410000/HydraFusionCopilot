//! VS Code 拥有会话。按 Runtime 的请求和事件关联每一轮，不发起接续或改档。
use super::{Progress, model_id, plan};
use crate::{catalog::Model, router::upstream_error, wire};
use anyhow::{Context, Result, ensure};
use copilot_sdk::{
    Client, CopilotHttpRequest, CopilotHttpResponse, CopilotRequestContext, CopilotRequestError,
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::Weak,
    time::Duration,
};
use tokio::sync::watch;

#[derive(Default)]
pub(crate) struct NativeFusion {
    pub sdk: Weak<Client>,
    turns: Mutex<HashMap<String, watch::Sender<Turn>>>,
}

pub(crate) enum FusionNotice {
    Error(String),
    Warning(String),
}

#[derive(Default)]
struct Turn {
    allowed: HashSet<String>,
    steps: Vec<(String, String)>,
    progress: Progress,
    reported_error: bool,
}

fn candidates(list: &Value, tier: &str, models: &[Model]) -> Result<HashSet<String>> {
    ensure!(
        list["auto"]["tiers"].as_array().is_some_and(|tiers| {
            tiers.iter().any(|t| {
                t["fusionTier"] == tier
                    && t["status"]["enabled"] == true
                    && t["status"]["pickerVisible"] != false
            })
        }),
        "当前 Copilot 会话未开放 Fusion {tier}，未请求路由"
    );
    let allowed: HashSet<_> = list["list"]
        .as_array()
        .context("未取得 Copilot 会话模型目录")?
        .iter()
        .filter(|m| {
            m["utility"] != true
                && m["customModel"].is_null()
                && m["custom_model"].is_null()
                && matches!(
                    m["provider"]["type"].as_str(),
                    None | Some("copilot" | "capi")
                )
                && (m["policy"].is_null() || m["policy"]["state"] == "enabled")
                && m["capabilities"]["supports"]["tool_calls"] != false
        })
        .filter_map(|m| model_id(&m["id"]))
        .filter(|id| id.starts_with("gpt-") && models.iter().any(|m| m.tools && m.slug == *id))
        .map(str::to_owned)
        .collect();
    ensure!(
        !allowed.is_empty(),
        "Copilot 和 ChatGPT 订阅没有共同可用的 GPT"
    );
    Ok(allowed)
}

impl Turn {
    fn check(&self, data: &Value) -> Result<()> {
        if let Some(id) = plan::outside(data, |id| self.allowed.contains(id))? {
            anyhow::bail!("Fusion 方案包含订阅范围外的 {id}，已停止，未向其他提供商提交推理")
        }
        Ok(())
    }

    fn accept(&mut self, plan: &Value, allowed: HashSet<String>) -> Result<()> {
        self.allowed = allowed;
        self.check(plan)?;
        // 只保留分工，不保留路由令牌、提示词或原始响应。
        let steps = plan["steps"].as_array().context("Fusion 方案缺少步骤")?;
        ensure!(!steps.is_empty(), "Fusion 方案步骤为空");
        for step in steps {
            let role = match step["role"].as_str() {
                Some("generation") => "single",
                Some("draft") if plan["fusion_pattern"] == "cascade" => "primary",
                Some("escalation" | "judge") => "judge",
                Some(role @ ("draft" | "repair" | "critic" | "revision")) => role,
                _ => anyhow::bail!("不支持的 Fusion 步骤"),
            };
            let id = model_id(&step["model_id"]).context("Fusion 步骤缺少模型")?;
            self.steps.push((role.into(), id.into()));
        }
        self.progress.routed = true;
        Ok(())
    }

    fn observe(&mut self, kind: &str, data: &Value) -> Result<()> {
        if kind == "session.fusion_resolved" {
            self.check(data)?;
        }
        self.progress.observe(kind, data)?;
        if kind == "session.fusion_resolved" {
            let roles = &self.progress.roles;
            ensure!(
                self.steps
                    .iter()
                    .all(|(role, id)| roles.get(role).is_some_and(|m| m.contains(id)))
                    && roles.iter().all(|(role, ids)| {
                        role == "revision"
                            || ids
                                .iter()
                                .all(|id| self.steps.iter().any(|(r, m)| r == role && m == id))
                    }),
                "Runtime 分工与 GitHub 原始 Fusion 方案不一致"
            );
        }
        Ok(())
    }

    fn claim(
        &mut self,
        model: &str,
        invocation: &str,
        input: [u8; 32],
        compaction: bool,
        raw: &Value,
    ) -> Result<Option<String>> {
        if let Some(e) = &self.progress.stopped {
            anyhow::bail!("{e}")
        }
        ensure!(
            self.allowed.contains(model),
            "Fusion 请求了未授权的 {model}"
        );
        if compaction {
            ensure!(self.progress.id.is_some(), "未确认 Fusion 压缩请求");
            super::check_compaction_tools(raw)?;
            return Ok(Some("compaction".into()));
        }
        self.progress.claim(model, invocation, input)
    }
}

impl NativeFusion {
    fn turn(&self, session: &str) -> watch::Sender<Turn> {
        self.turns
            .lock()
            .entry(session.into())
            .or_insert_with(|| watch::channel(Turn::default()).0)
            .clone()
    }

    pub async fn route(
        &self,
        ctx: &CopilotRequestContext,
        request: CopilotHttpRequest,
        models: &[Model],
        expected_tier: Option<&str>,
        forward: impl AsyncFnOnce(
            CopilotHttpRequest,
        ) -> Result<CopilotHttpResponse, CopilotRequestError>,
    ) -> Result<CopilotHttpResponse> {
        let session = ctx
            .session_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .context("Fusion 路由缺少会话")?;
        let turn = self.turn(session);
        let first = turn.send_if_modified(|t| {
            if t.progress.requested || t.progress.stopped.is_some() {
                return false;
            }
            t.progress.requested = true;
            true
        });
        ensure!(first, "本轮已请求 Fusion，已阻止重复路由");
        ensure!(
            ctx.agent_invocation_id.is_none()
                && ctx.parent_agent_id.is_none()
                && !request.headers.contains_key("content-encoding")
                && url::Url::parse(&request.url)?.query().is_none(),
            "Fusion 路由格式不受支持"
        );
        let body: Value = serde_json::from_slice(&request.body).context("Fusion 路由请求无效")?;
        ensure!(
            body["plan_version"] == "2" && body["prompt"].is_string(),
            "Fusion 路由版本或问题无效"
        );
        let tier = match body["fusion_mode"].as_str() {
            Some("hydrafusion") => "high",
            Some("hydrafusion-max") => "max",
            _ => anyhow::bail!("不支持此 Fusion 档位"),
        };
        ensure!(
            expected_tier.is_none_or(|expected| expected == tier),
            "HydraFusion 编排档位与所选档位不一致，未发送路由"
        );
        // SDK 自己的 RPC 回执不经过 VS Code 的目录裁剪，也不会设置 allowedModels。
        let sdk = self.sdk.upgrade().context("Fusion 会话连接已断开")?;
        let list = tokio::time::timeout(
            Duration::from_secs(15),
            sdk.call("session.model.list", Some(json!({"sessionId":session}))),
        )
        .await
        .map_err(|_| upstream_error(504, "读取 Fusion 会话目录超时"))??;
        let allowed = candidates(&list, tier, models)?;
        ensure!(!ctx.cancel.is_cancelled(), "Fusion 已取消");
        let mut response = forward(request)
            .await
            .map_err(|_| upstream_error(502, "无法连接 GitHub Fusion 路由"))?;
        if response.status != 200 {
            turn.send_modify(|t| {
                t.progress.stopped = Some(format!(
                    "GitHub Fusion 路由失败（HTTP {}）",
                    response.status
                ))
            });
            return Ok(response);
        }
        let raw = plan::read(&mut response).await?;
        let mut accepted = Ok(());
        turn.send_modify(|t| accepted = t.accept(&raw, allowed));
        accepted?;
        Ok(response)
    }

    pub fn clear(&self, session: &str) {
        self.turns.lock().remove(session);
    }

    pub fn observe(&self, session: &str, kind: &str, data: &Value) -> Option<FusionNotice> {
        match kind {
            "session.idle" => {
                let turn = self.turns.lock().remove(session)?;
                let t = turn.borrow();
                if data["aborted"] != true && !t.reported_error {
                    if let Some(e) = &t.progress.stopped {
                        return Some(FusionNotice::Error(e.clone()));
                    }
                    let Some(model) = &t.progress.final_model else {
                        return Some(FusionNotice::Error(
                            "未确认原生 Fusion 完成交付，不能将中间结果当作最终回答".into(),
                        ));
                    };
                    if let Some(h) = &t.progress.repair_handoff {
                        return Some(FusionNotice::Warning(format!(
                            "Hydra · Fusion {}阶段失败，Runtime 已交由 {model} 修复并返回结果。",
                            super::phase_title(&h.failed)
                        )));
                    }
                }
            }
            "session.error" | "abort" => {
                self.turns
                    .lock()
                    .get(session)?
                    .send_modify(|t| t.reported_error = true);
            }
            "session.fusion_route_started" => {
                // 开始通知先于 HTTP 回调，不算第二次路由。
                self.turn(session);
            }
            "session.fusion_resolved"
            | "session.fusion_route_failed"
            | "session.fusion_completed"
            | "assistant.fusion_phase_started"
            | "assistant.fusion_phase_completed"
            | "assistant.fusion_phase_failed" => {
                self.turn(session).send_modify(|t| {
                    if t.progress.stopped.is_none()
                        && let Err(e) = t.observe(kind, data)
                    {
                        t.progress.stopped = Some(e.to_string());
                    }
                });
            }
            _ => (),
        }
        None
    }

    pub fn stop(&self, ctx: &CopilotRequestContext, error: &str) {
        if let Some(id) = &ctx.session_id
            && let Some(turn) = self.turns.lock().get(id)
        {
            turn.send_modify(|t| {
                t.progress.stopped.get_or_insert_with(|| error.to_owned());
            });
        }
    }

    pub fn active(&self, ctx: &CopilotRequestContext) -> bool {
        let turns = self.turns.lock();
        match ctx.session_id.as_deref() {
            Some(session) => turns.contains_key(session),
            None => !turns.is_empty(),
        }
    }

    pub async fn claim(&self, ctx: &CopilotRequestContext, raw: &Value) -> Result<Option<String>> {
        let Some(session) = ctx.session_id.as_deref() else {
            ensure!(!self.active(ctx), "无法确认 Fusion 推理所属会话");
            return Ok(None);
        };
        let Some(turn) = self.turns.lock().get(session).cloned() else {
            return Ok(None);
        };
        let model = model_id(&raw["model"]).context("Fusion 请求缺少模型")?;
        let logical = ctx
            .agent_invocation_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .context("Fusion 缺少逻辑调用标识")?;
        ensure!(
            ctx.parent_agent_id.is_none(),
            "Fusion 无法确认子代理所属阶段"
        );
        let input = wire::hash(&raw["input"]);
        let compaction = ctx.interaction_type.as_deref() == Some("conversation-compaction");
        let mut updates = turn.subscribe();
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let mut claim = Ok(None);
                turn.send_if_modified(|t| {
                    claim = t.claim(model, logical, input, compaction, raw);
                    false
                });
                if let Some(role) = claim? {
                    return Ok(Some(role));
                }
                updates.changed().await?;
            }
        })
        .await
        .context("未收到匹配的 Fusion 阶段，未提交推理")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_accepts_tool_results_but_not_replayed_input() -> Result<()> {
        for (pattern, draft, review) in [
            ("cascade", "primary", "judge"),
            ("critique", "draft", "critic"),
        ] {
            let mut turn = Turn::default();
            turn.accept(
                &json!({"fusion_pattern":pattern,"steps":[
                    {"role":"draft","model_id":"gpt-solver"},
                    {"role":review,"model_id":"gpt-review"}
                ]}),
                HashSet::from(["gpt-solver".into(), "gpt-review".into()]),
            )?;
            turn.observe("session.fusion_resolved", &json!({
                "fusionId":"f","routeSource":"capi_plan","pattern":pattern,
                "primaryModel":"gpt-solver","judgeModel":"gpt-review","secondaryModel":"gpt-review"
            }))?;
            let stage = json!({"fusionId":"f","phaseId":"a","phaseKind":draft,
                "model":"gpt-solver","status":"succeeded"});
            turn.observe("assistant.fusion_phase_started", &stage)?;
            let mut input = json!([{"role":"user","content":"check"}]);
            turn.progress
                .claim("gpt-solver", "solve", wire::hash(&input))?;
            turn.observe("assistant.fusion_phase_completed", &stage)?;
            let stage = json!({"fusionId":"f","phaseId":"b","phaseKind":review,
                "model":"gpt-review","status":"succeeded","verdict":"accept"});
            turn.observe("assistant.fusion_phase_started", &stage)?;
            for round in 0..4 {
                let hash = wire::hash(&input);
                assert_eq!(
                    turn.progress
                        .claim("gpt-review", "review", hash)?
                        .as_deref(),
                    Some(review)
                );
                for invocation in ["review", "another-id"] {
                    assert!(turn.progress.claim("gpt-review", invocation, hash).is_err());
                }
                input.as_array_mut().unwrap().push(json!({
                    "type":"function_call_output","call_id":format!("read-{round}"),"output":"result"
                }));
            }
            turn.observe("assistant.fusion_phase_completed", &stage)?;
            assert_eq!(turn.progress.seen.len(), 5);
            assert!(turn.progress.done(review, "gpt-review"));
        }
        Ok(())
    }

    #[test]
    fn failed_phase_only_allows_the_planned_repair_and_its_receipt() -> Result<()> {
        let mut progress = Progress {
            routed: true,
            ..Default::default()
        };
        progress.observe(
            "session.fusion_resolved",
            &json!({
                "fusionId":"f","routeSource":"capi_plan","pattern":"cascade",
                "primaryModel":"gpt-a","judgeModel":"gpt-b","repairModel":"gpt-a"
            }),
        )?;
        let failure = json!({"fusionId":"f","phaseId":"p","phaseKind":"primary","model":"gpt-a",
            "status":"failed","reason":"model_call","usage":{"requestCount":0},"degradedToPhaseId":"r"});
        progress.observe("assistant.fusion_phase_started", &failure)?;
        progress.claim("gpt-a", "draft", wire::hash(&json!("task")))?;
        progress.observe("assistant.fusion_phase_failed", &failure)?;
        assert!(
            progress
                .claim("gpt-a", "draft", wire::hash(&json!("task")))?
                .is_none()
        );
        let mut repair = json!({"fusionId":"f","phaseId":"other","phaseKind":"repair",
            "model":"gpt-a","status":"succeeded"});
        assert!(
            progress
                .observe("assistant.fusion_phase_started", &repair)
                .is_err()
        );
        repair["phaseId"] = "r".into();
        progress.observe("assistant.fusion_phase_started", &repair)?;
        progress.claim("gpt-a", "repair", wire::hash(&json!("fix")))?;
        progress.observe("assistant.fusion_phase_completed", &repair)?;
        let done = json!({"fusionId":"f","pattern":"cascade","requestCount":1,"outcome":"degraded",
            "degradedReason":"primary_call_failed","finalSourceModel":"gpt-a","finalSourcePhaseId":"r"});
        for (key, value) in [
            ("degradedReason", json!("ordinary_fallback")),
            ("finalSourcePhaseId", json!("p")),
            ("requestCount", json!(2)),
            ("finalSourceModel", json!("gpt-b")),
        ] {
            let mut altered = done.clone();
            altered[key] = value;
            assert!(
                progress
                    .observe("session.fusion_completed", &altered)
                    .is_err()
            );
            assert!(progress.final_model.is_none());
        }
        progress.observe("session.fusion_completed", &done)?;
        assert_eq!(progress.final_model.as_deref(), Some("gpt-a"));
        Ok(())
    }

    #[test]
    fn compaction_requires_a_resolved_plan_and_disabled_tools() -> Result<()> {
        let mut turn = Turn::default();
        turn.accept(
            &json!({"steps":[{"role":"generation","model_id":"gpt-test"}]}),
            HashSet::from(["gpt-test".into()]),
        )?;
        let mut raw = json!({"tools":[{"type":"function","name":"view"}],"tool_choice":"none"});
        let input = wire::hash(&raw["input"]);
        assert!(
            turn.claim("gpt-test", "summary", input, true, &raw)
                .is_err()
        );
        turn.observe("session.fusion_resolved", &json!({
            "fusionId":"f","routeSource":"capi_plan","pattern":"single","primaryModel":"gpt-test"
        }))?;
        assert!(
            turn.claim("gpt-other", "summary", input, true, &raw)
                .is_err()
        );
        assert_eq!(
            turn.claim("gpt-test", "summary", input, true, &raw)?
                .as_deref(),
            Some("compaction")
        );
        for choice in [
            Value::Null,
            json!("auto"),
            json!("required"),
            json!({"type":"function","name":"view"}),
        ] {
            raw["tool_choice"] = choice;
            assert!(
                turn.claim("gpt-test", "summary", input, true, &raw)
                    .is_err()
            );
        }
        assert!(turn.progress.seen.is_empty());
        Ok(())
    }

    #[test]
    fn candidates_respect_enabled_tiers_and_native_policy() -> Result<()> {
        let models = crate::support::models()?;
        let mut list = json!({
            "auto":{"tiers":[{"fusionTier":"high","status":{"enabled":true}}]},
            "list":[{"id":"gpt-test"},{"id":"gpt-6.3-astra","policy":{"state":"disabled"}},
                    {"id":"gpt-not-subscribed"},{"id":"claude-test"}]
        });
        assert_eq!(
            candidates(&list, "high", &models)?,
            HashSet::from(["gpt-test".into()])
        );
        assert!(candidates(&list, "max", &models).is_err());
        list["list"][0]["provider"] = json!({"type":"byok"});
        assert!(candidates(&list, "high", &models).is_err());
        list["list"][0]["provider"] = Value::Null;
        list["auto"]["tiers"][0]["status"]["pickerVisible"] = false.into();
        assert!(candidates(&list, "high", &models).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn stops_unverified_plans_until_the_owning_session_is_idle() {
        let fusion = NativeFusion::default();
        let raw = json!({"steps":[{"role":"generation","model_id":"gpt-test"}]});
        let (_, mut ctx) = copilot_sdk::test_support::http_handler_inputs(
            "test",
            "POST",
            "https://api.githubcopilot.com/responses",
            http::HeaderMap::new(),
            b"{}",
        );
        ctx.session_id = Some("s".into());
        ctx.agent_invocation_id = Some("call".into());
        let request = json!({"model":"gpt-test","input":"example"});
        for (field, value) in [
            ("fallbackModel", json!("gpt-other")),
            ("followUpModel", json!("gpt-other")),
            (
                "escalation",
                json!({"target":{"steps":[{"modelId":"claude-test"}]}}),
            ),
            ("primaryModel", json!("gpt-another-allowed")),
            ("routeSource", json!("fallback")),
        ] {
            let mut event = json!({"fusionId":"f","routeSource":"capi_plan","pattern":"single","primaryModel":"gpt-test"});
            event[field] = value;
            fusion.turn("s").send_modify(|t| {
                t.accept(
                    &raw,
                    HashSet::from(["gpt-test".into(), "gpt-another-allowed".into()]),
                )
                .unwrap()
            });
            fusion.observe("s", "session.fusion_resolved", &event);
            assert!(fusion.claim(&ctx, &request).await.is_err());
            assert!(
                fusion
                    .observe("other", "session.idle", &Value::Null)
                    .is_none()
            );
            assert!(fusion.observe("s", "session.idle", &Value::Null).is_some());
            assert!(fusion.claim(&ctx, &request).await.unwrap().is_none());
        }
        fusion.observe(
            "s",
            "session.fusion_route_failed",
            &json!({"fallbackModel":"gpt-test"}),
        );
        assert!(fusion.claim(&ctx, &request).await.is_err());
        fusion.observe("s", "session.error", &Value::Null);
        assert!(fusion.observe("s", "session.idle", &Value::Null).is_none());
    }
}
