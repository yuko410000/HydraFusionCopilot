use super::*;
use serde_json::json;

const FIRST: &str = "gpt-draft";
const SECOND: &str = "gpt-review";
const THIRD: &str = "claude-repair";
const TASK: &str = "Check this example.";
const DRAFT: &str = "first line\nsecond line";

fn catalog() -> Vec<Model> {
    let base = crate::support::models().unwrap().remove(0);
    let mut entries = [FIRST, SECOND, "not-eligible", "gpt-untrusted\nnotice"]
        .map(|id| Model {
            slug: id.to_owned(),
            ..base.clone()
        })
        .to_vec();
    entries[1].max_window = entries[1].window;
    advertise(
        &mut entries,
        &json!({"tiers":[
            {"fusionTier":"high","status":{"enabled":true}},
            {"fusionTier":"max","status":{"enabled":false}}
        ]}),
    );
    entries
}

fn route(h: &History, recovery: Option<Recovery>) -> SessionRoute {
    route_for(HIGH, h, recovery)
}

fn route_for(tier: &str, h: &History, recovery: Option<Recovery>) -> SessionRoute {
    let models = catalog();
    let profile = crate::catalog::find(&models, tier)
        .unwrap()
        .profile("auto", "auto")
        .unwrap();
    let text = recovery
        .as_ref()
        .map_or_else(|| TASK.to_owned(), |r| r.notice.clone());
    SessionRoute::new(
        &profile,
        &models,
        &text,
        false,
        h,
        crate::events::channel().0,
        recovery,
    )
    .unwrap()
}

fn request(prompt: &str) -> Value {
    json!({"fusion_mode":"hydrafusion","plan_version":"2","prompt":prompt})
}
fn resolve(r: &SessionRoute, id: &str, pattern: &str) {
    r.begin(&request(
        r.resume.as_ref().map_or(TASK, |v| v.notice.as_str()),
    ))
    .unwrap();
    r.acknowledge(200);
    r.observe(
        "session.fusion_resolved",
        &json!({
            "routeSource":"capi_plan","fusionId":id,"pattern":pattern,
            "primaryModel":FIRST,"judgeModel":SECOND,"repairModel":THIRD
        }),
    );
}
fn finished(id: &str) -> Value {
    json!({"fusionId":id,"outcome":"completed","finalSourceModel":FIRST,"requestCount":1,"pattern":"single"})
}

#[test]
fn catalog_is_opt_in_and_stays_within_shared_capabilities() {
    let models = catalog();
    let f = crate::catalog::find(&models, HIGH).unwrap();
    assert_eq!(f.slug, HIGH);
    assert_eq!(models.len(), 7);
    assert!(models.iter().any(|m| m.slug == REVIEWED));
    assert!(models.iter().any(|m| m.slug == GPT));
    assert!(models.iter().all(|m| m.slug != MAX));
    assert!(!f.vision && f.efforts.is_empty());
    assert!(f.profile("auto", "max").is_err());
    assert_eq!(f.max_window, models[1].window);
    let r = route(&History::default(), None);
    assert_eq!(r.models.len(), 2);
    assert!(!r.models.contains_key("not-eligible"));
    let mut none = models[2..4].to_vec();
    advertise(
        &mut none,
        &json!({"tiers":[{"fusionTier":"high","status":{"enabled":true}}]}),
    );
    assert_eq!(none.len(), 2);
    let mut one = vec![models[0].clone(), models[0].clone()];
    advertise(
        &mut one,
        &json!({"tiers":[{"fusionTier":"high","status":{"enabled":true}}]}),
    );
    assert!(!one.iter().any(|m| m.slug == REVIEWED));
    assert!(matches!(tier(REVIEWED), Some(FusionTier::High)));
}

fn review_only_single(target: Value) -> SessionRoute {
    let r = route_for(REVIEWED, &History::default(), None);
    r.begin(&request(TASK)).unwrap();
    r.acknowledge(200);
    r.observe(
        "session.fusion_resolved",
        &json!({
            "routeSource":"capi_plan","fusionId":"f0","turnId":"t0","pattern":"single",
            "primaryModel":FIRST,"escalation":{"available":true,"target":target}
        }),
    );
    r
}

