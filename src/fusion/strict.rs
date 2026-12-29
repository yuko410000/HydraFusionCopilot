//! Check the entire plan, including fallback and optional branches, before
//! accepting the first model call. Never rewrite GitHub's response.
use super::{Progress, Recovery, SessionRoute, plan};
use anyhow::{Context, Result, ensure};
use copilot_sdk::{
    CopilotHttpResponse, FusionTier, rpc::ModelSetAllowedModelsRequest, session::Session,
};
use serde_json::Value;

#[cfg(test)]
pub(super) use crate::history::rejected_suffix;

#[derive(Debug, thiserror::Error)]
#[error("无法切换原生 Fusion 档位，已撤回未执行的原题并保留原会话")]
pub(crate) struct TierRejectedAfterRetraction;

#[derive(Debug, thiserror::Error)]
#[error("无法读取原生 Fusion 模型目录或档位，未派发新消息")]
pub(crate) struct ModelReadRejected;

impl SessionRoute {
    pub async fn configure(
        &mut self,
        session: &Session,
        retracted_before_switch: &mut bool,
    ) -> Result<()> {
        if !self.strict {
            return Ok(());
        }
        let alternate = self.resume.as_ref().and_then(|r| r.alternate.as_ref());
        if let Some(rejected) = alternate {
            crate::history::retract_rejected(
                session,
                &rejected.turn,
                &self.prompt,
                Some("request_stopped"),
                None,
            )
            .await
            .context("Fusion 无法撤回未执行的路由，已停止重排")?;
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
        // 仅在撤回已确认且只读查询尚未结束时，取消能证明没有第二次派发或换档。
        *retracted_before_switch = alternate.is_some();
        let rejected_read = |error: &copilot_sdk::Error| {
            alternate.is_none() && error.rpc_code().is_some() && !error.is_transport_failure()
        };
        let list = match session.rpc().model().list().await {
            Ok(list) => list,
            Err(error)
                if let Some(prior) = alternate
                    && error.rpc_code().is_some()
                    && !error.is_transport_failure()
                    && let Ok(after) = session.rpc().model().get_current().await
                    && after.model_id.as_deref() == Some("auto")
                    && after.auto_tier.as_ref().map(|tier| tier.as_str())
                        == Some(if prior.from_max {
                            "hydrafusion-max"
                        } else {
                            "hydrafusion"
                        })
                    && after
                        .fusion_tier
                        .as_deref()
                        .is_none_or(|tier| tier == if prior.from_max { "max" } else { "high" })
                    && after.pending_auto_tier.is_none()
                    && after.activating_auto_tier.is_none() =>
            {
                return Err(anyhow::Error::new(error).context(TierRejectedAfterRetraction));
            }
            Err(error) if rejected_read(&error) => {
                return Err(anyhow::Error::new(error).context(ModelReadRejected));
            }
            Err(error) => return Err(error.into()),
        };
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
        let current = match session.rpc().model().get_current().await {
            Err(error) if rejected_read(&error) => {
                return Err(anyhow::Error::new(error).context(ModelReadRejected));
            }
            result => result?,
        };
        *retracted_before_switch = false;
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
            let selected = match session.set_fusion_tier(tier).await {
                Ok(selected) => selected,
                Err(error)
                    if alternate.is_some()
                        && !error.is_transport_failure()
                        && let Ok(after) = session.rpc().model().get_current().await
                        && after.model_id.is_some()
                        && after.model_id == current.model_id
                        && after.fusion_tier.is_some()
                        && after.fusion_tier == current.fusion_tier
                        && after.pending_auto_tier.is_none()
                        && after.activating_auto_tier.is_none() =>
                {
                    return Err(anyhow::Error::new(error).context(TierRejectedAfterRetraction));
                }
                Err(error) => return Err(error).context("无法切换原生 Fusion 档位"),
            };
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
            let v = plan::read(&mut reply).await?;
            let denied = self.check_models(&v)?;
            if let Some(id) = denied {
                self.state.send_modify(|s| self.reject_plan(s, id));
            }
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

    pub(super) fn check_models(&self, value: &Value) -> Result<Option<String>> {
        plan::outside(value, |id, _| self.models.contains_key(id))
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
