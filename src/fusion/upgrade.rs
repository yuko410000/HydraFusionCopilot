//! Consume a stronger target supplied by Fusion. The escalation RPC itself
//! dispatches the continuation, so never issue another send for this path.
use super::{Progress, Recovery, SessionRoute, digest, model_id};
use crate::history::History;
use anyhow::{Context, Result, ensure};
use copilot_sdk::{rpc::EscalateRequest, session::Session};
use serde_json::Value;

/// A one-use GitHub offer on the last *successful* turn. Keep no extra copy
/// of the conversation and never persist an RPC target across sessions.
pub(crate) struct ReviewOffer {
    session: String,
    turn: String,
    question: String,
    answer: String,
    prior: Vec<String>,
    author: String,
    target: Value,
}

impl ReviewOffer {
    pub fn hint(&self) -> String {
        let models = self.target["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|s| s["role"] != "repair")
            .filter_map(|s| model_id(&s["modelId"]))
            .collect::<Vec<_>>()
            .join("、");
        format!(
            "*可输入 `/escalate` 启用 GitHub 预设的 {} 复审（{}），会使用 ChatGPT 额度。*\n\n",
            self.target["pattern"].as_str().unwrap_or_default(),
            models
        )
    }

    pub fn redeem(&self, session: &str, history: &History) -> Result<Recovery> {
        let last = history.visible.last().context("没有可复审的回答")?;
        ensure!(
            session == self.session
                && history.native_session.as_deref() == Some(session)
                && last.id == self.turn
                && !last.incomplete
                && !last.interrupted
                && last.source == "chatgpt"
                && history.branch.as_deref() == Some(&format!("chatgpt/{}", last.model))
                && digest(&last.prompt) == self.question
                && digest(&last.answer) == self.answer,
            "原对话已改变，未派发 Fusion 复审"
        );
        Ok(Recovery {
            notice: last.prompt.clone(),
            original: last.prompt.clone(),
            draft: Some(last.answer.clone()),
            review: None,
            prior: self.prior.clone(),
            from_model: self.author.clone(),
            upgrade: Some(self.target.clone()),
            alternate: None,
        })
    }
}

impl SessionRoute {
    #[cfg(test)]
    pub(super) fn review_canary() -> Option<usize> {
        match std::env::var("C3_NATIVE_TEST").as_deref() {
            Ok("fusion-first-pair" | "fusion-first-pair-dry") => Some(2),
            Ok("fusion-review-three" | "fusion-review-dry") => Some(3),
            Ok("fusion-review-four" | "fusion-review-repair-dry") => Some(4),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn check_review_canary(&self, role: &str, model: &str, raw: &Value) -> Result<()> {
        let s = self.state.borrow();
        if Self::review_canary() == Some(2) {
            ensure!(
                self.require_review
                    && self.resume.is_none()
                    && s.pattern == "cascade"
                    && s.primary == "gpt-6.2-sol"
                    && s.roles
                        .get("judge")
                        .is_some_and(|ids| ids.len() == 1 && ids.contains("gpt-6-luna"))
                    && (raw["tools"].is_null()
                        || raw["tools"].as_array().is_some_and(Vec::is_empty)),
                "双模型验证仅允许无工具的原生 Sol 和 Luna 方案"
            );
            let input = &raw["input"];
            let ok = match (s.seen.len(), role, model) {
                (1, "primary", "gpt-6.2-sol") => self
                    .inline
                    .get()
                    .is_some_and(|i| super::includes(input, &i.task)),
                (2, "judge", "gpt-6-luna") => s
                    .draft
                    .as_ref()
                    .is_some_and(|draft| super::includes(input, draft)),
                _ => false,
            };
            ensure!(ok, "第一组验证未核对到原题或完整初稿，未继续");
            eprintln!(
                "Verified {role} model={model} no tools, call={}/2",
                s.seen.len()
            );
            return Ok(());
        }
        let permitted = match (self.is_upgrade(), s.seen.len(), role, model) {
            (false, 1, "single", "gpt-6-luna") if self.resume.is_none() => {
                s.escalation.as_ref().is_some_and(|v| {
                    self.supports_offer(v)
                        && v["pattern"] == "cascade"
                        && v["modelId"] == "gpt-6.2-sol"
                        && v["steps"].as_array().is_some_and(|steps| {
                            steps.iter().any(|step| {
                                matches!(step["role"].as_str(), Some("judge" | "escalation"))
                                    && step["modelId"] == "gpt-6-luna"
                            })
                        })
                })
            }
            (true, 1, "primary", "gpt-6.2-sol") | (true, 2, "judge", "gpt-6-luna") => {
                s.pattern == "cascade"
            }
            (false, 1, "single", _) if Self::review_canary() == Some(4) => {
                self.resume.as_ref().is_some_and(|r| {
                    r.from_model.starts_with("claude-")
                        && r.draft.is_some()
                        && r.review.is_some()
                        && r.prior.len() == 2
                        && r.has_handoff(&raw["input"])
                }) && s.pattern == "single"
            }
            _ => false,
        };
        ensure!(permitted, "复审阶段或接续输入不在本次验证范围内，未发送");
        ensure!(
            raw["tools"].is_null() || raw["tools"].as_array().is_some_and(Vec::is_empty),
            "复审验证不允许工具"
        );
        Ok(())
    }

    pub fn review_offer(&self, session: &str, turn: &str, answer: &str) -> Option<ReviewOffer> {
        let s = self.state.borrow();
        if s.pattern != "single"
            || s.final_model.as_ref() != Some(&s.primary)
            || s.stopped.is_some()
            || s.unavailable.is_some()
            || self.is_upgrade()
            || answer.trim().is_empty()
        {
            return None;
        }
        let target = s.escalation.as_ref()?;
        let first = model_id(&target["modelId"])?;
        // Only advertise genuine multi-model work. A conditional repair
        // alone cannot make a single-model offer an independent review.
        if !self.supports_offer(target) || !Self::independent(target, first) {
            return None;
        }
        let mut prior = self
            .resume
            .as_ref()
            .map(|r| r.prior.clone())
            .unwrap_or_default();
        prior.push(s.id.clone()?);
        Some(ReviewOffer {
            session: session.into(),
            turn: turn.into(),
            question: self
                .resume
                .as_ref()
                .map(|r| digest(&r.original))
                .unwrap_or_else(|| self.prompt.clone()),
            answer: digest(crate::permission::display(answer)),
            prior,
            author: s.primary.clone(),
            target: target.clone(),
        })
    }
    pub fn is_upgrade(&self) -> bool {
        self.upgrade().is_some()
    }
    fn upgrade(&self) -> Option<(&str, &Value)> {
        if let Some(held) = self.inline.get() {
            return Some((&held.from, &held.target));
        }
        self.resume
            .as_ref()
            .and_then(|r| Some((r.from_model.as_str(), r.upgrade.as_ref()?)))
    }
    pub(super) fn independent(target: &Value, first: &str) -> bool {
        target["steps"].as_array().is_some_and(|steps| {
            steps.iter().any(|step| {
                matches!(
                    step["role"].as_str(),
                    Some("judge" | "escalation" | "critic")
                ) && step["modelId"] != first
            })
        })
    }

    pub(super) fn supports_offer(&self, offer: &Value) -> bool {
        let Some(primary) = model_id(&offer["modelId"]) else {
            return false;
        };
        if !self.models.contains_key(primary) {
            return false;
        }
        let Some(steps) = offer["steps"].as_array() else {
            return false;
        };
        let mut generation = 0;
        let mut judges = 0;
        let mut critics = 0;
        let mut repairs = 0;
        for step in steps {
            let Some(id) = model_id(&step["modelId"]) else {
                return false;
            };
            match step["role"].as_str() {
                Some("generation" | "draft") if id == primary => generation += 1,
                Some("judge" | "escalation") if self.models.contains_key(id) => judges += 1,
                Some("critic") if self.models.contains_key(id) => critics += 1,
                // A conditional repair might never be requested. Check it
                // independently if and when Runtime actually dispatches it.
                Some("repair") => repairs += 1,
                _ => return false,
            }
        }
        generation == 1
            && match offer["pattern"].as_str() {
                Some("solo" | "single") => judges + critics + repairs == 0,
                Some("cascade") => judges == 1 && critics == 0 && repairs <= 1,
                Some("critique") => judges + repairs == 0 && critics > 0,
                _ => false,
            }
    }

    pub(super) fn check_upgrade(&self, s: &mut Progress, kind: &str, v: &Value) -> Result<()> {
        let Some((from, target)) = self.upgrade() else {
            ensure!(kind != "session.escalated", "Fusion 意外切换了执行方案");
            return Ok(());
        };
        if kind == "session.escalated" {
            ensure!(
                !s.routed && v["fromModel"] == from && v["target"] == *target,
                "Fusion 升级事件与预设目标不一致"
            );
            s.routed = true;
        } else if kind == "session.fusion_resolved" {
            let pattern = match target["pattern"].as_str() {
                Some("solo") => "single",
                Some(other) => other,
                None => "",
            };
            ensure!(
                v["primaryModel"] == target["modelId"] && v["pattern"] == pattern,
                "Fusion 升级后的方案与目标不符"
            );
            for step in target["steps"].as_array().into_iter().flatten() {
                let id = &step["modelId"];
                let matched = match step["role"].as_str() {
                    Some("generation" | "draft") => v["primaryModel"] == *id,
                    Some("judge" | "escalation") => v["judgeModel"] == *id,
                    Some("repair") => v["repairModel"] == *id,
                    Some("critic") => v["critics"]
                        .as_array()
                        .is_some_and(|all| all.iter().any(|c| c["model"] == *id)),
                    _ => false,
                };
                ensure!(matched, "Fusion 升级阶段与目标不符");
            }
        }
        Ok(())
    }

    pub(super) fn confirm_dispatch(&self, from: &str, target: &Value, id: Option<&str>) -> bool {
        let matched = self.upgrade() == Some((from, target)) && id.is_some_and(|id| !id.is_empty());
        self.state.send_modify(|s| {
            if matched {
                s.dispatch_message = id.map(str::to_owned);
            } else {
                s.stopped = Some("未确认 Fusion 升级派发，已停止".into());
            }
        });
        matched
    }

    pub(crate) fn escalation_receipt(&self) -> Option<(String, String)> {
        let state = self.state.borrow();
        Some((state.dispatch_message.clone()?, state.id.clone()?))
    }

    pub(crate) fn rejected_review(&self) -> Option<crate::history::RejectedFollowup> {
        let (message, fusion) = self.escalation_receipt()?;
        let review = self.resume.as_ref()?;
        review.draft.as_ref()?;
        Some(crate::history::RejectedFollowup::ManualReview {
            message,
            fusion,
            prior: review.prior.last()?.clone(),
            author: review.from_model.clone(),
            target: review.upgrade.clone()?,
        })
    }

    pub async fn escalate(&self, session: &Session) -> std::result::Result<(), copilot_sdk::Error> {
        let mut events = session.subscribe();
        let dispatch = session
            .rpc()
            .escalate(EscalateRequest { user_message: None })
            .await?;
        let target = serde_json::to_value(&dispatch.target)?;
        if !self.confirm_dispatch(
            &dispatch.from_model,
            &target,
            dispatch.message_id.as_deref(),
        ) {
            return Ok(());
        }
        // Escalate dispatches asynchronously. Consume only this session's
        // terminal event and let the main observer verify the final author.
        let mut started = false;
        while let Ok(e) = events.recv().await {
            match e.event_type.as_str() {
                "session.escalated" => started = true,
                "session.idle" if started => break,
                // An in-flight escalation cancels the unexecuted Single.
                "abort" if !started && self.inline.get().is_some() => (),
                "abort" | "session.error" => break,
                _ => (),
            }
        }
        Ok(())
    }
}
