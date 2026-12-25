//! Check the entire plan, including fallback and optional branches, before
//! accepting the first model call. Never rewrite GitHub's response.
use super::{Progress, Recovery, SessionRoute, valid_id};
use anyhow::{Context, Result, ensure};
use copilot_sdk::{
    CopilotHttpResponse, FusionTier,
    rpc::{
        EventLogReadRequest, EventsReadDirection, HistoryTruncateRequest,
        ModelSetAllowedModelsRequest,
    },
    session::Session,
    types::SessionEventWithMetadata,
};
use futures::StreamExt;
use serde_json::Value;

// A denied plan still appends a user message. Retract only the unexecuted
// SDK attempt that we own. Never match on prompt text alone: a user may
// deliberately repeat a question. Unknown events must preserve history.
pub(super) fn rejected_suffix<'a>(
    page: &'a [SessionEventWithMetadata],
    tag: &str,
    hash: &str,
) -> Option<&'a str> {
    let i = page.iter().rposition(|row| {
        let e = &row.event;
        e.event_type == "user.message"
            && e.data["clientTurnId"] == tag
            && !e.id.is_empty()
            && e.data["content"]
                .as_str()
                .is_some_and(|t| super::digest(t) == hash)
    })?;
    let rejected = &page[i..];
    if rejected.iter().any(|row| {
        row.checkpoint == Some(true)
            || row.event.agent_id.is_some()
            || row.event.ephemeral == Some(true)
    }) {
        return None;
    }
    let rest = &rejected[1..];
    (rest
        .iter()
        .any(|row| row.event.event_type == "session.error")
        && rest.iter().all(|row| {
            matches!(
                row.event.event_type.as_str(),
                "system.message"
                    | "assistant.turn_start"
                    | "assistant.turn_end"
                    | "session.error"
                    | "assistant.fusion_phase_failed"
                    | "session.usage_checkpoint"
            )
        }))
    .then_some(page[i].event.id.as_str())
}

impl SessionRoute {
    pub async fn configure(&mut self, session: &Session) -> Result<()> {
        if !self.strict {
            return Ok(());
        }
        if let Some(rejected) = self.resume.as_ref().and_then(|r| r.alternate.as_ref()) {
            let page = session
                .rpc()
                .event_log()
                .read(EventLogReadRequest {
                    direction: Some(EventsReadDirection::Backward),
                    max: Some(24),
                    ..Default::default()
                })
                .await
                .context("无法确认被拒绝的路由记录")?;
            let event_id = rejected_suffix(&page.events, &rejected.turn, &self.prompt)
                .context("Fusion 原会话已发生其他操作，保留历史并停止重排")?
                .to_owned();
            let result = session
                .rpc()
                .history()
                .truncate(HistoryTruncateRequest { event_id })
                .await
                .context("无法撤回未执行的路由，已停止重复提交")?;
            ensure!(result.events_removed > 0, "未能确认撤回未执行的路由");
        }
        let mut ids = self.models.keys().cloned().collect::<Vec<_>>();
        ids.sort_unstable();
        let applied = session
            .rpc()
            .model()
            .set_allowed_models(ModelSetAllowedModelsRequest {
                allowed_models: Some(ids),
            })
            .await
            .context("Copilot 未应用 GPT 白名单")?;
        let allowed = applied
            .effective_allowed_models
            .context("无法确认 GPT 白名单")?;
        ensure!(
            !allowed.is_empty() && allowed.iter().all(|id| self.models.contains_key(id)),
            "Copilot 实际模型范围不符合 GPT 白名单"
        );
        // Repository policy can narrow the user's list. Never widen it.
        self.models.retain(|id, _| allowed.contains(id));
        // Resolving metadata is necessary after a cold resume. The SDK
        // stages the tier for the *next* user turn, so check pending first.
        let list = session.rpc().model().list().await?;
        ensure!(
            !list.list.is_empty()
                && list.list.iter().all(|m| m["id"]
                    .as_str()
                    .is_some_and(|id| self.models.contains_key(id))),
            "原生会话未应用 GPT 限定"
        );
        self.models
            .retain(|id, _| list.list.iter().any(|m| m["id"] == *id));
        if self.manual_compaction {
            return Ok(());
        }
        // A successful Max turn already has a warm root. Let GitHub re-evaluate
        // the new prompt there, rather than resetting to High on every turn.
        let current = session.rpc().model().get_current().await?;
        let enabled = |name: &str| {
            list.auto.as_ref().is_some_and(|auto| {
                auto.tiers.iter().any(|t| {
                    t.fusion_tier.as_deref() == Some(name)
                        && t.status.enabled
                        && t.status.picker_visible != Some(false)
                })
            })
        };
        if !enabled("max") || !enabled("high") {
            self.provisional = None;
        }
        if self.provisional.is_some() && current.fusion_tier.as_deref() == Some("max") {
            self.mode = "hydrafusion-max";
        }
        let (tier, expected) = if self.mode == "hydrafusion-max" {
            (FusionTier::Max, "max")
        } else {
            (FusionTier::High, "high")
        };
        ensure!(
            enabled(expected),
            "当前 Copilot 会话未授权 Fusion {expected} 档，未请求路由"
        );
        if current.fusion_tier.as_deref() != Some(expected)
            || current.pending_auto_tier.is_some()
            || current.activating_auto_tier.is_some()
        {
            let selected = session
                .set_fusion_tier(tier)
                .await
                .context("无法切换原生 Fusion 档位")?;
            ensure!(
                selected
                    .pending_fusion_tier
                    .or(selected.effective_fusion_tier)
                    .as_deref()
                    == Some(expected),
                "Fusion 未确认新档位"
            );
        }
        self.activity(format!(
            "Fusion 仅 GPT · {expected} · {} 个订阅候选",
            self.models.len()
        ));
        Ok(())
    }