#[tokio::test]
async fn review_only_refuses_solo_and_unavailable_or_nonindependent_offers() {
    let mut same = review_plan();
    same["steps"][1]["modelId"] = SECOND.into();
    let mut other = review_plan();
    other["steps"][1]["modelId"] = THIRD.into();
    for target in [Value::Null, offer(), same, other] {
        let r = review_only_single(target);
        assert!(r.finish(0).unwrap_err().to_string().contains("Single"));
        assert!(
            r.claim(&json!({"model":FIRST,"input":TASK}), "call")
                .await
                .is_err()
        );
        assert!(r.state.borrow().seen.is_empty());
        assert!(r.recovery(TASK).is_none());
        assert!(r.successor().is_none());
    }
    let r = review_only_single(review_plan());
    let cancel = tokio_util::sync::CancellationToken::new();
    assert!(
        r.hold_single(&json!({"model":SECOND}), &cancel, &cancel)
            .await
    );
    assert!(!r.state.borrow().held);
    assert!(r.finish(0).is_err());
}

#[tokio::test]
async fn review_only_validates_the_judge_before_allowing_a_draft() {
    for judge in [FIRST, THIRD] {
        let r = route_for(REVIEWED, &History::default(), None);
        r.begin(&request(TASK)).unwrap();
        r.acknowledge(200);
        r.observe(
            "session.fusion_resolved",
            &json!({
                "routeSource":"capi_plan","fusionId":"old","turnId":"t0","pattern":"cascade",
                "primaryModel":FIRST,"judgeModel":judge,"repairModel":THIRD
            }),
        );
        r.observe("assistant.fusion_phase_started", &stage("primary", FIRST));
        assert!(
            r.claim(&json!({"model":FIRST,"input":TASK}), "primary")
                .await
                .is_err()
        );
        assert!(r.state.borrow().seen.is_empty());
        assert!(r.finish(0).is_err());
    }
}

#[test]
fn only_known_questions_and_this_sessions_notices_can_leave_for_routing() {
    let mut h = History {
        branch: Some(format!("chatgpt/{HIGH}")),
        native_session: Some("active".into()),
        fusion_notices: vec![digest("previous notice")],
        ..Default::default()
    };
    let r = route(&h, None);
    let mut req = request(TASK);
    req["previous_user_messages"] = json!(["previous notice"]);
    req["previous_turn"] = json!({"model_id":FIRST,"escalated":true});
    for (key, val) in [
        ("prompt", json!("another task")),
        ("file", json!("file body")),
        ("previous_user_messages", json!(["hidden draft"])),
        ("fusion_mode", json!("hydrafusion-max")),
        ("previous_turn", json!({"model_id":FIRST,"text":"private"})),
        ("previous_turn", json!({"model_id":THIRD})),
        (
            "previous_turn",
            json!({"model_id":FIRST,"escalated":"hidden"}),
        ),
    ] {
        let mut modified = req.clone();
        modified[key] = val;
        assert!(r.begin(&modified).is_err());
    }
    r.begin(&req).unwrap();
    assert!(r.begin(&req).is_err());
    h.native_session = None;
    assert!(route(&h, None).begin(&req).is_err());
    assert!(!h.import().to_string().contains("notice"));
}

#[tokio::test]
async fn only_github_plans_can_admit_inference() {
    for (status, source) in [(200, "fallback"), (502, "capi_plan")] {
        let r = route(&History::default(), None);
        r.begin(&request(TASK)).unwrap();
        r.acknowledge(status);
        r.observe(
            "session.fusion_resolved",
            &json!({"fusionId":"1","routeSource":source,
            "pattern":"single","primaryModel":FIRST}),
        );
        assert!(
            r.claim(&json!({"model":FIRST,"input":TASK}), "x")
                .await
                .is_err()
        );
        assert!(r.finish(1).is_err());
    }
    let r = route(&History::default(), None);
    r.observe("session.fusion_route_failed", &json!({}));
    assert!(
        r.claim(&json!({"model":FIRST,"input":TASK}), "x")
            .await
            .is_err()
    );
    assert!(r.recovery(TASK).is_none());
}

#[tokio::test]
async fn no_credit_for_missing_foreign_or_degraded_completion() {
    for (field, value) in [
        ("outcome", json!("failed")),
        ("requestCount", json!(0)),
        ("pattern", json!("cascade")),
        ("finalSourceModel", json!(SECOND)),
        ("degradedReason", json!("ordinary_fallback")),
        ("fusionId", json!("foreign")),
    ] {
        let r = route(&History::default(), None);
        resolve(&r, "one", "single");
        let body = json!({"model":FIRST,"input":TASK});
        let p = r.claim(&body, "a").await.unwrap();
        assert_eq!(p.profile.selected.model, FIRST);
        assert!(r.claim(&body, "a").await.is_err());
        assert!(r.finish(1).is_err());
        let mut done = finished("one");
        done[field] = value;
        r.observe("session.fusion_completed", &done);
        assert!(r.finish(1).is_err());
        assert!(r.recovery(TASK).is_none());
    }
}

