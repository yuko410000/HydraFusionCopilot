//! VS Code 拥有会话。按 Runtime 的请求和事件关联每一轮，不发起接续或改档。
use super::{Progress, model_id, plan};
use crate::{catalog::Model, router::upstream_error, wire};
use anyhow::{Context, Result, ensure};
use copilot_sdk::{Client, CopilotHttpRequest, CopilotHttpResponse, CopilotRequestContext};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Weak,
        atomic::{AtomicUsize, Ordering},
    },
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

#[derive(Debug, thiserror::Error)]
#[error("Fusion 方案包含订阅范围外的 {0}，已拒绝该方案，仅允许 Runtime 指定的订阅内 GPT 继续")]
struct OutsidePlan(String);

#[derive(Default)]
struct Turn {
    attempt: Option<String>,
    tier: Option<&'static str>,
    rejected_model: Option<String>,
    allowed: HashSet<String>,
    steps: Vec<(String, String)>,
    progress: Progress,
    reported_error: bool,
    cancelled: bool,
    root_agent: Option<String>,
    children: HashMap<String, Child>,
}

struct Child {
    task: String,
    parent: String,
    model: String,
    usage: Arc<AtomicUsize>,
    seen: HashSet<(String, [u8; 32])>,
}

pub(crate) struct Claim {
    pub role: String,
    pub tier: &'static str,
    pub fallback: bool,
    child_usage: Option<Arc<AtomicUsize>>,
}

impl Claim {
    pub fn complete(self) {
        // Runtime 只把收到完整响应的子调用计入本轮总用量。断流仍占本地预算和去重键。
        if let Some(count) = self.child_usage {
            count.fetch_add(1, Ordering::Relaxed);
        }
    }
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
                && m["capabilities"]["supports"]["toolCalls"] != false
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
    fn begin(&mut self, data: &Value) {
        let Some(attempt) = data["attemptId"].as_str().filter(|id| !id.is_empty()) else {
            return;
        };
        // 引导或保留队列的中断之后，下一轮可能先于 session.idle 路由。
        if self.ended() && self.attempt.as_deref().is_some_and(|id| id != attempt) {
            *self = Self::default();
        }
        if self.attempt.is_none() && !self.progress.requested {
            self.attempt = Some(attempt.to_owned());
        }
    }

    fn ended(&self) -> bool {
        self.cancelled || (self.progress.final_model.is_some() && self.progress.stopped.is_none())
    }

    fn check(&self, data: &Value) -> Result<()> {
        if let Some(id) = plan::outside(data, |id, standby| {
            self.allowed.contains(id)
                || (standby
                    && id
                        .strip_prefix("claude-")
                        .is_some_and(|suffix| !suffix.is_empty()))
        })? {
            return Err(OutsidePlan(id).into());
        }
        Ok(())
    }

    fn accept(&mut self, plan: &Value, allowed: HashSet<String>) -> Result<()> {
        self.allowed = allowed;
        // 只保留分工，不保留路由令牌、提示词或原始响应。
        let steps = plan["steps"].as_array().context("Fusion 方案缺少步骤")?;
        ensure!(!steps.is_empty(), "Fusion 方案步骤为空");
        let mut assignments = Vec::new();
        for step in steps {
            let role = match step["role"].as_str() {
                Some("generation") => "single",
                Some("draft") if plan["fusion_pattern"] == "cascade" => "primary",
                Some("escalation" | "judge") => "judge",
                Some(role @ ("draft" | "repair" | "critic" | "revision")) => role,
                _ => anyhow::bail!("不支持的 Fusion 步骤"),
            };
            let id = model_id(&step["model_id"]).context("Fusion 步骤缺少模型")?;
            assignments.push((role.into(), id.into()));
        }
        self.check(plan)?;
        self.steps = assignments;
        self.progress.routed = true;
        Ok(())
    }

