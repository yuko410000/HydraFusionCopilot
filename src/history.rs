//! The visible transcript is the only boundary between subscriptions.
//! Copilot alone persists the full agent transcript.
use anyhow::{Context, Result, ensure};
use copilot_sdk::{
    rpc::{EventLogReadRequest, EventsReadDirection, HistoryTruncateRequest},
    session::Session,
    types::SessionEventWithMetadata,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Exchange {
    pub id: String,
    pub prompt: String,
    pub answer: String,
    pub source: String,
    pub model: String,
    pub time: u64,
    #[serde(default)]
    pub incomplete: bool,
    #[serde(default)]
    pub interrupted: bool,
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct History {
    pub visible: Vec<Exchange>,
    /// Hashes of recovery messages already sent on this native branch.
    /// Never export the messages through visible history.
    #[cfg(feature = "fusion-preview")]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) fusion_notices: Vec<String>,
    pub native_session: Option<String>,
    // 跨轮保留已执行工具的会话归属，不借用上一轮的用量报告充当持久凭据。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) interrupted_tool_session: Option<String>,
    #[serde(default)]
    pub agent_owner: Option<String>,
    pub branch: Option<String>,
}
impl std::fmt::Debug for History {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("History")
            .field("exchanges", &self.visible.len())
            .finish_non_exhaustive()
    }
}
impl History {
    pub fn import(&self) -> Value {
        let mut events = Vec::with_capacity(self.visible.len() * 2);
        for pair in &self.visible {
            events.push(json!({"type":"user.message","data":{"content":pair.prompt}}));
            if !pair.answer.is_empty() {
                events.push(json!({"type":"assistant.message","data":{"content":pair.answer,"messageId":Uuid::new_v4().to_string()}}));
            }
        }
        json!({"events":events})
    }
    pub fn push(&mut self, pair: Exchange, native_id: String) {
        #[cfg(feature = "fusion-preview")]
        if self.native_session.as_deref() != Some(&native_id) {
            self.fusion_notices.clear();
        }
        self.branch = Some(format!("{}/{}", pair.source, pair.model));
        self.interrupted_tool_session = None;
        self.visible.push(pair);
        self.native_session = Some(native_id);
    }
}

fn root_event(row: &SessionEventWithMetadata) -> bool {
    row.checkpoint != Some(true)
        && row.event.agent_id.is_none()
        && row.event.ephemeral != Some(true)
}

// 只撤回本机标记且未执行的末轮；同文重发、工具操作或未知事件不能只按提示词匹配。
pub(crate) fn rejected_suffix<'a>(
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
                .is_some_and(|t| crate::wire::digest(t) == hash)
    })?;
    let rejected = &page[i..];
    if !rejected.iter().all(root_event) {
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

// Single 在错误之后还写入失败回执。只接受与该用户消息前的路由完全匹配的零请求回执。
fn rejected_single<'a>(
    page: &'a [SessionEventWithMetadata],
    tag: &str,
    hash: &str,
    code: &str,
) -> Option<&'a str> {
    rejected_suffix(failed_single_events(page, code)?, tag, hash)
}

fn failed_single_events<'a>(
    page: &'a [SessionEventWithMetadata],
    code: &str,
) -> Option<&'a [SessionEventWithMetadata]> {
    let page = match page {
        [events @ .., last]
            if last.event.event_type == "session.usage_checkpoint" && root_event(last) =>
        {
            events
        }
        _ => page,
    };
    let [before @ .., user, system, start, end, error, done] = page else {
        return None;
    };
    let resolved = match before {
        [.., resolved, auto]
            if auto.event.event_type == "session.auto_mode_resolved"
                && root_event(auto)
                && auto.event.data["chosenModel"] == resolved.event.data["primaryModel"] =>
        {
            resolved
        }
        _ => before.last()?,
    };
    let route = &resolved.event.data;
    let receipt = &done.event.data;
    if resolved.event.event_type != "session.fusion_resolved"
        || route["routeSource"] != "capi_plan"
        || route["pattern"] != "single"
        || route["primaryModel"].as_str().is_none_or(str::is_empty)
        || user.event.event_type != "user.message"
        || system.event.event_type != "system.message"
        || start.event.event_type != "assistant.turn_start"
        || end.event.event_type != "assistant.turn_end"
        || error.event.event_type != "session.error"
        || error.event.data["providerErrorCode"] != code
        || done.event.event_type != "session.fusion_completed"
        || !root_event(resolved)
        || !root_event(done)
        || receipt["outcome"] != "failed"
        || receipt["requestCount"] != 0
        || receipt["pattern"] != "single"
        || receipt["finalSourceModel"] != route["primaryModel"]
        || ["fusionId", "turnId"].iter().any(|key| {
            route[*key].as_str().is_none_or(str::is_empty) || route[*key] != receipt[*key]
        })
    {
        return None;
    }
    Some(&page[..page.len() - 1])
}

