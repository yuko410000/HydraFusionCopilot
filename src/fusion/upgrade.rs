//! Consume a stronger target supplied by Fusion. The escalation RPC itself
//! dispatches the continuation, so never issue another send for this path.
use super::{Progress, SessionRoute, model_id};
use anyhow::{Result, ensure};
use copilot_sdk::{rpc::EscalateRequest, session::Session};
use serde_json::Value;

impl SessionRoute {
    pub fn is_upgrade(&self) -> bool {
        self.resume.as_ref().is_some_and(|r| r.upgrade.is_some())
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
        let Some((r, target)) = self
            .resume
            .as_ref()
            .and_then(|r| Some((r, r.upgrade.as_ref()?)))
        else {
            ensure!(kind != "session.escalated", "Fusion 意外切换了执行方案");
            return Ok(());
        };
        if kind == "session.escalated" {
            ensure!(
                !s.routed && v["fromModel"] == r.blocked && v["target"] == *target,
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
        let matched = self
            .resume
            .as_ref()
            .is_some_and(|r| r.blocked == from && r.upgrade.as_ref() == Some(target))
            && id.is_some_and(|id| !id.is_empty());
        self.state.send_modify(|s| {
            if matched {
                s.rpc_confirmed = true;
            } else {
                s.stopped = Some("未确认 Fusion 升级派发，已停止".into());
            }
        });
        matched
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
                "abort" | "session.error" => break,
                _ => (),
            }
        }
        Ok(())
    }
}
