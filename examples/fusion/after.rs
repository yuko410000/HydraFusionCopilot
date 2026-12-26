//! Send one availability message in the same SDK session after a real
//! request for conditional repair was blocked. Only a new v2 route whose
//! prompt is exactly the status may leave this handler. No further model calls.
use super::{Observe, REPAIR, UNAVAILABLE, label, stamp, stop_response};
use anyhow::{Result, ensure};
use copilot_sdk::{
    CopilotHttpRequest, CopilotHttpResponse, CopilotRequestError, MessageOptions,
    copilot_request_handler::forward_http, session::Session,
};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    time::Duration,
};

#[derive(Default)]
pub struct Status {
    alternatives: BTreeSet<String>,
    escalate: bool,
    review: bool,
    pub blocked_repair: AtomicBool,
    active: AtomicBool,
    attempts: AtomicUsize,
    received: AtomicBool,
    denied: AtomicUsize,
}

fn status_exact(v: &Value, sample: &str, message: &str) -> bool {
    if v["prompt"] != message || v["fusion_mode"] != "hydrafusion" || v["plan_version"] != "2" {
        return false;
    }
    match v.as_object().map(|o| o.len()) {
        Some(3) => true,
        // Native follow-ups include the original synthetic question and
        // the previous model. Reject any other history or extra metadata.
        Some(5) => {
            v["previous_turn"]
                == serde_json::json!({"model_id":super::DRAFT,"reasoning_effort":"medium"})
                && v["previous_user_messages"] == serde_json::json!([sample])
                && !sample.is_empty()
        }
        _ => false,
    }
}