    fn start_fallback(&mut self, data: &Value) -> Result<()> {
        let id = data["fusionId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("缺少回退轮次标识")?;
        let model = model_id(&data["fallbackModel"]).context("缺少回退模型")?;
        let p = &mut self.progress;
        ensure!(
            p.requested
                && !p.routed
                && p.id.is_none()
                && p.seen.is_empty()
                && !self.reported_error
                && data["reason"] == "transport"
                && self.attempt.as_deref() == data["attemptId"].as_str()
                && data["attemptId"] == format!("{id}:route"),
            "未确认本轮 Fusion 方案拒绝后的回退"
        );
        ensure!(
            self.allowed.contains(model),
            "Fusion 回退模型 {model} 不在订阅范围内，请手动选择可用的 GPT"
        );
        self.allowed.retain(|m| m == model);
        p.id = Some(id.into());
        p.primary = model.into();
        p.add("primary", &data["fallbackModel"])
    }

    fn observe_fallback(&mut self, kind: &str, data: &Value) -> Result<()> {
        if kind == "session.fusion_route_failed" {
            return self.start_fallback(data);
        }
        let p = &mut self.progress;
        ensure!(
            p.id.is_some()
                && p.id.as_deref() == data["fusionId"].as_str()
                && data["phaseKind"] == "primary"
                && data["role"] == "solver"
                && data["conversationScope"] == "root"
                && data["model"] == p.primary,
            "Fusion 回退阶段与本轮指定模型不符"
        );
        if kind == "assistant.fusion_phase_started" {
            ensure!(p.active.is_empty(), "重复的 Fusion 回退阶段");
        }
        p.observe(kind, data)?;
        // Runtime 路由失败后的单模型只有阶段回执，不发送 session.fusion_completed。
        if kind == "assistant.fusion_phase_completed" {
            ensure!(
                p.done("primary", &p.primary)
                    && p.active.is_empty()
                    && data["usage"]["requestCount"].as_u64() == Some(p.request_count() as u64),
                "Fusion 回退阶段用量不符"
            );
            p.final_model = Some(p.primary.clone());
        }
        Ok(())
    }

    fn observe(&mut self, kind: &str, data: &Value) -> Result<()> {
        // Single 返回轮次取消；Cascade 中断只结束正在执行的阶段，不发轮次完成。
        let cancelled = match kind {
            "session.fusion_completed" => data["outcome"] == "cancelled",
            "assistant.fusion_phase_failed" => {
                self.reported_error
                    && data["status"] == "cancelled"
                    && data["reason"] == "cancelled"
                    && data["degradedToPhaseId"].is_null()
                    && data["phaseId"]
                        .as_str()
                        .and_then(|id| self.progress.active.get(id))
                        .is_some_and(|(role, model)| {
                            data["phaseKind"] == *role && data["model"] == *model
                        })
            }
            _ => false,
        };
        if cancelled
            && self.progress.id.is_some()
            && self.progress.id.as_deref() == data["fusionId"].as_str()
            && self.progress.final_model.is_none()
        {
            self.cancelled = true;
            self.progress.stopped = Some("Fusion 已取消".into());
            return Ok(());
        }
        if self.rejected_model.is_some() {
            return self.observe_fallback(kind, data);
        }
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

    fn warning(&self) -> Option<FusionNotice> {
        let model = self.progress.final_model.as_ref()?;
        if let Some(rejected) = &self.rejected_model {
            return Some(FusionNotice::Warning(format!(
                "Hydra · Fusion 方案包含订阅范围外的 {rejected}，本轮由 {model} 单模型回答，未执行 Fusion 审查。"
            )));
        }
        self.progress.repair_handoff.as_ref().map(|h| {
            FusionNotice::Warning(format!(
                "Hydra · Fusion {}阶段失败，Runtime 已交由 {model} 修复并返回结果。",
                super::phase_title(&h.failed)
            ))
        })
    }

    fn child_event(&mut self, agent: &str, kind: &str, data: &Value) {
        match kind {
            "subagent.started"
                if self.progress.stopped.is_none()
                    && self.progress.id.is_some()
                    && self.progress.final_model.is_none() =>
            {
                let Some(parent) = data["parentId"].as_str().or(self.root_agent.as_deref()) else {
                    return;
                };
                let Some(model) = model_id(&data["model"]) else {
                    return;
                };
                let Some(task) = data["toolCallId"].as_str().filter(|s| !s.is_empty()) else {
                    return;
                };
                if agent == parent || Some(agent) == self.root_agent.as_deref() {
                    return;
                }
                let usage = if let Some(child) = self.children.get(parent) {
                    child.usage.clone()
                } else if Some(parent) == self.root_agent.as_deref()
                    && self.progress.active.len() == 1
                    && let Some(phase) = self.progress.active.keys().next()
                    && self.progress.admitted.contains_key(phase)
                {
                    self.progress
                        .completed_children
                        .entry(phase.clone())
                        .or_default()
                        .clone()
                } else {
                    return;
                };
                self.children.entry(agent.into()).or_insert_with(|| Child {
                    task: task.to_owned(),
                    parent: parent.to_owned(),
                    model: model.to_owned(),
                    usage,
                    seen: HashSet::new(),
                });
            }
            "subagent.completed" | "subagent.failed"
                if self
                    .children
                    .get(agent)
                    .is_some_and(|c| data["toolCallId"] == c.task) =>
            {
                self.children.remove(agent);
            }
            _ => (),
        }
    }

    fn claim_child(
        &mut self,
        ctx: &CopilotRequestContext,
        model: &str,
        logical: &str,
        input: [u8; 32],
    ) -> Result<Claim> {
        let agent = ctx.agent_id.as_deref().context("Fusion 子代理缺少标识")?;
        let parent = ctx
            .parent_agent_id
            .as_deref()
            .context("Fusion 子代理缺少父标识")?;
        let active_parent =
            Some(parent) == self.root_agent.as_deref() || self.children.contains_key(parent);
        let child = self
            .children
            .get_mut(agent)
            .context("Fusion 未确认此子代理已启动")?;
        ensure!(
            self.progress.stopped.is_none()
                && self.progress.final_model.is_none()
                && active_parent
                && child.parent == parent
                && ctx.interaction_type.as_deref() == Some("conversation-subagent")
                && child.model == model
                && self.allowed.contains(model),
            "Fusion 子代理身份或模型 {model} 未获确认"
        );
        ensure!(
            child.seen.insert((logical.to_owned(), input)),
            "已拦截重复的 Fusion 子代理推理"
        );
        Ok(Claim {
            role: "subagent".into(),
            tier: self.tier.context("未确认 Fusion 子代理所属档位")?,
            fallback: false,
            child_usage: Some(child.usage.clone()),
        })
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
        forward: impl AsyncFnOnce(CopilotHttpRequest) -> Result<CopilotHttpResponse>,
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
        let mut response = forward(request).await?;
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
        turn.send_modify(|t| {
            // 按实际路由记录档位，不从可能已排队切换的界面选项推断。
            t.tier = Some(tier);
            accepted = t.accept(&raw, allowed);
        });
        accepted?;
        Ok(response)
    }

    pub fn clear(&self, session: &str) {
        self.turns.lock().remove(session);
    }

    pub fn clear_ended(&self, session: &str) {
        let mut turns = self.turns.lock();
        if turns.get(session).is_some_and(|turn| turn.borrow().ended()) {
            turns.remove(session);
        }
    }

    pub fn event(&self, session: &str, event: &Value) -> Option<FusionNotice> {
        let kind = event["type"].as_str()?;
        let data = &event["data"];
        if let Some(agent) = event["agentId"].as_str().filter(|s| !s.is_empty()) {
            if matches!(
                kind,
                "subagent.started" | "subagent.completed" | "subagent.failed"
            ) && let Some(turn) = self.turns.lock().get(session)
            {
                turn.send_modify(|t| t.child_event(agent, kind, data));
            }
            return None;
        }
        self.observe(session, kind, data)
    }

    fn observe(&self, session: &str, kind: &str, data: &Value) -> Option<FusionNotice> {
        match kind {
            "session.idle" => {
                let turn = self.turns.lock().remove(session)?;
                let t = turn.borrow();
                if data["aborted"] != true && !t.reported_error {
                    if let Some(e) = &t.progress.stopped {
                        return Some(FusionNotice::Error(e.clone()));
                    }
                    if t.progress.final_model.is_none() {
                        return Some(FusionNotice::Error(
                            "未确认原生 Fusion 完成交付，不能将中间结果当作最终回答".into(),
                        ));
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
                self.turn(session).send_modify(|t| t.begin(data));
            }
            "session.fusion_resolved"
            | "session.fusion_route_failed"
            | "session.fusion_completed"
            | "assistant.fusion_phase_started"
            | "assistant.fusion_phase_completed"
            | "assistant.fusion_phase_failed" => {
                let mut notice = None;
                self.turn(session).send_modify(|t| {
                    if t.progress.stopped.is_some() {
                        return;
                    }
                    let finished = t.progress.final_model.is_some();
                    if let Err(e) = t.observe(kind, data) {
                        t.progress.stopped = Some(e.to_string());
                    } else if !finished && !t.reported_error {
                        notice = t.warning();
                    }
                });
                return notice;
            }
            _ => (),
        }
        None
    }

    pub fn route_error(&self, ctx: &CopilotRequestContext, error: &anyhow::Error) {
        if let Some(id) = &ctx.session_id
            && let Some(turn) = self.turns.lock().get(id)
        {
            turn.send_modify(|t| {
                if let Some(OutsidePlan(model)) = error.downcast_ref() {
                    t.rejected_model = Some(model.clone());
                } else {
                    t.progress.stopped.get_or_insert_with(|| error.to_string());
                }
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

    pub async fn claim(&self, ctx: &CopilotRequestContext, raw: &Value) -> Result<Option<Claim>> {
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
        let input = wire::hash(&raw["input"]);
        if ctx.parent_agent_id.is_some()
            || ctx.interaction_type.as_deref() == Some("conversation-subagent")
        {
            let mut claim = None;
            turn.send_modify(|t| claim = Some(t.claim_child(ctx, model, logical, input)));
            return claim.transpose();
        }
        let compaction = ctx.interaction_type.as_deref() == Some("conversation-compaction");
        let mut updates = turn.subscribe();
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let mut claim = Ok(None);
                turn.send_if_modified(|t| {
                    claim = t
                        .claim(model, logical, input, compaction, raw)
                        .map(|role| role.map(|r| (r, t.tier, t.rejected_model.is_some())));
                    if let Ok(Some((role, ..))) = &claim
                        && !matches!(role.as_str(), "compaction" | "judge" | "critic")
                        && let Some(agent) = ctx.agent_id.as_deref().filter(|id| !id.is_empty())
                    {
                        t.root_agent = Some(agent.to_owned());
                    }
                    false
                });
                if let Some((role, tier, fallback)) = claim? {
                    return Ok(Some(Claim {
                        role,
                        tier: tier.context("未确认 Fusion 推理档位")?,
                        fallback,
                        child_usage: None,
                    }));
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
    fn only_matching_cancellation_and_a_new_attempt_unlock_routing() {
        let fusion = NativeFusion::default();
        let turn = fusion.turn("test");
        let first = json!({"attemptId":"first"});
        let next = json!({"attemptId":"next"});
        turn.send_modify(|t| {
            t.begin(&first);
            t.progress.id = Some("active".into());
            t.progress.requested = true;
        });
        fusion.clear_ended("test");
        assert!(fusion.turns.lock().contains_key("test"));
        for (id, attempt) in [("other", &next), ("active", &first)] {
            fusion.observe(
                "test",
                "session.fusion_completed",
                &json!({"fusionId":id,"outcome":"cancelled"}),
            );
            fusion.observe("test", "session.fusion_route_started", attempt);
            assert!(turn.borrow().progress.requested);
        }
        fusion.observe("test", "session.fusion_route_started", &next);
        assert!(!turn.borrow().progress.requested);
    }

    #[test]
    fn steering_only_rotates_a_completed_turn_for_a_new_attempt() -> Result<()> {
        let mut turn = Turn::default();
        let first = json!({"attemptId":"one:route"});
        let next = json!({"attemptId":"two:route"});
        turn.begin(&first);
        turn.progress.requested = true;
        turn.accept(
            &json!({"steps":[{"role":"generation","model_id":"gpt-test"}]}),
            HashSet::from(["gpt-test".into()]),
        )?;
        turn.observe("session.fusion_resolved", &json!({
            "fusionId":"one","routeSource":"capi_plan","pattern":"single","primaryModel":"gpt-test"
        }))?;
        let input = wire::hash(&json!("task"));
        turn.progress.claim("gpt-test", "call", input)?;
        turn.begin(&next);
        assert!(turn.progress.claim("gpt-test", "call", input).is_err());
        turn.observe("session.fusion_completed", &json!({
            "fusionId":"one","outcome":"completed","requestCount":1,"finalSourceModel":"gpt-test"
        }))?;
        turn.begin(&first);
        assert!(turn.progress.requested);
        turn.begin(&next);
        assert!(!turn.progress.requested);
        assert!(
            turn.claim("gpt-test", "call", input, false, &Value::Null)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn fallback_requires_matching_attempt_model_phase_and_usage() -> Result<()> {
        let mut turn = Turn::default();
        let failed = json!({"attemptId":"f:route","fusionId":"f","reason":"transport","fallbackModel":"gpt-test"});
        turn.begin(&failed);
        turn.progress.requested = true;
        turn.allowed = HashSet::from(["gpt-test".into(), "gpt-other".into()]);
        assert!(
            turn.observe("session.fusion_route_failed", &failed)
                .is_err()
        );
        turn.rejected_model = Some("claude-test".into());
        for (key, value) in [
            ("attemptId", "old:route"),
            ("fusionId", "old"),
            ("fallbackModel", "claude-test"),
            ("fallbackModel", "gpt-unavailable"),
        ] {
            let mut wrong = failed.clone();
            wrong[key] = value.into();
            assert!(turn.observe("session.fusion_route_failed", &wrong).is_err());
        }
        turn.observe("session.fusion_route_failed", &failed)?;
        let stage = json!({"fusionId":"f","phaseId":"p","phaseKind":"primary","model":"gpt-test",
            "role":"solver","conversationScope":"root","status":"succeeded","usage":{"requestCount":2}});
        turn.observe("assistant.fusion_phase_started", &stage)?;
        let input = wire::hash(&json!("task"));
        assert!(
            turn.claim("gpt-other", "call", input, false, &Value::Null)
                .is_err()
        );
        assert_eq!(
            turn.claim("gpt-test", "call", input, false, &Value::Null)?
                .as_deref(),
            Some("primary")
        );
        assert!(
            turn.claim("gpt-test", "call", input, false, &Value::Null)
                .is_err()
        );
        assert!(
            turn.observe("session.fusion_route_failed", &failed)
                .is_err()
        );
        assert!(
            turn.observe("assistant.fusion_phase_completed", &stage)
                .is_err()
        );
        assert!(turn.warning().is_none());
        Ok(())
    }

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
        for field in ["toolCalls", "tool_calls"] {
            list["list"][0]["capabilities"] = json!({"supports":{(field):false}});
            assert!(candidates(&list, "high", &models).is_err());
        }
        list["list"][0]["capabilities"] = Value::Null;
        list["list"][0]["provider"] = json!({"type":"byok"});
        assert!(candidates(&list, "high", &models).is_err());
        list["list"][0]["provider"] = Value::Null;
        list["auto"]["tiers"][0]["status"]["pickerVisible"] = false.into();
        assert!(candidates(&list, "high", &models).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn child_claims_require_live_identity_and_do_not_finish_the_root() -> Result<()> {
        let fusion = NativeFusion::default();
        let turn = fusion.turn("s");
        turn.send_modify(|t| {
            t.tier = Some("max");
            t.progress.id = Some("f".into());
            t.progress
                .active
                .insert("single".into(), ("single".into(), "gpt-other".into()));
            t.progress.admitted.insert("single".into(), 1);
            t.root_agent = Some("main".into());
            t.allowed = HashSet::from(["gpt-test".into(), "gpt-other".into()]);
        });
        let (_, mut ctx) = copilot_sdk::test_support::http_handler_inputs(
            "test",
            "POST",
            "https://api.githubcopilot.com/responses",
            http::HeaderMap::new(),
            b"{}",
        );
        ctx.session_id = Some("s".into());
        ctx.agent_invocation_id = Some("call".into());
        ctx.agent_id = Some("worker".into());
        ctx.interaction_type = Some("conversation-subagent".into());
        ctx.parent_agent_id = Some("main".into());
        let raw = json!({"model":"gpt-test","input":"check"});
        let event = |kind: &str| json!({"type":kind,"agentId":"worker","data":{"toolCallId":"task","model":"gpt-test"}});
        assert!(fusion.claim(&ctx, &raw).await.is_err());
        fusion.event("s", &event("subagent.started"));
        ctx.parent_agent_id = Some("other".into());
        assert!(fusion.claim(&ctx, &raw).await.is_err());
        ctx.parent_agent_id = Some("main".into());
        assert!(
            fusion
                .claim(&ctx, &json!({"model":"gpt-other","input":"check"}))
                .await
                .is_err()
        );
        assert_eq!(fusion.claim(&ctx, &raw).await?.unwrap().role, "subagent");
        assert!(fusion.claim(&ctx, &raw).await.is_err());
        for kind in ["session.error", "subagent.failed", "session.idle"] {
            assert!(fusion.event("s", &event(kind)).is_none());
        }
        ctx.agent_invocation_id = Some("new".into());
        assert!(fusion.claim(&ctx, &raw).await.is_err());
        assert!(!turn.borrow().reported_error);
        assert_eq!(turn.borrow().progress.admitted["single"], 1);
        assert!(matches!(
            fusion.observe("s", "session.idle", &Value::Null),
            Some(FusionNotice::Error(_))
        ));
        Ok(())
    }

    #[test]
    fn unused_claude_fallback_does_not_authorize_a_claude_call() -> Result<()> {
        let gpt = "gpt-6.3-astra";
        let claude = "claude-opus-5.5";
        let mut turn = Turn::default();
        turn.accept(
            &json!({"steps":[{"role":"generation","model_id":gpt}],"fallback_model_id":claude}),
            HashSet::from([gpt.into()]),
        )?;
        turn.observe(
            "session.fusion_resolved",
            &json!({
                "fusionId":"f","routeSource":"capi_plan","pattern":"single",
                "primaryModel":gpt,"fallbackModel":claude,"followUpModel":gpt
            }),
        )?;
        let input = wire::hash(&json!("task"));
        assert_eq!(
            turn.claim(gpt, "primary", input, false, &Value::Null)?
                .as_deref(),
            Some("single")
        );
        assert!(
            turn.claim(claude, "fallback", input, false, &Value::Null)
                .is_err()
        );
        for invalid in [
            json!({"fallbackModel":claude,"followUpModel":claude}),
            json!({"fallbackModel":claude,"steps":[{"role":"repair","model_id":claude}]}),
            json!({"escalation":{"target":{"fallbackModel":claude}}}),
            json!({"fallbackModel":"claude-invalid id"}),
            json!({"fallbackModel":"claude-"}),
        ] {
            assert!(turn.check(&invalid).is_err());
        }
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