fn stage(kind: &str, model: &str) -> Value {
    json!({"fusionId":"old","phaseId":format!("phase-{kind}"),"phaseKind":kind,"model":model,"status":"succeeded"})
}

async fn rejected() -> SessionRoute {
    rejected_with(Value::Null).await
}
async fn rejected_with(output: Value) -> SessionRoute {
    rejected_in(HIGH, output).await
}

#[tokio::test]
async fn reviewed_stops_at_the_designated_repair_without_a_replan() {
    let r = rejected_in(
        REVIEWED,
        json!(r#"{"score":1,"rationale":"needs a correction"}"#),
    )
    .await;
    ack(&r);
    assert!(r.state.borrow().repair_ack);
    assert!(r.finish(2).unwrap_err().to_string().contains(THIRD));
    assert!(r.recovery(TASK).is_none());
    assert!(r.successor().is_none());
    assert!(
        r.claim(&json!({"model":FIRST,"input":TASK}), "later")
            .await
            .is_err()
    );
    assert_eq!(r.state.borrow().seen.len(), 2);
}

async fn rejected_in(tier: &str, output: Value) -> SessionRoute {
    let r = route_for(tier, &History::default(), None);
    resolve(&r, "old", "cascade");
    for (role, model, input) in [("primary", FIRST, TASK), ("judge", SECOND, DRAFT)] {
        let mut event = stage(role, model);
        r.observe("assistant.fusion_phase_started", &event);
        let req = json!({"model":model,"input":input,"tools":[{"type":"function","name":"view"}]});
        let p = r.claim(&req, role).await.unwrap();
        assert_eq!(p.review, role == "judge");
        if p.review {
            assert!(r.claim(&req, "duplicate").await.is_err());
            event["verdict"] = "reject".into();
            event["content"] = output.clone();
        } else {
            event["content"] = DRAFT.into();
        }
        r.observe("assistant.fusion_phase_completed", &event);
    }
    r.observe("assistant.fusion_phase_started", &stage("repair", THIRD));
    assert!(r.recovery(TASK).is_none());
    let denial = r.unavailable(&json!({"model":THIRD})).unwrap();
    assert_eq!(denial.status, 400);
    assert!(r.recovery(TASK).is_none());
    r
}
fn ack(r: &SessionRoute) {
    let mut failure = stage("repair", THIRD);
    failure["errorMessage"] = format!("{THIRD} is unavailable.").into();
    r.observe("assistant.fusion_phase_failed", &failure);
}

#[tokio::test]
async fn a_denied_repair_needs_the_correct_phase_and_not_a_generic_failure() {
    for (field, value) in [
        ("errorMessage", "transport error"),
        ("phaseId", "unrelated"),
        ("phaseKind", "judge"),
        ("model", SECOND),
    ] {
        let r = rejected().await;
        let mut event = stage("repair", THIRD);
        event["errorMessage"] = format!("{THIRD} is unavailable.").into();
        event[field] = value.into();
        r.observe("assistant.fusion_phase_failed", &event);
        assert!(r.recovery(TASK).is_none());
        assert!(r.finish(2).is_err());
    }
}

#[tokio::test]
async fn successor_requires_new_plan_original_prompt_draft_and_notice() {
    let old = rejected().await;
    ack(&old);
    assert!(old.finish(2).is_err());
    assert!(old.recovery("different prompt").is_none());
    let recovery = old.recovery(TASK).unwrap();
    assert!(recovery.notice.contains(FIRST) && recovery.notice.contains(SECOND));
    assert!(!recovery.notice.contains(DRAFT) && !recovery.notice.contains("untrusted"));
    let input = [TASK, DRAFT, &recovery.notice];
    let reused = route(&History::default(), old.recovery(TASK));
    resolve(&reused, "old", "single");
    assert!(
        reused
            .claim(&json!({"model":FIRST,"input":input}), "a")
            .await
            .is_err()
    );

    let next = route(&History::default(), old.recovery(TASK));
    resolve(&next, "new", "single");
    for i in 0..3 {
        let mut partial = input;
        partial[i] = "omitted";
        assert!(
            next.claim(&json!({"model":FIRST,"input":partial}), "a")
                .await
                .is_err()
        );
    }
    let phase = next
        .claim(&json!({"model":FIRST,"input":input}), "a")
        .await
        .unwrap();
    assert!(phase.label.contains("重排"));
    assert!(next.successor().is_none());
    next.observe("session.fusion_completed", &finished("new"));
    next.finish(1).unwrap();
    assert!(next.finish(2).is_err());
    assert!(next.successor().unwrap().contains(FIRST));
    assert!(next.recovery(&recovery.notice).is_none());
}

#[tokio::test]
async fn only_rejected_judge_feedback_reaches_the_successor_via_sdk_context() {
    let detail = "反向边界需要覆盖\n\"lo > hi\"";
    let output = json!({"score":1,"rationale": detail,"unrelated":"PRIVATE_SENTINEL"}).to_string();
    let old = rejected_with(output.into()).await;
    ack(&old);
    let recovery = old.recovery(TASK).unwrap();
    let notice = recovery.notice.clone();
    assert!(!notice.contains(detail) && !notice.contains("PRIVATE_SENTINEL"));
    let next = route(&History::default(), Some(recovery));
    let msg = next.prepare_message(copilot_sdk::MessageOptions::new(&notice));
    assert_eq!(msg.agent_authored, Some(true));
    assert_eq!(msg.prompt, notice);
    let attachment = serde_json::to_value(msg.attachments.unwrap()).unwrap();
    let payload = &attachment[0]["payload"];
    assert_eq!(payload["reviewer"], SECOND);
    assert_eq!(payload["rationale"], detail);
    assert!(!attachment.to_string().contains("PRIVATE_SENTINEL"));
    let mut contaminated = request(&notice);
    contaminated["previous_user_messages"] = json!([TASK, detail]);
    assert!(next.begin(&contaminated).is_err());
    contaminated["previous_user_messages"] = json!([TASK]);
    contaminated["attachments"] = attachment.clone();
    assert!(next.begin(&contaminated).is_err());
    resolve(&next, "fresh", "single");
    for wrong in [
        Value::Null,
        json!({"reviewId":"other","rationale":detail}),
        json!({"reviewId":payload["reviewId"],"rationale":"not the review"}),
    ] {
        assert!(
            next.claim(
                &json!({"model":FIRST,"input":[TASK,DRAFT,notice,wrong]}),
                "x"
            )
            .await
            .is_err()
        );
    }
    let phase = next
        .claim(
            &json!({"model":FIRST,"input":[TASK,DRAFT,notice,payload.to_string()]}),
            "x",
        )
        .await
        .unwrap();
    assert!(phase.label.contains("已带审查意见"));
    let fresh =
        route(&History::default(), None).prepare_message(copilot_sdk::MessageOptions::new(&notice));
    assert!(fresh.attachments.is_none() && fresh.agent_authored.is_none());
}

#[test]
fn context_receipt_authenticates_the_entire_xml_encoded_judge_payload() {
    let body = json!({"rationale":"x => x < 3 && x > 0\n \"a&b\" &gt;"});
    let text = format!("```json\n{body}\n```");
    let review = review::Review::rejected(SECOND, &json!(text)).unwrap();
    let encoded = review
        .payload()
        .to_string()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let wrapped = format!("<payload>{encoded}</payload>");
    assert!(review.present(&json!([{"content":wrapped}])));
    for changed in [
        wrapped.replace(SECOND, FIRST),
        wrapped.replace("&amp;gt;", "&gt;"),
        wrapped.replace("x &lt; 3", "x &lt; 2"),
    ] {
        assert!(!review.present(&json!([changed, body["rationale"]])));
    }
}

#[test]
fn review_never_uses_unstructured_private_or_oversize_fields() {
    for value in [
        json!("unstructured"),
        json!(r#"{"reasoning":"private"}"#),
        json!(r#"{"rationale":"  "}"#),
        json!(r#"{"rationale":1}"#),
        json!(r#"{"rationale":"one","rationale":"two"}"#),
        json!(json!({"rationale":"x".repeat(16 * 1024 + 1)}).to_string()),
    ] {
        assert!(review::Review::rejected(SECOND, &value).is_none());
    }
}

fn offer() -> Value {
    json!({"modelId":FIRST,"pattern":"solo","reasoningEffort":"high","steps":[{"role":"generation","modelId":FIRST,"reasoningEffort":"high"}]})
}
fn review_plan() -> Value {
    json!({"modelId":SECOND,"pattern":"cascade","steps":[
        {"role":"generation","modelId":SECOND},
        {"role":"judge","modelId":FIRST},
        {"role":"repair","modelId":THIRD}
    ]})
}
async fn single_with_offer(target: Value) -> SessionRoute {
    let r = route(&History::default(), None);
    r.begin(&request(TASK)).unwrap();
    r.acknowledge(200);
    r.observe("session.fusion_resolved",&json!({
        "routeSource":"capi_plan","fusionId":"old","turnId":"first","pattern":"single","primaryModel":FIRST,
        "escalation":{"available":true,"target":target}
    }));
    r.claim(&json!({"model":FIRST,"input":TASK}), "one")
        .await
        .unwrap();
    assert!(r.review_offer("sdk", "turn", DRAFT).is_none());
    r.observe("session.fusion_completed", &finished("old"));
    r.finish(1).unwrap();
    r
}

#[tokio::test]
async fn successful_single_can_only_offer_a_genuine_available_multi_model_review() {
    let mut same = review_plan();
    same["steps"][1]["modelId"] = SECOND.into();
    let mut foreign = review_plan();
    foreign["steps"][1]["modelId"] = THIRD.into();
    for t in [offer(), same, foreign, Value::Null] {
        let s = single_with_offer(t).await;
        assert!(s.review_offer("sdk", "turn", DRAFT).is_none());
    }
    let s = single_with_offer(review_plan()).await;
    let mint = || s.review_offer("sdk", "turn", DRAFT).unwrap();
    let mut history = History::default();
    history.push(
        crate::history::Exchange {
            id: "turn".into(),
            prompt: TASK.into(),
            answer: DRAFT.into(),
            model: HIGH.into(),
            time: 0,
            source: "chatgpt".into(),
            incomplete: false,
            interrupted: false,
        },
        "sdk".into(),
    );
    assert!(mint().hint().contains("/escalate"));
    assert!(mint().redeem("other", &history).is_err());
    assert!(s.review_offer("sdk", "turn", " ").is_none());
    for change in 0..6 {
        let mut other = history.clone();
        match change {
            0 => other.visible[0].answer = "mismatch".into(),
            1 => other.visible[0].prompt = "changed".into(),
            2 => other.visible[0].id = "other turn".into(),
            3 => other.visible[0].incomplete = true,
            4 => other.native_session = None,
            _ => other.visible[0].source = "copilot".into(),
        }
        assert!(mint().redeem("sdk", &other).is_err());
    }
    let review = mint().redeem("sdk", &history).unwrap();
    assert!(!review.activity().contains("不可用"));
    assert_eq!(review.upgrade, Some(review_plan()));
    assert!(!review.has_handoff(&json!([TASK])));
    assert!(review.has_handoff(&json!([TASK, DRAFT])));
    assert!(!review.has_handoff(&json!([DRAFT, "/escalate"])));
    let upgrade = route(&history, Some(review));
    assert!(upgrade.begin(&request(TASK)).is_err());
    assert!(upgrade.is_upgrade());
}

fn denied_single(target: Value) -> SessionRoute {
    let r = route(&History::default(), None);
    r.begin(&request(TASK)).unwrap();
    r.acknowledge(200);
    r.observe("session.fusion_resolved",&json!({
        "routeSource":"capi_plan","fusionId":"old","turnId":"first","pattern":"single","primaryModel":THIRD,
        "fallbackModel":"claude-other","escalation":{"available":true,"target":target}
    }));
    assert_eq!(r.unavailable(&json!({"model":THIRD})).unwrap().status, 400);
    r
}
fn denial_event() -> Value {
    json!({"turnId":"ordinary-request","statusCode":400,"providerErrorCode":"local_model_unavailable",
           "message":format!("Request rejected: {THIRD} is unavailable.")})
}
fn failed_single() -> Value {
    json!({"fusionId":"old","turnId":"first","requestCount":0,"outcome":"failed","pattern":"single","finalSourceModel":THIRD})
}

#[test]
fn local_denial_needs_a_correlated_zero_request_failure() {
    for (field, value) in [
        ("fusionId", json!("foreign")),
        ("turnId", json!("another")),
        ("outcome", json!("cancelled")),
        ("requestCount", json!(1)),
        ("finalSourceModel", json!(FIRST)),
    ] {
        let r = denied_single(offer());
        let mut done = failed_single();
        done[field] = value;
        r.observe("session.error", &denial_event());
        r.observe("session.fusion_completed", &done);
        assert!(r.recovery(TASK).is_none());
    }
    for (field, value) in [
        ("statusCode", json!(429)),
        ("providerErrorCode", json!("rate_limit")),
        ("message", json!("some other failure")),
    ] {
        let r = denied_single(offer());
        let mut err = denial_event();
        err[field] = value;
        r.observe("session.fusion_completed", &failed_single());
        r.observe("session.error", &err);
        assert!(r.recovery(TASK).is_none());
    }
}

fn recovery_after_denial(target: Value) -> Recovery {
    let r = denied_single(target);
    assert!(r.recovery(TASK).is_none());
    r.observe("session.error", &denial_event());
    r.observe("session.fusion_completed", &failed_single());
    assert!(r.recovery("another question").is_none());
    r.recovery(TASK).unwrap()
}

#[tokio::test]
async fn escalation_is_a_verified_native_dispatch_with_no_duplicate_send() {
    let r = route(&History::default(), Some(recovery_after_denial(offer())));
    assert!(r.is_upgrade());
    assert!(r.begin(&request(TASK)).is_err());
    r.observe(
        "session.escalated",
        &json!({"fromModel":THIRD,"target":offer()}),
    );
    r.observe(
        "session.fusion_resolved",
        &json!({
            "fusionId":"new","routeSource":"capi_plan","primaryModel":FIRST,"pattern":"single"
        }),
    );
    let body = json!({"model":FIRST,"input":TASK});
    let pending = r.claim(&body, "dispatch");
    tokio::pin!(pending);
    assert!(
        tokio::time::timeout(Duration::from_millis(15), &mut pending)
            .await
            .is_err()
    );
    assert!(r.confirm_dispatch(THIRD, &offer(), Some("new-message")));
    assert!(pending.await.unwrap().label.contains("升级"));
    assert!(r.finish(1).is_err());
    r.observe("session.fusion_completed", &finished("new"));
    r.finish(1).unwrap();
    assert!(r.successor().unwrap().contains("预设升级"));
    assert!(r.recovery(TASK).is_none());
}

#[tokio::test]
async fn upgrade_rejects_mismatched_receipts_targets_and_author() {
    for defect in [
        "from",
        "target",
        "dispatch",
        "source",
        "reused",
        "missing-task",
    ] {
        let r = route(&History::default(), Some(recovery_after_denial(offer())));
        let from = if defect == "from" {
            "wrong-model"
        } else {
            THIRD
        };
        let mut target = offer();
        if defect == "target" {
            target["modelId"] = SECOND.into();
        }
        r.observe(
            "session.escalated",
            &json!({"fromModel":from,"target":target}),
        );
        r.confirm_dispatch(
            THIRD,
            &offer(),
            (defect != "dispatch").then_some("dispatch"),
        );
        r.observe(
            "session.fusion_resolved",
            &json!({
                "fusionId":if defect=="reused"{"old"}else{"new"},
                "routeSource":if defect=="source"{"fallback"}else{"capi_plan"},
                "pattern":"single","primaryModel":FIRST
            }),
        );
        let body = json!({"model":FIRST,"input":if defect=="missing-task"{"unrelated"}else{TASK}});
        assert!(r.claim(&body, "request").await.is_err(), "{defect}");
        assert!(r.finish(1).is_err());
        assert!(r.recovery(TASK).is_none());
    }
}

#[test]
fn a_plan_can_offer_a_conditional_repair_but_not_an_unavailable_judge() {
    let mut target = json!({"modelId":FIRST,"pattern":"cascade","steps":[
        {"role":"draft","modelId":FIRST},
        {"role":"escalation","modelId":SECOND},
        {"role":"repair","modelId":"unavailable-repair"}
    ]});
    let r = recovery_after_denial(target.clone());
    assert!(r.upgrade.is_some());
    target["steps"][1]["modelId"] = THIRD.into();
    for item in [
        target,
        Value::Null,
        json!({"modelId":FIRST,"pattern":"solo","steps":[]}),
    ] {
        let r = recovery_after_denial(item);
        assert!(r.upgrade.is_none());
        assert!(r.notice.contains("unavailable") && !r.notice.contains(TASK));
        let mut req = request(&r.notice);
        req["previous_turn"] = json!({"model_id":THIRD,"reasoning_effort":"medium"});
        let next = route(&History::default(), Some(r));
        let mut hidden = req.clone();
        hidden["previous_turn"]["model_id"] = "unrelated".into();
        assert!(next.begin(&hidden).is_err());
        next.begin(&req).unwrap();
    }
}

#[test]
fn denied_cascade_primary_includes_only_actually_requested_unavailable_models() {
    let r = route(&History::default(), None);
    r.begin(&request(TASK)).unwrap();
    r.acknowledge(200);
    r.observe("session.fusion_resolved",&json!({
        "routeSource":"capi_plan","fusionId":"old","turnId":"first","pattern":"cascade","primaryModel":THIRD,
        "judgeModel":FIRST,"repairModel":"other-blocked","fallbackModel":"never-run"
    }));
    let mut initial = stage("primary", THIRD);
    r.observe("assistant.fusion_phase_started", &initial);
    r.unavailable(&json!({"model":THIRD})).unwrap();
    assert!(r.recovery(TASK).is_none());
    initial["errorMessage"] = format!("{THIRD} is unavailable.").into();
    r.observe("assistant.fusion_phase_failed", &initial);
    assert!(!r.recovery(TASK).unwrap().notice.contains("other-blocked"));
    r.unavailable(&json!({"model":"other-blocked"})).unwrap();
    let next = r.recovery(TASK).unwrap();
    assert!(next.draft.is_none() && next.upgrade.is_none());
    assert!(next.notice.contains("other-blocked") && !next.notice.contains("never-run"));
    assert!(next.has_handoff(&json!([TASK, next.notice])));
    assert!(!next.has_handoff(&json!([next.notice])));
}

fn strict_route(resume: Option<Recovery>) -> SessionRoute {
    let mut models = catalog();
    advertise(
        &mut models,
        &json!({"tiers":[{"fusionTier":"max","status":{"enabled":true}}]}),
    );
    let profile = models
        .iter()
        .find(|m| m.slug == GPT)
        .unwrap()
        .profile("auto", "auto")
        .unwrap();
    SessionRoute::new(
        &profile,
        &models,
        TASK,
        false,
        &History::default(),
        crate::events::channel().0,
        resume,
    )
    .unwrap()
}

fn route_reply(value: Value) -> copilot_sdk::CopilotHttpResponse {
    let bytes = bytes::Bytes::from(value.to_string());
    copilot_sdk::CopilotHttpResponse::new(
        200,
        None,
        http::HeaderMap::new(),
        Box::pin(futures::stream::once(async move { Ok(bytes) })),
    )
}

#[tokio::test]
async fn strict_uses_the_native_other_tier_only_before_any_inference() {
    use futures::StreamExt;
    let high = strict_route(None);
    high.begin(&request(TASK)).unwrap();
    let plan = json!({"steps":[{"role":"draft","model_id":FIRST},{"role":"escalation","model_id":SECOND},{"role":"repair","model_id":THIRD}]});
    let mut reply = high
        .validate_route(route_reply(plan.clone()))
        .await
        .unwrap();
    let original = reply.body.next().await.unwrap().unwrap();
    assert_eq!(original.as_ref(), plan.to_string().as_bytes());
    assert!(high.blocked_plan());
    assert!(
        high.claim(&json!({"model":FIRST,"input":TASK}), "no")
            .await
            .is_err()
    );
    assert!(high.recovery("unrelated task").is_none());
    let recovery = high.recovery(TASK).unwrap();
    assert_eq!(
        recovery.alternate.as_ref().map(|r| &r.turn),
        high.provisional.as_ref()
    );
    assert_eq!(recovery.notice, TASK);
    let max = strict_route(Some(recovery));
    assert!(max.begin(&request(TASK)).is_err());
    let mut req = request(TASK);
    req["fusion_mode"] = "hydrafusion-max".into();
    max.begin(&req).unwrap();
    max.validate_route(route_reply(
        json!({"steps":[{"role":"generation","model_id":FIRST}]}),
    ))
    .await
    .unwrap();
    max.observe("session.fusion_resolved",&json!({"routeSource":"capi_plan","fusionId":"new","primaryModel":FIRST,"fallbackModel":SECOND,"pattern":"single"}));
    max.claim(&json!({"model":FIRST,"input":TASK}), "yes")
        .await
        .unwrap();
    max.observe("session.fusion_completed", &finished("new"));
    max.finish(1).unwrap();
    let notice = max.notice_digest();
    let caption = max.successor().unwrap();
    assert!(notice.is_none() && caption.contains("仅 GPT") && caption.contains("Max"));
    assert!(max.recovery(TASK).is_none());
}
#[tokio::test]
async fn strict_checks_runtime_extras_and_never_cycles_or_retries_transport_errors() {
    for extra in [
        json!({"fallbackModel":"claude-opus-5.5"}),
        json!({"fallbackModel":"gemini-other"}),
        json!({"followUpModel":"gpt-unknown"}),
        json!({"critics":[{"model":THIRD}]}),
        json!({"escalation":{"target":{"modelId":FIRST,"steps":[{"role":"repair","modelId":THIRD}]}}}),
    ] {
        let r = strict_route(None);
        r.begin(&request(TASK)).unwrap();
        r.validate_route(route_reply(json!({"model_id":FIRST})))
            .await
            .unwrap();
        let mut v = json!({"routeSource":"capi_plan","fusionId":"one","primaryModel":FIRST,"pattern":"single"});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        r.observe("session.fusion_resolved", &v);
        assert!(r.blocked_plan());
        let m = strict_route(r.recovery(TASK));
        let mut req = request(TASK);
        req["fusion_mode"] = "hydrafusion-max".into();
        m.begin(&req).unwrap();
        m.validate_route(route_reply(json!({"model_id":THIRD})))
            .await
            .unwrap();
        assert!(m.recovery(TASK).is_none());
        assert!(m.finish(0).is_err());
    }
    let r = strict_route(None);
    r.begin(&request(TASK)).unwrap();
    r.acknowledge(502);
    assert!(r.recovery(TASK).is_none());
    assert!(r.check_models(&json!({"other":"no-model"})).is_err());
    assert!(
        r.check_models(&json!({"model_id":"untrusted value\n"}))
            .is_err()
    );
}
#[test]
fn only_our_empty_denied_attempt_may_be_retracted() {
    use copilot_sdk::types::SessionEventWithMetadata;
    let item = |id: &str, k: &str, d: Value| {
        serde_json::from_value::<SessionEventWithMetadata>(
            json!({"id":id,"type":k,"timestamp":"2026-01-01T01:01:00Z","data":d}),
        )
        .unwrap()
    };
    let mut events = vec![
        item(
            "old",
            "user.message",
            json!({"clientTurnId":"first","content":TASK}),
        ),
        item("done", "assistant.message", json!({"content":"old result"})),
        item(
            "new",
            "user.message",
            json!({"clientTurnId":"retry","content":TASK}),
        ),
        item("err", "session.error", json!({})),
    ];
    let hash = digest(TASK);
    assert_eq!(
        strict::rejected_suffix(&events, "retry", &hash),
        Some("new")
    );
    assert!(strict::rejected_suffix(&events, "first", &hash).is_none());
    assert!(strict::rejected_suffix(&events, "retry", &digest("other")).is_none());
    assert!(strict::rejected_suffix(&events[..3], "retry", &hash).is_none());
    for k in [
        "user.message",
        "assistant.message",
        "tool.execution_start",
        "session.compaction_start",
        "future.event",
    ] {
        events.push(item("later", k, json!({})));
        assert!(strict::rejected_suffix(&events, "retry", &hash).is_none());
        events.pop();
    }
    events[3].event.agent_id = Some("background".into());
    assert!(strict::rejected_suffix(&events, "retry", &hash).is_none());
}

#[tokio::test]
async fn strict_high_only_policy_does_not_request_or_offer_max() {
    let models = catalog();
    let p = crate::catalog::find(&models, GPT)
        .unwrap()
        .profile("auto", "auto")
        .unwrap();
    let r = SessionRoute::new(
        &p,
        &models,
        TASK,
        false,
        &History::default(),
        crate::events::channel().0,
        None,
    )
    .unwrap();
    assert!(r.provisional.is_none());
    r.begin(&request(TASK)).unwrap();
    r.validate_route(route_reply(
        json!({"primary_model":FIRST,"repair_model":THIRD}),
    ))
    .await
    .unwrap();
    assert!(r.blocked_plan() && r.recovery(TASK).is_none() && r.finish(0).is_err());
    let mut max = strict_route(None);
    max.mode = "hydrafusion-max";
    let mut req = request(TASK);
    req["fusion_mode"] = "hydrafusion-max".into();
    max.begin(&req).unwrap();
    max.validate_route(route_reply(json!({"model":THIRD})))
        .await
        .unwrap();
    let retry = max.recovery(TASK).unwrap();
    assert!(retry.activity().contains("请求 High"));
    let high = strict_route(Some(retry));
    assert!(high.begin(&request(TASK)).is_ok());
    high.validate_route(route_reply(json!({"model":THIRD})))
        .await
        .unwrap();
    assert!(high.recovery(TASK).is_none());
}

#[tokio::test]
async fn summaries_cannot_act_as_a_fusion_role_or_run_tools() {
    let mut r = route(&History::default(), None);
    let raw = json!({"model":FIRST,"stream":true,"reasoning":{"effort":"low"}});
    assert!(r.summary(&raw).is_err());
    r.manual_compaction = true;
    assert!(r.begin(&request(TASK)).is_err());
    assert!(r.claim(&raw, "stage").await.is_err());
    assert_eq!(r.summary(&raw).unwrap().selected.model, FIRST);
    r.manual_compaction = false;
    resolve(&r, "one", "single");
    assert!(r.summary(&json!({"model":THIRD})).is_err());
    assert!(
        r.summary(&json!({"model":FIRST,"tools":[{"name":"view"}]}))
            .is_err()
    );
    assert_eq!(r.summary(&raw).unwrap().selected.effort, "low");
    assert!(r.finish(1).is_err());
    r.claim(&raw, "first").await.unwrap();
    r.observe("session.fusion_completed", &finished("one"));
    r.finish(1).unwrap();
    assert!(r.finish(2).is_err());
}