#[cfg(feature = "fusion-preview")]
fn rejected_pair<'a>(
    page: &'a [SessionEventWithMetadata],
    tag: &str,
    hash: &str,
    notice_tag: &str,
    notice_hash: &str,
) -> Option<&'a str> {
    let split = page
        .iter()
        .rposition(|row| row.event.event_type == "session.fusion_resolved")?;
    let (original, notice) = page.split_at(split);
    let prior = original
        .iter()
        .rfind(|row| row.event.event_type == "session.fusion_resolved")?;
    if tag == notice_tag || prior.event.data["fusionId"] == notice[0].event.data["fusionId"] {
        return None;
    }
    // 两段必须相邻且分别带有匹配的零请求回执，确认后只从原题截断一次。
    rejected_single(notice, notice_tag, notice_hash, "request_stopped")?;
    rejected_single(original, tag, hash, "local_model_unavailable")
}

#[cfg(feature = "fusion-preview")]
pub(crate) enum RejectedFollowup {
    Notice {
        tag: String,
        hash: String,
    },
    Escalation {
        message: String,
        fusion: String,
    },
    ManualReview {
        message: String,
        fusion: String,
        prior: String,
        author: String,
        target: Value,
    },
}

// 原生 escalate 不发送 clientTurnId。只有派发回执、错误归属及两次零调用阶段
// 都指向这次升级，且其中没有任何其他事件，才能一并撤回。
#[cfg(feature = "fusion-preview")]
fn rejected_escalation<'a>(
    page: &'a [SessionEventWithMetadata],
    tag: &str,
    hash: &str,
    message: &str,
    fusion: &str,
) -> Option<&'a str> {
    let split = page
        .iter()
        .rposition(|row| row.event.event_type == "session.escalated")?;
    let (original, tail) = page.split_at(split);
    let first = rejected_single(original, tag, hash, "local_model_unavailable")?;
    let prior = &original
        .iter()
        .rfind(|row| row.event.event_type == "session.fusion_resolved")?
        .event
        .data;
    if prior["fusionId"] == fusion || prior["escalation"]["available"] != true {
        return None;
    }
    let target = &prior["escalation"]["target"];
    if target["pattern"] == "solo" {
        // Solo 没有阶段交接，用两次 Single 的零请求回执及 SDK 实际派发的消息 ID 核对。
        let [escalated, resolved, auto, user, _, _, _, error] =
            failed_single_events(tail, "request_stopped")?
        else {
            return None;
        };
        let from = &escalated.event.data;
        let route = &resolved.event.data;
        let [step] = target["steps"].as_array()?.as_slice() else {
            return None;
        };
        return (!message.is_empty()
            && !fusion.is_empty()
            && tail.iter().all(|r| root_event(r) && !r.event.id.is_empty())
            && page[split.checked_sub(1)?..]
                .windows(2)
                .all(|w| w[1].event.parent_id.as_deref() == Some(w[0].event.id.as_str()))
            && from["fromModel"] == prior["primaryModel"]
            && &from["target"] == target
            && step["role"] == "generation"
            && step["modelId"] == target["modelId"]
            && route["fusionId"] == fusion
            && route["primaryModel"] == target["modelId"]
            && auto.event.event_type == "session.auto_mode_resolved"
            && auto.event.data["chosenModel"] == route["primaryModel"]
            && user.event.data["messageId"] == message
            && user.event.data["clientTurnId"].is_null()
            && error.event.data["originatingMessageId"] == message)
            .then_some(first);
    }
    rejected_review_tail(
        tail,
        message,
        fusion,
        prior["primaryModel"].as_str()?,
        &prior["escalation"]["target"],
    )?;
    Some(first)
}