    pub fn blocked_plan(&self) -> bool {
        self.strict && self.state.borrow().policy_denial.is_some()
    }

    pub async fn validate_route(
        &self,
        mut reply: CopilotHttpResponse,
    ) -> Result<CopilotHttpResponse> {
        if self.strict && reply.status == 200 {
            let mut data = Vec::new();
            while let Some(chunk) = reply.body.next().await {
                let chunk = chunk.map_err(|_| anyhow::anyhow!("Fusion 方案未完整返回"))?;
                ensure!(
                    data.len().saturating_add(chunk.len()) <= 512 * 1024,
                    "Fusion 方案过大"
                );
                data.extend_from_slice(&chunk);
            }
            let v: Value = serde_json::from_slice(&data).context("无法识别 Fusion 方案")?;
            let denied = self.check_models(&v)?;
            if let Some(id) = denied {
                self.state.send_modify(|s| self.reject_plan(s, id));
            }
            reply.body = Box::pin(futures::stream::once(async move {
                Ok(bytes::Bytes::from(data))
            }));
        }
        self.acknowledge(reply.status);
        Ok(reply)
    }

    pub(super) fn reject_plan(&self, s: &mut Progress, id: String) {
        let tier = if self.mode == "hydrafusion-max" {
            "Max"
        } else {
            "High"
        };
        s.stopped = Some(format!(
            "Fusion {tier} 方案包含白名单外的 {id}，仅 GPT 模式已停止，未提交推理"
        ));
        s.policy_denial = Some(id);
    }

    // Check both CAPI snake_case slots and Runtime camelCase slots. The
    // latter can include an extra fallback absent from the wire response.
    pub(super) fn check_models(&self, value: &Value) -> Result<Option<String>> {
        fn collect<'a>(v: &'a Value, models: &mut Vec<&'a str>) -> Result<()> {
            match v {
                Value::Object(o) => {
                    for (k, v) in o {
                        let key = k.to_ascii_lowercase().replace('_', "");
                        if !v.is_null()
                            && key != "syntheticmodel"
                            && (key.ends_with("modelid") || key.ends_with("model"))
                        {
                            let id = v
                                .as_str()
                                .filter(|id| valid_id(id))
                                .context("Fusion 方案的模型标识无效")?;
                            models.push(id);
                        } else {
                            collect(v, models)?;
                        }
                    }
                }
                Value::Array(a) => {
                    for v in a {
                        collect(v, models)?;
                    }
                }
                _ => (),
            }
            Ok(())
        }
        let mut ids = Vec::new();
        collect(value, &mut ids)?;
        ensure!(!ids.is_empty(), "Fusion 方案缺少可核对的模型");
        Ok(ids
            .into_iter()
            .find(|m| !self.models.contains_key(*m))
            .map(str::to_owned))
    }

    pub(super) fn alternate_tier(&self, s: &Progress, original: &str) -> Option<Recovery> {
        if self.resume.is_some() || !s.seen.is_empty() {
            return None;
        }
        Some(Recovery {
            notice: original.to_owned(),
            original: original.to_owned(),
            draft: None,
            review: None,
            prior: s.id.iter().cloned().collect(),
            from_model: s.policy_denial.clone()?,
            upgrade: None,
            alternate: Some(super::RejectedPlan {
                turn: self.provisional.clone()?,
                from_max: self.mode == "hydrafusion-max",
            }),
        })
    }
}
