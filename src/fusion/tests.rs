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
    let models = catalog();
    let profile = models.last().unwrap().profile("auto", "auto").unwrap();
    let text = recovery
        .as_ref()
        .map_or_else(|| TASK.to_owned(), |r| r.notice.clone());
    SessionRoute::new(
        &profile,
        &models,
        &text,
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
    let f = models.last().unwrap();
    assert_eq!(f.slug, HIGH);
    assert_eq!(models.len(), 5);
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
    for (key, val) in [
        ("prompt", json!("another task")),
        ("file", json!("file body")),
        ("previous_user_messages", json!(["hidden draft"])),
        ("fusion_mode", json!("hydrafusion-max")),
        ("previous_turn", json!({"model_id":FIRST,"text":"private"})),
        ("previous_turn", json!({"model_id":THIRD})),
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
    let r = route(&History::default(), None);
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
    assert!(next.successor().unwrap().1.contains(FIRST));
    assert!(next.recovery(&recovery.notice).is_none());
}