#[cfg(feature = "fusion-preview")]
fn rejected_review_tail<'a>(
    tail: &'a [SessionEventWithMetadata],
    message: &str,
    fusion: &str,
    author: &str,
    target: &Value,
) -> Option<&'a str> {
    if !tail.iter().all(root_event) || message.is_empty() || fusion.is_empty() || author.is_empty()
    {
        return None;
    }
    let tail = match tail {
        [rows @ .., last] if last.event.event_type == "session.usage_checkpoint" => rows,
        _ => tail,
    };
    let [
        escalated,
        resolved,
        user,
        system,
        primary,
        handoff,
        repair_system,
        repair,
        error,
    ] = tail
    else {
        return None;
    };
    let from = &escalated.event.data;
    let route = &resolved.event.data;
    let link = &handoff.event.data;
    let failed = |row: &SessionEventWithMetadata, kind: &str, model: &Value| {
        let data = &row.event.data;
        row.event.event_type == "assistant.fusion_phase_failed"
            && data["fusionId"] == fusion
            && data["phaseId"].as_str().is_some_and(|id| !id.is_empty())
            && data["phaseKind"] == kind
            && data["role"] == "solver"
            && data["conversationScope"] == "root"
            && data["status"] == "failed"
            && data["reason"] == "model_call"
            && data["usage"]["requestCount"] == 0
            && model.as_str().is_some_and(|id| !id.is_empty())
            && data["model"] == *model
    };
    (escalated.event.event_type == "session.escalated"
        && !escalated.event.id.is_empty()
        && target == &from["target"]
        && author == from["fromModel"]
        && resolved.event.event_type == "session.fusion_resolved"
        && route["fusionId"] == fusion
        && route["routeSource"] == "capi_plan"
        && route["pattern"] == "cascade"
        && route["primaryModel"] == from["target"]["modelId"]
        && user.event.event_type == "user.message"
        && user.event.data["messageId"] == message
        && user.event.data["clientTurnId"].is_null()
        && system.event.event_type == "system.message"
        && failed(primary, "primary", &route["primaryModel"])
        && handoff.event.event_type == "session.fusion_handoff"
        && link["fusionId"] == fusion
        && link["sourcePhaseId"] == primary.event.data["phaseId"]
        && link["targetPhaseId"] == primary.event.data["degradedToPhaseId"]
        && link["targetPhaseId"] == repair.event.data["phaseId"]
        && link["targetPhaseId"] != link["sourcePhaseId"]
        && link["targetModel"] == route["repairModel"]
        && repair_system.event.event_type == "system.message"
        && failed(repair, "repair", &route["repairModel"])
        && repair.event.data["degradedToPhaseId"].is_null()
        && error.event.event_type == "session.error"
        && error.event.data["originatingMessageId"] == message)
        .then_some(escalated.event.id.as_str())
}

// 手动复审的首答已经成功。只撤回与邀约、派发回执及首答完成事件相连的升级尾段。
#[cfg(feature = "fusion-preview")]
fn rejected_manual_review<'a>(
    page: &'a [SessionEventWithMetadata],
    prior: &str,
    author: &str,
    target: &Value,
    message: &str,
    fusion: &str,
) -> Option<&'a str> {
    let split = page
        .iter()
        .rposition(|r| r.event.event_type == "session.escalated")?;
    let mut start = split.checked_sub(1)?;
    if page[start].event.event_type == "session.usage_checkpoint" {
        start = start.checked_sub(1)?;
    }
    let done = &page[start];
    let receipt = &done.event.data;
    if prior.is_empty()
        || prior == fusion
        || done.event.event_type != "session.fusion_completed"
        || receipt["fusionId"] != prior
        || receipt["outcome"] != "completed"
        || receipt["pattern"] != "single"
        || receipt["finalSourceModel"] != author
        || receipt["requestCount"].as_u64().is_none_or(|n| n == 0)
        || receipt["awaitingBackgroundWork"] == true
        || !receipt["degradedReason"].is_null()
    {
        return None;
    }
    let chain = &page[start..];
    if !chain
        .iter()
        .all(|r| root_event(r) && !r.event.id.is_empty())
        || page
            .iter()
            .filter(|r| r.event.id == page[split].event.id)
            .count()
            != 1
        || !chain
            .windows(2)
            .all(|w| w[1].event.parent_id.as_deref() == Some(w[0].event.id.as_str()))
    {
        return None;
    }
    rejected_review_tail(&page[split..], message, fusion, author, target)
}