impl Status {
    pub fn new<'a>(mode: Option<&str>, catalog: impl Iterator<Item = &'a str>) -> Result<Self> {
        let Some(mode) = mode else {
            return Ok(Self::default());
        };
        if mode == "review" {
            return Ok(Self {
                review: true,
                ..Self::default()
            });
        }
        let alternatives = catalog
            .filter(|id| {
                label(id) != "-"
                    && id.starts_with("gpt-")
                    && !matches!(*id, super::DRAFT | super::JUDGE)
                    && (mode == "others" || id.ends_with("-astra"))
            })
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        ensure!(!alternatives.is_empty(), "no replacement candidates");
        Ok(Self {
            alternatives,
            escalate: mode == "escalate",
            ..Default::default()
        })
    }
    fn message(&self) -> String {
        if self.review {
            return format!(
                "{UNAVAILABLE} Correct the rejected draft against the original requirements and resolve the review findings. Verify the correction independently for correctness, edge cases and regressions before returning the final answer. Preserve completed work."
            );
        }
        if self.alternatives.is_empty() {
            return UNAVAILABLE.to_owned();
        }
        let list = self
            .alternatives
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{UNAVAILABLE} The available replacement models are {list}. Which one will you use for repair? Choose one from that list and complete the original task using the existing draft and review."
        )
    }
    pub fn active(&self) -> bool {
        self.active.load(SeqCst)
    }
    pub async fn intercept(
        &self,
        obs: &Observe,
        trial: &super::Trial,
        request: CopilotHttpRequest,
        data: &Value,
        is_route: bool,
    ) -> Result<CopilotHttpResponse, CopilotRequestError> {
        if !is_route || request.method != "POST" {
            self.denied.fetch_add(1, SeqCst);
            if obs.stages.as_ref().is_some_and(|stages| stages.fixture())
                && request.method == "POST"
                && data["input"].is_array()
            {
                let input = data["input"].to_string();
                println!(
                    "blocked fixture follow-up: status={} original task={} draft marker={} judge marker={}",
                    input.contains(&self.message()),
                    input.contains(&trial.sample),
                    input.contains("sample_clamp_v1"),
                    input.contains("reversed bounds case")
                );
            }
            return Ok(stop_response(None));
        }
        let first = self.attempts.fetch_add(1, SeqCst) == 0;
        let message = self.message();
        super::request::inspect(&request, Some(data), &message);
        let exact = status_exact(data, &trial.sample, &message)
            && !request.headers.contains_key("content-encoding");
        println!("after repair: exact notification={exact} first route={first}");
        if !first || !exact {
            return Ok(stop_response(None));
        }
        obs.routes.request(&request.body, data);
        let result = forward_http(request).await?;
        println!("after repair: routing endpoint HTTP {}", result.status);
        let success = result.status == 200;
        let pool = &trial.allowed | &self.alternatives;
        let response = obs.routes.inspect(result, &pool).await?;
        self.received.store(success, SeqCst);
        Ok(response)
    }

    pub async fn notify(
        &self,
        obs: &Observe,
        session: &Session,
        prior: &BTreeSet<String>,
    ) -> Result<()> {
        let stages = obs.stages.as_ref().expect("review stages");
        ensure!(
            stages.denial_confirmed()
                && self.blocked_repair.load(SeqCst)
                && !obs.github_inference
                && prior.len() == 1
                && obs.mismatched.load(SeqCst) == 0
                && !self.active.swap(true, SeqCst),
            "repair not confirmed"
        );
        let mut rx = session.subscribe();
        *obs.session.lock() = Some(session.id().to_string());
        println!(
            "after repair: notification in SDK session={}",
            stamp(session.id().as_str())
        );
        println!("after repair: replacements={:?}", self.alternatives);
        if self.escalate {
            let result = tokio::time::timeout(
                Duration::from_secs(20),
                session.rpc().escalate(copilot_sdk::rpc::EscalateRequest {
                    user_message: Some(self.message()),
                }),
            )
            .await;
            match result {
                Ok(Ok(r)) => {
                    println!(
                        "native escalation accepted=true from={} target={} offered={} dispatched={}",
                        label(&r.from_model),
                        label(&r.target.model_id),
                        self.alternatives.contains(&r.target.model_id),
                        r.message_id.is_some()
                    );
                    let _ = session.abort().await;
                }
                Ok(Err(err)) => {
                    let detail = err.to_string().to_ascii_lowercase();
                    let tags: Vec<_> = [
                        "not available",
                        "unavailable",
                        "non_solo_pattern",
                        "not eligible",
                        "no escalation",
                        "no eligible",
                        "ceiling",
                        "unsupported",
                        "no active",
                        "cannot escalate",
                        "not supported",
                        "no target",
                    ]
                    .into_iter()
                    .filter(|tag| detail.contains(tag))
                    .collect();
                    println!("native escalation accepted=false tags={tags:?}");
                }
                Err(_) => {
                    *obs.session.lock() = None;
                    anyhow::bail!("native escalation timeout")
                }
            }
            *obs.session.lock() = None;
            println!(
                "native escalation route attempts={} observed failure, no model executed",
                self.attempts.load(SeqCst)
            );
            return Ok(());
        }
        let sent = session
            .send_and_wait(
                MessageOptions::new(self.message()).with_wait_timeout(Duration::from_secs(40)),
            )
            .await;
        *obs.session.lock() = None;
        if sent.is_err() {
            let _ = session.abort().await;
        }
        let mut fresh = BTreeSet::new();
        let mut from_route = false;
        while let Ok(Ok(e)) = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
            if !e.event_type.contains("fusion") {
                continue;
            }
            if let Some(id) = e.data["fusionId"].as_str() {
                fresh.insert(stamp(id));
            }
            if e.event_type == "session.fusion_resolved" {
                let v = &e.data;
                println!(
                    "after repair: escalation available={} target model={} pattern={}",
                    v["escalation"]["available"] == true,
                    super::tag(&v["escalation"]["target"]["modelId"]),
                    super::tag(&v["escalation"]["target"]["pattern"])
                );
                from_route = v["routeSource"] == "capi_plan"
                    && v["fusionId"].as_str().is_some_and(|id| !id.is_empty());
                println!(
                    "after repair: offered primary={} offered repair={}",
                    self.alternatives.contains(super::tag(&v["primaryModel"])),
                    self.alternatives.contains(super::tag(&v["repairModel"]))
                );
                println!(
                    "after repair: source={} pattern={} primary={} judge={} immediate repair={} Claude scheduled immediately={}",
                    super::tag(&v["routeSource"]),
                    super::tag(&v["pattern"]),
                    super::tag(&v["primaryModel"]),
                    super::tag(&v["judgeModel"]),
                    super::tag(&v["repairModel"]),
                    v["repairModel"] == REPAIR
                );
            } else if matches!(
                e.event_type.as_str(),
                "session.fusion_route_failed" | "session.fusion_route_started"
            ) {
                println!("after repair: {}", label(&e.event_type));
            }
        }
        println!(
            "after repair: route attempts={} status acknowledged by HTTP={} denied follow-on requests={} fusion fingerprints={fresh:?}",
            self.attempts.load(SeqCst),
            self.received.load(SeqCst),
            self.denied.load(SeqCst)
        );
        ensure!(
            obs.mismatched.load(SeqCst) == 0 && fresh.is_disjoint(prior) && fresh.len() <= 1,
            "session attribution failed"
        );
        ensure!(self.received.load(SeqCst), "no status route received");
        ensure!(
            from_route && fresh.len() == 1 && self.attempts.load(SeqCst) == 1,
            "unconfirmed follow-up route"
        );
        println!("availability notice routed as a new turn; no repair was executed");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn status_only(v: &Value, sample: &str) -> bool {
        status_exact(v, sample, UNAVAILABLE)
    }
    #[test]
    fn review_requests_a_fresh_check_without_relaying_judge_output_or_task() {
        let m = Status::new(Some("review"), ["gpt-no"].into_iter())
            .unwrap()
            .message();
        assert!(m.starts_with(UNAVAILABLE) && m.contains("independently") && !m.contains("gpt-"));
        assert!(!m.contains("sample_clamp") && !m.contains("reversed bounds"));
    }
    #[test]
    fn offer_is_a_fresh_question_with_only_eligible_alternatives() {
        let catalog = [
            super::super::DRAFT,
            super::super::JUDGE,
            "gpt-6-astra",
            "gpt-6.3-astra",
            "gpt-6.1-terra",
            "gemini-a",
            "claude-other",
            "gpt-over ride",
        ];
        let status = Status::new(Some("astra"), catalog.into_iter()).unwrap();
        let msg = status.message();
        assert!(msg.starts_with(UNAVAILABLE) && msg.contains("gpt-6-astra, gpt-6.3-astra"));
        for bad in [
            super::super::DRAFT,
            super::super::JUDGE,
            "gpt-6.1-terra",
            "gemini-a",
            "claude-other",
            "gpt-over ride",
        ] {
            assert!(!msg.contains(bad))
        }
        let mut v = json!({"prompt":msg,"plan_version":"2","fusion_mode":"hydrafusion"});
        assert!(status_exact(&v, "question", &msg));
        assert!(!status_only(&v, "question"));
        v["draft"] = json!("other");
        assert!(!status_exact(&v, "question", &msg));
        assert_eq!(Status::default().message(), UNAVAILABLE);
        assert!(Status::new(Some("astra"), ["gpt-xyz"].into_iter()).is_err());
    }
    #[test]
    fn status_route_never_includes_draft_verdict_history_or_reasons() {
        let exact = json!({"prompt":UNAVAILABLE, "plan_version":"2", "fusion_mode":"hydrafusion"});
        assert!(status_only(&exact, "test"));
        let mut followup = exact.clone();
        followup["previous_turn"] =
            json!({"model_id":super::super::DRAFT,"reasoning_effort":"medium"});
        followup["previous_user_messages"] = json!(["test"]);
        assert!(status_only(&followup, "test"));
        assert!(!status_only(&followup, "different"));
        for history in [
            json!([]),
            json!(["test", "extra"]),
            json!(["test draft"]),
            json!(["reject"]),
        ] {
            let mut bad = followup.clone();
            bad["previous_user_messages"] = history;
            assert!(!status_only(&bad, "test"));
        }
        followup["previous_turn"]["error"] = json!("details");
        assert!(!status_only(&followup, "test"));
        for key in [
            "prompt",
            "model",
            "history",
            "reason",
            "review",
            "plan_version",
            "fusion_mode",
        ] {
            let mut v = exact.clone();
            v[key] = json!("unrelated");
            assert!(!status_only(&v, "test"));
        }
    }
}
