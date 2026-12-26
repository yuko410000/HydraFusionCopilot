//! An opt-in High session that only delivers an independently reviewed turn.
//! The active Single is held before reserving a request. Only the SDK's
//! pre-minted escalation can replace it. It cancels the original request.
use super::{Progress, SessionRoute, digest, model_id};
use anyhow::{Context, Result, ensure};
use copilot_sdk::{MessageOptions, session::Session, types::SessionEvent};
use serde_json::Value;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub(super) struct Inline {
    pub id: String,
    pub from: String,
    pub target: Value,
    pub task: String,
}

impl SessionRoute {
    pub(super) fn validate_workflow(&self, s: &Progress) -> Result<()> {
        if s.pattern == "single" {
            let allowed = !self.is_upgrade()
                && s.turn_id.is_some()
                && s.escalation.as_ref().is_some_and(|v| {
                    self.supports_offer(v)
                        && model_id(&v["modelId"]).is_some_and(|id| Self::independent(v, id))
                });
            ensure!(
                allowed,
                "GitHub 只提供了 Single，未提供可用的多模型升级。已停止，未执行 Single"
            );
        } else {
            let role = if s.pattern == "cascade" {
                "judge"
            } else {
                "critic"
            };
            ensure!(
                self.models.contains_key(&s.primary)
                    && s.roles
                        .get(role)
                        .is_some_and(|reviewers| !reviewers.is_empty()
                            && reviewers
                                .iter()
                                .all(|id| id != &s.primary && self.models.contains_key(id))),
                "Fusion 未提供订阅可用且相互独立的起草和审查模型，已停止"
            );
        }
        Ok(())
    }

    pub(super) fn verify_reviewed(&self, s: &Progress) -> Result<()> {
        let checked = match s.pattern.as_str() {
            "cascade" => {
                s.accepted.is_some()
                    && s.completed
                        .iter()
                        .any(|(role, id)| role == "judge" && id != &s.primary)
            }
            "critique" => s.reviewed() && s.done("revision", &s.primary),
            _ => false,
        };
        ensure!(checked, "Fusion 未确认原生多模型复核完成，未交付单模型回答");
        Ok(())
    }

    /// SDK events and inference callbacks are independent. Do not race the
    /// resolved event or send a fictitious 'model unavailable' for Single.
    pub async fn hold_single(
        &self,
        request: &Value,
        cancel: &CancellationToken,
        stop: &CancellationToken,
    ) -> bool {
        if !self.require_review {
            return false;
        }
        let mut changes = self.state.subscribe();
        if !matches!(
            tokio::time::timeout(
                Duration::from_secs(4),
                changes.wait_for(|s| s.id.is_some() || s.stopped.is_some())
            )
            .await,
            Ok(Ok(_))
        ) {
            self.state
                .send_modify(|s| s.stopped = Some("未收到可核对的 Fusion 分工，已停止".into()));
            return true;
        }
        let mut hold = false;
        let mut blocked = false;
        self.state.send_if_modified(|s| {
            if s.stopped.is_some() {
                blocked = true;
                return false;
            }
            if s.pattern != "single" {
                return false;
            }
            if s.held
                || request["model"] != s.primary
                || !s.seen.is_empty()
                || s.unavailable.is_some()
            {
                s.stopped = Some("待升级的 Fusion 请求不匹配或已重复".into());
                blocked = true;
            } else {
                hold = true;
                s.held = true;
            }
            true
        });
        if !hold {
            return blocked;
        }
        // A bounded wait for the SDK to cancel this unexecuted request.
        // Tool work and model generation have no deadline here.
        tokio::select! {
            _=cancel.cancelled()=>(),
            _=stop.cancelled()=>(),
            _=tokio::time::sleep(Duration::from_secs(15))=>{
                self.state.send_modify(|s| s.stopped=Some("Copilot 未及时取消 Single，已停止升级".into()));
            }
        }
        true
    }

    fn arm(&self, s: &mut Progress, task: &str) -> Result<()> {
        ensure!(
            self.require_review
                && s.held
                && s.pattern == "single"
                && s.stopped.is_none()
                && s.seen.is_empty()
                && s.admitted.is_empty()
                && s.unavailable.is_none()
                && s.final_model.is_none()
                && s.routed
                && digest(task) == self.prompt,
            "当前 Single 无法安全升级"
        );
        self.validate_workflow(s)?;
        self.inline
            .set(Inline {
                id: s.id.clone().context("缺少原始 Fusion 标识")?,
                from: s.primary.clone(),
                target: s.escalation.clone().context("未预留升级目标")?,
                task: task.to_owned(),
            })
            .map_err(|_| anyhow::anyhow!("禁止重复派发同一份升级方案"))?;
        *s = Progress {
            requested: true,
            ..Default::default()
        };
        Ok(())
    }

    pub async fn dispatch(
        &self,
        session: &Session,
        msg: MessageOptions,
        task: &str,
    ) -> std::result::Result<Option<SessionEvent>, copilot_sdk::Error> {
        if self.is_upgrade() {
            self.escalate(session).await?;
            return Ok(None);
        }
        if !self.require_review {
            return session.send_and_wait(msg).await;
        }
        let mut events = self.state.subscribe();
        // send_and_wait is cancel-safe. Dropping its waiter never sends a
        // second message. session.escalate owns the native turn transition.
        tokio::select! {
            r = session.send_and_wait(msg) => return r,
            _ = events.wait_for(|s| s.held) => (),
        }
        let mut armed = false;
        self.state.send_modify(|s| match self.arm(s, task) {
            Ok(()) => armed = true,
            Err(e) => s.stopped = Some(e.to_string()),
        });
        if armed {
            self.activity("Fusion 跳过 Single，正在启动 GitHub 预留的多模型复核".into());
            self.escalate(session).await?;
        }
        Ok(None)
    }
}