pub(crate) async fn retract_rejected(
    session: &Session,
    tag: &str,
    hash: &str,
    single_error: Option<&str>,
    #[cfg(feature = "fusion-preview")] notice: Option<RejectedFollowup>,
) -> Result<()> {
    let page = session
        .rpc()
        .event_log()
        .read(EventLogReadRequest {
            direction: Some(EventsReadDirection::Backward),
            max: Some(24),
            ..Default::default()
        })
        .await
        .context("无法确认被拒绝的轮次记录")?;
    let single = || {
        rejected_suffix(&page.events, tag, hash)
            .or_else(|| rejected_single(&page.events, tag, hash, single_error?))
    };
    #[cfg(feature = "fusion-preview")]
    let event_id = match notice {
        Some(RejectedFollowup::Notice {
            tag: id,
            hash: digest,
        }) => rejected_pair(&page.events, tag, hash, &id, &digest),
        Some(RejectedFollowup::Escalation { message, fusion }) => {
            rejected_escalation(&page.events, tag, hash, &message, &fusion)
        }
        Some(RejectedFollowup::ManualReview {
            message,
            fusion,
            prior,
            author,
            target,
        }) => rejected_manual_review(&page.events, &prior, &author, &target, &message, &fusion),
        None => single(),
    };
    #[cfg(not(feature = "fusion-preview"))]
    let event_id = single();
    let event_id = event_id
        .context("原会话已发生其他操作，未撤回历史")?
        .to_owned();
    let result = session
        .rpc()
        .history()
        .truncate(HistoryTruncateRequest { event_id })
        .await
        .context("无法撤回未执行的轮次")?;
    ensure!(result.events_removed > 0, "未能确认撤回未执行的轮次");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_matching_zero_request_single_can_be_retracted() {
        let row = |kind: &str, data: Value| {
            serde_json::from_value::<SessionEventWithMetadata>(json!({
                "type":kind,"id":kind,"data":data,"timestamp":"2026-01-01T00:00:00Z"
            }))
            .unwrap()
        };
        let page = vec![
            row(
                "session.fusion_resolved",
                json!({"routeSource":"capi_plan","pattern":"single","primaryModel":"gpt-test","fusionId":"id","turnId":"turn"}),
            ),
            row(
                "user.message",
                json!({"clientTurnId":"ours","content":"test"}),
            ),
            row("system.message", json!({})),
            row("assistant.turn_start", json!({})),
            row("assistant.turn_end", json!({})),
            row(
                "session.error",
                json!({"providerErrorCode":"request_stopped"}),
            ),
            row(
                "session.fusion_completed",
                json!({"outcome":"failed","requestCount":0,"pattern":"single","fusionId":"id","turnId":"turn","finalSourceModel":"gpt-test"}),
            ),
        ];
        let hash = crate::wire::digest("test");
        let valid =
            |events: &[_]| rejected_single(events, "ours", &hash, "request_stopped").is_some();
        assert!(valid(&page));
        assert!(rejected_suffix(&page, "ours", &hash).is_none());
        for (field, value) in [
            ("fusionId", json!("other")),
            ("turnId", json!("other")),
            ("requestCount", json!(1)),
            ("outcome", json!("completed")),
            ("finalSourceModel", json!("other")),
        ] {
            let mut altered = page.clone();
            altered[6].event.data[field] = value;
            assert!(!valid(&altered));
        }
        let mut altered = page.clone();
        altered[3].event.event_type = "tool.execution_start".into();
        assert!(!valid(&altered));
        assert!(rejected_single(&page, "other", &hash, "request_stopped").is_none());
        assert!(rejected_single(&page, "ours", &hash, "local_model_unavailable").is_none());
        #[cfg(feature = "fusion-preview")]
        {
            let mut pair = page.clone();
            pair[5].event.data["providerErrorCode"] = "local_model_unavailable".into();
            let mut notice = page.clone();
            for n in [0, 6] {
                notice[n].event.data["fusionId"] = "second".into();
                notice[n].event.data["turnId"] = "second-turn".into();
            }
            notice[1].event.data = json!({"clientTurnId":"next","content":"notice"});
            pair.extend(notice);
            let notice_hash = crate::wire::digest("notice");
            let matches_pair =
                |p: &[_]| rejected_pair(p, "ours", &hash, "next", &notice_hash).is_some();
            assert!(matches_pair(&pair));
            for i in [3, 7, 10] {
                let mut other = pair.clone();
                other.insert(i, row("tool.execution_start", json!({})));
                assert!(!matches_pair(&other));
            }
            assert!(rejected_pair(&pair, "ours", &hash, "wrong", &notice_hash).is_none());
            assert!(rejected_pair(&pair, "ours", &hash, "next", &hash).is_none());
            pair[6].event.data["requestCount"] = 1.into();
            assert!(!matches_pair(&pair));

            let solo_target = json!({"modelId":"gpt-test","pattern":"solo","steps":[{"role":"generation","modelId":"gpt-test"}]});
            let mut solo = page.clone();
            solo[0].event.data["primaryModel"] = "first-model".into();
            solo[0].event.data["escalation"] = json!({"available":true,"target":solo_target});
            solo[5].event.data["providerErrorCode"] = "local_model_unavailable".into();
            solo[6].event.data["finalSourceModel"] = "first-model".into();
            solo.push(row(
                "session.escalated",
                json!({"fromModel":"first-model","target":solo_target}),
            ));
            let mut second = page.clone();
            for n in [0, 6] {
                second[n].event.data["fusionId"] = "next".into();
                second[n].event.data["turnId"] = "next-turn".into();
            }
            second[1].event.data = json!({"messageId":"sent"});
            second[5].event.data["originatingMessageId"] = "sent".into();
            second.insert(
                1,
                row(
                    "session.auto_mode_resolved",
                    json!({"chosenModel":"gpt-test"}),
                ),
            );
            solo.extend(second);
            for n in 0..solo.len() {
                solo[n].event.id = format!("row-{n}");
                if n > 0 {
                    solo[n].event.parent_id = Some(solo[n - 1].event.id.clone());
                }
            }
            let accepted =
                |p: &[_]| rejected_escalation(p, "ours", &hash, "sent", "next") == Some("row-1");
            assert!(accepted(&solo));
            for (i, key, value) in [
                (6, "requestCount", json!(1)),
                (7, "target", Value::Null),
                (9, "chosenModel", json!("different")),
                (10, "messageId", json!("other")),
                (14, "originatingMessageId", json!("other")),
                (14, "providerErrorCode", json!("unknown")),
                (15, "requestCount", json!(1)),
                (15, "turnId", json!("other")),
            ] {
                let mut changed = solo.clone();
                changed[i].event.data[key] = value;
                assert!(!accepted(&changed), "{key}");
            }
            solo.insert(12, row("tool.execution_start", json!({})));
            assert!(!accepted(&solo));

            let mut escalation = page.clone();
            let target = json!({"modelId":"primary","pattern":"cascade"});
            escalation[0].event.data["escalation"] = json!({"available":true,"target":target});
            escalation[5].event.data["providerErrorCode"] = "local_model_unavailable".into();
            let phase = |kind: &str| {
                json!({"phaseId":kind,"fusionId":"next","phaseKind":kind,
                "role":"solver","conversationScope":"root","model":kind,"status":"failed",
                "reason":"model_call","usage":{"requestCount":0}})
            };
            let mut primary = phase("primary");
            primary["degradedToPhaseId"] = "repair".into();
            escalation.extend([
                row(
                    "session.escalated",
                    json!({"fromModel":"gpt-test","target":target}),
                ),
                row(
                    "session.fusion_resolved",
                    json!({"fusionId":"next","routeSource":"capi_plan",
                    "pattern":"cascade","primaryModel":"primary","repairModel":"repair"}),
                ),
                row("user.message", json!({"messageId":"dispatched"})),
                row("system.message", json!({})),
                row("assistant.fusion_phase_failed", primary),
                row(
                    "session.fusion_handoff",
                    json!({"fusionId":"next","sourcePhaseId":"primary",
                    "targetPhaseId":"repair","targetModel":"repair"}),
                ),
                row("system.message", json!({})),
                row("assistant.fusion_phase_failed", phase("repair")),
                row(
                    "session.error",
                    json!({"originatingMessageId":"dispatched"}),
                ),
            ]);
            let confirmed =
                |p: &[_]| rejected_escalation(p, "ours", &hash, "dispatched", "next").is_some();
            assert!(confirmed(&escalation));
            let mut manual = escalation.clone();
            manual[6].event.data["outcome"] = "completed".into();
            manual[6].event.data["requestCount"] = 2.into();
            for n in 7..manual.len() {
                manual[n].event.parent_id = Some(manual[n - 1].event.id.clone());
            }
            let review = |p: &[_]| {
                rejected_manual_review(p, "id", "gpt-test", &target, "dispatched", "next")
                    .map(str::to_owned)
            };
            assert_eq!(review(&manual).as_deref(), Some("session.escalated"));
            assert!(!confirmed(&manual));
            assert!(review(&escalation).is_none());
            for (index, key, value) in [
                (6, "fusionId", json!("not-the-offer")),
                (6, "awaitingBackgroundWork", json!(true)),
                (7, "fromModel", json!("not-the-author")),
                (7, "target", json!({"modelId":"foreign"})),
                (9, "messageId", json!("foreign")),
                (11, "usage", json!({"requestCount":1})),
                (14, "usage", json!({"requestCount":1})),
                (15, "originatingMessageId", json!("other")),
            ] {
                let mut changed = manual.clone();
                changed[index].event.data[key] = value;
                assert!(review(&changed).is_none(), "{key}");
            }
            manual.insert(13, row("tool.execution_start", json!({})));
            assert!(review(&manual).is_none());
            for (index, key, value) in [
                (9, "messageId", json!("foreign")),
                (11, "usage", json!({"requestCount":1})),
                (12, "targetPhaseId", json!("other")),
                (14, "fusionId", json!("other")),
                (15, "originatingMessageId", json!("foreign")),
            ] {
                let mut altered = escalation.clone();
                altered[index].event.data[key] = value;
                assert!(!confirmed(&altered));
            }
            escalation.insert(13, row("tool.execution_start", json!({})));
            assert!(!confirmed(&escalation));
        }
    }

    #[test]
    fn crossing_providers_exports_only_visible_text() {
        let mut h = History::default();
        let make = |source: &str| Exchange {
            id: "one".into(),
            prompt: "visible prompt".into(),
            answer: "visible answer".into(),
            source: source.into(),
            model: "demo".into(),
            time: 0,
            incomplete: false,
            interrupted: false,
        };
        h.push(make("chatgpt"), "hidden".into());
        h.agent_owner = Some("internal".into());
        let imported = h.import();
        assert_eq!(imported["events"].as_array().unwrap().len(), 2);
        assert_eq!(imported["events"][1]["data"]["content"], "visible answer");
        assert!(!imported.to_string().contains("hidden"));
        assert!(!imported.to_string().contains("internal"));
        h.push(make("copilot"), "native-only".into());
        let input = h.import()["events"].take();
        assert_eq!(input.as_array().unwrap().len(), 4);
        assert!(!input.to_string().contains("native-only"));
        assert!(!input.to_string().contains("internal"));
        assert!(!input.to_string().contains("hidden"));
    }
}
