//! One synthetic turn only. Let the SDK decide the role, model, handoff and
//! answer. No routing response is rewritten and no provider gets another's headers.
use super::{DRAFT, JUDGE, tag};
use anyhow::{Context, Result, bail, ensure};
use copilot_codex_cli::{
    auth,
    catalog::Model,
    plan::Plan,
    probe_stage,
    router::{Inference, Router, StreamBody},
    storage,
};
use copilot_sdk::{CopilotHttpRequest, CopilotHttpResponse, CopilotRequestContext};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};
use tokio::sync::watch;

#[derive(Default)]
struct Gate {
    review_only: bool,
    completed: BTreeSet<String>,
    verdict: Option<Verdict>,
    repair_unavailable: bool,
    repair_id: Option<String>,
    repair_ack: bool,
    draft: Option<String>,
    handoff: bool,
    allowed: BTreeSet<String>,
    fusion_id: Option<String>,
    active: BTreeMap<String, String>,
    used: BTreeSet<String>,
    invocations: BTreeSet<String>,
    admitted: BTreeSet<String>,
    closed: bool,
    confirmed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Accept,
    Reject,
}

// Only compare the SDK's public, completed answer. No prompt or response
// text is logged. The judge can receive the draft in a nested JSON string.
fn includes(input: &Value, text: &str) -> bool {
    fn search(value: &Value, plain: &str, encoded: &str) -> bool {
        match value {
            Value::String(v) => v.contains(plain) || v.contains(encoded),
            Value::Array(a) => a.iter().any(|v| search(v, plain, encoded)),
            Value::Object(o) => o.values().any(|v| search(v, plain, encoded)),
            _ => false,
        }
    }
    let encoded = Value::String(text.to_owned()).to_string();
    !text.is_empty() && search(input, text, &encoded[1..encoded.len() - 1])
}

impl Gate {
    fn reviewed_pair(&self) -> bool {
        self.completed.len() >= 2 && self.verdict.is_some() && (!self.review_only || self.handoff)
    }

    fn verify_input(&mut self, model: &str, input: &Value, sample: &str) -> Result<()> {
        if !self.review_only {
            return Ok(());
        }
        match model {
            DRAFT => ensure!(includes(input, sample), "expected the fixed task"),
            JUDGE => {
                let draft = self.draft.take().context("missing completed draft")?;
                self.handoff = includes(input, &draft);
                println!("verified draft handoff={}", self.handoff);
                ensure!(self.handoff, "draft mismatch");
            }
            _ => bail!("unapproved stage"),
        }
        Ok(())
    }

    fn observe(&mut self, kind: &str, v: &Value) {
        if self.closed {
            if kind == "assistant.fusion_phase_failed"
                && self.repair_unavailable
                && self.repair_id.is_some()
                && self.fusion_id.as_deref() == v["fusionId"].as_str()
                && self.repair_id.as_deref() == v["phaseId"].as_str()
                && v["model"] == super::REPAIR
                && v["phaseKind"] == "repair"
            {
                let detail = v["errorMessage"].as_str().unwrap_or_default();
                self.repair_ack = detail.contains(super::UNAVAILABLE)
                    || (detail.contains(super::REPAIR)
                        && detail.contains("local_model_unavailable"));
            }
            return;
        }
        let id = v["fusionId"].as_str().filter(|s| !s.is_empty());
        let phase = v["phaseId"].as_str().filter(|s| !s.is_empty());
        match kind {
            "session.error" | "session.fusion_route_failed" => self.closed = true,
            "session.fusion_resolved" => {
                let valid = if self.review_only {
                    v["routeSource"] == "capi_plan"
                        && v["pattern"] == "cascade"
                        && v["primaryModel"] == DRAFT
                        && v["judgeModel"] == JUDGE
                        && (v["repairModel"].is_null() || v["repairModel"] == "claude-opus-5.5")
                } else {
                    super::route::resolved(v, &self.allowed)
                };
                if self.fusion_id.is_some() || id.is_none() || !valid {
                    self.closed = true;
                    return;
                }
                self.fusion_id = id.map(str::to_owned);
                // Phase-free Single only emits the resolved primary model.
                if v["pattern"] == "single" {
                    self.active
                        .insert("single".to_owned(), tag(&v["primaryModel"]).to_owned());
                }
            }
            _ if id.is_none() || self.fusion_id.as_deref() != id => (),
            "assistant.fusion_phase_started" => {
                if self.review_only
                    && self.verdict == Some(Verdict::Reject)
                    && v["phaseKind"] == "repair"
                    && v["model"] == "claude-opus-5.5"
                {
                    self.repair_id = phase.map(str::to_owned);
                    self.repair_unavailable = true;
                    self.closed = true;
                    return;
                }
                if !self.allowed.contains(tag(&v["model"]))
                    || (self.review_only
                        && !match (tag(&v["phaseKind"]), tag(&v["model"])) {
                            ("primary", DRAFT) => self.used.is_empty() && self.active.is_empty(),
                            ("judge", JUDGE) => {
                                self.completed.contains(DRAFT)
                                    && self.draft.is_some()
                                    && self.used.len() == 1
                                    && self.active.is_empty()
                            }
                            _ => false,
                        })
                {
                    self.closed = true;
                    return;
                }
                if let Some(phase) = phase {
                    self.active
                        .insert(phase.to_owned(), tag(&v["model"]).to_owned());
                }
            }
            "assistant.fusion_phase_failed" => self.closed = true,
            "assistant.fusion_phase_completed" => {
                if let Some(phase) = phase {
                    if let Some(model) = self.active.remove(phase)
                        && model == v["model"]
                        && self.used.contains(phase)
                        && v["status"] == "succeeded"
                    {
                        if self.review_only && model == DRAFT && v["phaseKind"] == "primary" {
                            self.draft = v["content"]
                                .as_str()
                                .map(str::trim)
                                .filter(|text| text.len() >= 12)
                                .map(str::to_owned);
                        }
                        self.completed.insert(model);
                        if matches!(tag(&v["phaseKind"]), "judge" | "critic") {
                            self.verdict = match tag(&v["verdict"]) {
                                "accept" => Some(Verdict::Accept),
                                "reject" => Some(Verdict::Reject),
                                _ => None,
                            };
                        }
                    }
                    println!(
                        "phase={} status={} verdict={}",
                        tag(&v["phaseKind"]),
                        tag(&v["status"]),
                        tag(&v["verdict"])
                    );
                }
            }
            "session.fusion_completed" => {
                self.closed = true;
                let last = tag(&v["finalSourceModel"]);
                self.confirmed = v["outcome"] == "completed"
                    && v["requestCount"].as_u64() == Some(self.used.len() as u64)
                    && self.admitted.contains(last)
                    && v["degradedReason"].is_null()
                    && (!self.review_only
                        || (last == DRAFT
                            && self.reviewed_pair()
                            && self.verdict == Some(Verdict::Accept)));
                println!(
                    "native outcome={} final={} requests={} input={} cached={} output={} degraded={}",
                    tag(&v["outcome"]),
                    last,
                    v["requestCount"].as_u64().unwrap_or(0),
                    v["inputTokens"].as_u64().unwrap_or(0),
                    v["cachedTokens"].as_u64().unwrap_or(0),
                    v["outputTokens"].as_u64().unwrap_or(0),
                    tag(&v["degradedReason"])
                );
            }
            _ => (),
        }
    }
    fn claim(&mut self, model: &str, invocation: &str) -> Result<bool> {
        ensure!(!self.closed && !invocation.is_empty() && !self.invocations.contains(invocation));
        if let Some((id, _)) = self
            .active
            .iter()
            .find(|(id, m)| m.as_str() == model && !self.used.contains(*id))
        {
            self.used.insert(id.clone());
            self.invocations.insert(invocation.to_owned());
            self.admitted.insert(model.to_owned());
            return Ok(true);
        }
        Ok(false)
    }
}

pub struct Stages {
    router: Arc<Router>,
    models: Vec<Model>,
    gate: watch::Sender<Gate>,
    real: bool,
}
impl Stages {
    pub fn new(models: Vec<Model>, mode: &str, cap: u8) -> Result<Self> {
        ensure!((1..=3).contains(&cap));
        let review_only = matches!(
            mode,
            "review-fixture" | "review-rejected-fixture" | "review-chatgpt"
        );
        if review_only {
            ensure!(cap == 2 && models.len() == 2);
            for (id, effort) in [(DRAFT, "medium"), (JUDGE, "high")] {
                models
                    .iter()
                    .find(|m| m.slug == id)
                    .context("missing model")?
                    .profile("auto", effort)?;
            }
        }
        let (account, source): (String, Arc<dyn Inference>) = match mode {
            "chatgpt" | "review-chatgpt" => {
                let net = auth::client()?;
                let plan = Plan::new(
                    auth::Auth::new(&storage::home()?, "default", net.clone())?,
                    net,
                )?;
                (plan.account().to_owned(), Arc::new(plan))
            }
            "fixture" | "review-fixture" | "review-rejected-fixture" => (
                "fixture".to_owned(),
                Arc::new(Fixture {
                    reject: mode == "review-rejected-fixture",
                }),
            ),
            _ => bail!("unsupported mode"),
        };
        let allowed = models.iter().map(|m| m.slug.clone()).collect();
        Ok(Self {
            models,
            router: Arc::new(Router::new(&account, Some(source), usize::from(cap))),
            gate: watch::channel(Gate {
                allowed,
                review_only,
                ..Default::default()
            })
            .0,
            real: matches!(mode, "chatgpt" | "review-chatgpt"),
        })
    }
    pub fn review_only(&self) -> bool {
        self.gate.borrow().review_only
    }
    pub fn fixture(&self) -> bool {
        !self.real
    }
    pub fn denial_confirmed(&self) -> bool {
        let g = self.gate.borrow();
        g.review_only
            && g.reviewed_pair()
            && g.verdict == Some(Verdict::Reject)
            && g.repair_ack
            && !g.confirmed
            && self.router.counts().0 == 2
    }
    pub fn observe(&self, kind: &str, v: &Value) {
        if kind.contains("fusion") || kind == "session.error" {
            self.gate.send_modify(|g| g.observe(kind, v));
        }
    }
    pub fn proven(&self) -> Result<bool> {
        let n = self.router.counts().0;
        let g = self.gate.borrow();
        println!(
            "{} submissions={n} final_model_confirmed={}",
            if self.real { "subscription" } else { "fixture" },
            g.confirmed
        );
        println!(
            "distinct completed models={} independent review={} native completion={}",
            g.completed.len(),
            g.reviewed_pair(),
            g.confirmed
        );
        ensure!(!g.repair_unavailable, "conditional repair unavailable");
        Ok(n > 0 && g.confirmed && (!g.review_only || (n == 2 && g.reviewed_pair())))
    }
    async fn claim(&self, model: &str, invocation: &str) -> Result<()> {
        // SDK event delivery and the HTTP callback are concurrent. Neither
        // a stale fallback nor an unannounced request can spend plan credits.
        let mut rx = self.gate.subscribe();
        loop {
            let mut claim = Ok(false);
            self.gate.send_if_modified(|g| {
                claim = g.claim(model, invocation);
                false
            });
            if claim? {
                return Ok(());
            }
            rx.changed().await?;
        }
    }
    pub async fn send(
        &self,
        mut request: CopilotHttpRequest,
        ctx: &CopilotRequestContext,
        data: &Value,
        sample: &str,
    ) -> Result<CopilotHttpResponse> {
        let id = tag(&data["model"]);
        let model = self
            .models
            .iter()
            .find(|m| m.slug == id && m.tools && id.starts_with("gpt-"))
            .context("model")?;
        let effort = data["reasoning"]["effort"].as_str().unwrap_or("auto");
        let invocation = ctx
            .agent_invocation_id
            .as_deref()
            .context("missing invocation")?;
        let tools = data["tools"].as_array().map_or(0, Vec::len);
        println!(
            "candidate model={id} stream={} effort={} tools={tools} protocol={}",
            data["stream"] == true,
            super::label(effort),
            super::label(ctx.interaction_type.as_deref().unwrap_or_default())
        );
        ensure!(tools == 0 && ctx.parent_agent_id.is_none());
        if self.review_only() {
            ensure!(matches!((id, effort), (DRAFT, "medium") | (JUDGE, "high")));
        }
        let buffered = data["stream"] != true;
        if buffered {
            ensure!(data["stream"].is_null() || data["stream"] == false);
            let mut stream = data.clone();
            stream["stream"] = json!(true);
            request.body = serde_json::to_vec(&stream)?;
        }
        let mut profile = model.profile("auto", effort)?;
        profile.vision = false;
        tokio::time::timeout(Duration::from_secs(3), self.claim(id, invocation)).await??;
        let mut checked = Ok(());
        self.gate
            .send_modify(|g| checked = g.verify_input(id, &data["input"], sample));
        checked?;
        ensure!(!ctx.cancel.is_cancelled() && !request.cancel.is_cancelled());
        println!(
            "approved {} model={id}",
            if self.real { "subscription" } else { "fixture" }
        );
        let response = probe_stage(self.router.clone(), &profile, request, ctx).await?;
        println!(
            "stage status={} submissions={}",
            response.status,
            self.router.counts().0
        );
        if buffered && response.status == 200 {
            complete_json(response).await
        } else {
            Ok(response)
        }
    }
}

/// The native judge expects a non-streaming Responses envelope. Our
/// subscription adapter emits one validated SSE event in each chunk.
async fn complete_json(mut response: CopilotHttpResponse) -> Result<CopilotHttpResponse> {
    use futures::StreamExt;
    while let Some(frame) = response.body.next().await {
        let bytes = frame?;
        let s = std::str::from_utf8(&bytes)?;
        if !s.starts_with("event: response.completed\n") {
            continue;
        }
        let data = s
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .collect::<Vec<_>>()
            .join("\n");
        let mut event: Value = serde_json::from_str(&data)?;
        let result = event["response"].take();
        ensure!(
            event["type"] == "response.completed"
                && result["status"] == "completed"
                && result["output"].is_array()
        );
        let message = bytes::Bytes::from(serde_json::to_vec(&result)?);
        let mut headers = http::HeaderMap::new();
        headers.insert(
            "content-type",
            http::HeaderValue::from_static("application/json"),
        );
        return Ok(CopilotHttpResponse::new(
            200,
            None,
            headers,
            Box::pin(futures::stream::once(async move { Ok(message) })),
        ));
    }
    bail!("missing completed judge response")
}

struct Fixture {
    reject: bool,
}
#[async_trait::async_trait]
impl Inference for Fixture {
    async fn open(&self, request: Value) -> Result<StreamBody> {
        let id = format!("resp_{}", uuid::Uuid::new_v4().simple());
        let mid = format!("msg_{}", uuid::Uuid::new_v4().simple());
        let text = if request["input"].to_string().contains("sample_clamp_v1") {
            if self.reject {
                r#"{"score":1,"rationale":"The reversed bounds case is missing."}"#
            } else {
                r#"{"score":5,"rationale":"Both bounds are covered."}"#
            }
        } else {
            "// sample_clamp_v1\nfunction clamp(x,lo,hi){return Math.max(lo,Math.min(hi,x))}\nclamp(-1,0,1)===0; clamp(2,0,1)===1;"
        };
        let mut item = json!({"id":mid,"type":"message","role":"assistant","phase":"final_answer","status":"in_progress","content":[]});
        let added = json!({"type":"response.output_item.added","output_index":0,"item":item});
        item["status"] = json!("completed");
        item["content"] = json!([{"type":"output_text","text":text,"annotations":[]}]);
        let events = [
            json!({"type":"response.created","response":{"id":id,"object":"response","model":request["model"],"status":"in_progress","output":[]}}),
            added,
            json!({"type":"response.output_text.delta","item_id":mid,"output_index":0,"content_index":0,"delta":text}),
            json!({"type":"response.output_text.done","item_id":mid,"output_index":0,"content_index":0,"text":text}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"id":id,"object":"response","model":request["model"],"status":"completed","output":[item],"usage":{"input_tokens":100,"output_tokens":35,"total_tokens":135}}}),
        ];
        Ok(Box::pin(futures::stream::iter(
            events.into_iter().map(|v| Ok(v.to_string())),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn review_plan() -> Value {
        json!({"fusionId":"turn", "pattern":"cascade","routeSource":"capi_plan",
            "primaryModel": DRAFT, "judgeModel":JUDGE, "repairModel":"claude-opus-5.5"})
    }
    fn review_gate(plan: &Value) -> Gate {
        let mut gate = Gate {
            review_only: true,
            allowed: BTreeSet::from([DRAFT.to_string(), JUDGE.to_string()]),
            ..Default::default()
        };
        gate.observe("session.fusion_resolved", plan);
        gate
    }
    const TEXT: &str = "function clamp() {\n  return \"draft\";\n}";
    fn drafted() -> Gate {
        let mut g = review_gate(&review_plan());
        let mut primary =
            json!({"fusionId":"turn","phaseId":"p","phaseKind":"primary","model":DRAFT});
        g.observe("assistant.fusion_phase_started", &primary);
        assert!(g.claim(DRAFT, "a").unwrap());
        g.verify_input(DRAFT, &json!(["fixed task"]), "fixed task")
            .unwrap();
        primary["content"] = json!(TEXT);
        primary["status"] = json!("succeeded");
        g.observe("assistant.fusion_phase_completed", &primary);
        g
    }
    #[test]
    fn review_is_limited_to_the_exact_native_pair_in_order() {
        let plan = review_plan();
        let mut g = review_gate(&plan);
        // The strict mode refuses the conditional repair, even on High.
        assert!(!super::super::route::resolved(&plan, &g.allowed));
        assert!(!g.closed);
        for (field, other) in [
            ("primaryModel", JUDGE),
            ("judgeModel", DRAFT),
            ("repairModel", "claude-other"),
            ("pattern", "single"),
            ("routeSource", "fallback"),
        ] {
            let mut altered = plan.clone();
            altered[field] = json!(other);
            assert!(review_gate(&altered).closed);
        }
        g.observe(
            "assistant.fusion_phase_started",
            &json!({"fusionId":"turn","phaseId":"j","phaseKind":"judge","model":JUDGE}),
        );
        assert!(g.claim(JUDGE, "b").is_err());
        let mut g = drafted();
        g.observe("assistant.fusion_phase_started",&json!({"fusionId":"turn","phaseId":"r","phaseKind":"repair","model":"claude-opus-5.5"}));
        assert!(g.claim("claude-opus-5.5", "c").is_err());
        assert!(g.claim(DRAFT, "d").is_err());
    }
    #[test]
    fn rejected_draft_and_unavailable_repair_do_not_commit_or_fall_back() {
        let mut g = drafted();
        let mut judge = json!({"fusionId":"turn","phaseId":"j","phaseKind":"judge","model":JUDGE});
        g.observe("assistant.fusion_phase_started", &judge);
        assert!(g.claim(JUDGE, "b").unwrap());
        g.verify_input(JUDGE, &json!([{"content": TEXT}]), "fixed task")
            .unwrap();
        judge["status"] = json!("succeeded");
        judge["verdict"] = json!("reject");
        g.observe("assistant.fusion_phase_completed", &judge);
        assert!(g.reviewed_pair());
        assert!(!g.confirmed);
        assert!(!g.repair_ack && !g.repair_unavailable);
        g.observe("assistant.fusion_phase_started",&json!({"fusionId":"turn","phaseId":"r","phaseKind":"repair","model":"claude-opus-5.5"}));
        assert!(g.repair_unavailable);
        assert!(!g.repair_ack);
        let failure = json!({"fusionId":"turn","phaseId":"r","phaseKind":"repair","model":super::super::REPAIR,"errorMessage":super::super::UNAVAILABLE});
        for wrong in ["phaseKind", "phaseId", "fusionId", "model", "errorMessage"] {
            let mut other = failure.clone();
            other[wrong] = json!("unrelated");
            g.observe("assistant.fusion_phase_failed", &other);
            assert!(!g.repair_ack);
        }
        g.observe("assistant.fusion_phase_failed", &failure);
        assert!(g.repair_ack);
        for next in [
            "claude-opus-5.5",
            "gpt-6.1-sol",
            "gpt-6.3-astra",
            DRAFT,
            JUDGE,
        ] {
            assert!(g.claim(next, "c").is_err());
        }
        g.observe("session.fusion_completed",&json!({"fusionId":"turn","finalSourceModel":DRAFT,"outcome":"completed","requestCount":2}));
        assert!(!g.confirmed);
        assert_eq!(g.used.len(), 2);
    }
    #[test]
    fn judge_needs_the_exact_completed_draft_and_a_new_invocation() {
        for body in [
            json!([{"content":[{"text":TEXT}]}]),
            json!([json!({"draft":TEXT}).to_string()]),
        ] {
            let mut g = drafted();
            let mut judge =
                json!({"fusionId":"turn","phaseId":"j","phaseKind":"judge","model":JUDGE});
            g.observe("assistant.fusion_phase_started", &judge);
            assert!(g.claim(JUDGE, "a").is_err());
            assert!(g.claim(JUDGE, "b").unwrap());
            g.verify_input(JUDGE, &body, "fixed task").unwrap();
            assert!(g.handoff);
            assert!(!g.claim(JUDGE, "c").unwrap());
            judge["status"] = json!("succeeded");
            judge["verdict"] = json!("accept");
            g.observe("assistant.fusion_phase_completed", &judge);
            g.observe("session.fusion_completed",&json!({"fusionId":"turn","finalSourceModel":DRAFT,"outcome":"completed","requestCount":2}));
            assert!(g.confirmed && g.reviewed_pair());
            assert!(!g.repair_unavailable && !g.repair_ack);
        }
        let mut missing = drafted();
        assert!(
            missing
                .verify_input(JUDGE, &json!(["function clamp() {"]), "fixed task")
                .is_err()
        );
        assert!(!missing.handoff);
        assert!(!includes(&json!(["unrelated"]), ""));
    }

    #[tokio::test]
    async fn judge_receives_only_a_completed_json_envelope() {
        fn response(events: Vec<&'static str>) -> CopilotHttpResponse {
            let body = futures::stream::iter(
                events
                    .into_iter()
                    .map(|e| Ok(bytes::Bytes::from_static(e.as_bytes()))),
            );
            CopilotHttpResponse::new(200, None, http::HeaderMap::new(), Box::pin(body))
        }
        let delta = "event: response.output_text.delta\ndata: {\"delta\":\"unfinished\"}\n\n";
        let bad = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"failed\",\"output\":[]}}\n\n";
        let good = "event: response.completed\ndata: {\"type\":\"response.completed\",\ndata: \"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\"}],\"id\":\"resp_sample\"}}\n\n";
        assert!(complete_json(response(vec![delta])).await.is_err());
        assert!(complete_json(response(vec![delta, bad])).await.is_err());
        use futures::StreamExt;
        let mut ok = complete_json(response(vec![delta, good])).await.unwrap();
        assert_eq!(ok.headers["content-type"], "application/json");
        let body: Value = serde_json::from_slice(&ok.body.next().await.unwrap().unwrap()).unwrap();
        assert_eq!(body["id"], "resp_sample");
        assert!(ok.body.next().await.is_none());
    }

    fn start(pattern: &str) -> Gate {
        let mut gate = Gate {
            allowed: BTreeSet::from(["gpt-sample".to_string()]),
            ..Default::default()
        };
        gate.observe("session.fusion_resolved",&json!({"fusionId":"turn","pattern":pattern,"routeSource":"capi_plan","primaryModel":"gpt-sample"}));
        gate
    }
    #[test]
    fn phase_free_single_accepts_one_matching_invocation_and_complete_result() {
        let mut gate = start("single");
        assert!(!gate.claim("gpt-wrong", "one").unwrap());
        assert!(gate.claim("gpt-sample", "one").unwrap());
        assert!(gate.claim("gpt-sample", "one").is_err());
        assert!(!gate.claim("gpt-sample", "two").unwrap());
        gate.observe("session.fusion_completed",&json!({"fusionId":"turn","finalSourceModel":"gpt-sample","outcome":"completed","requestCount":1}));
        assert!(gate.confirmed);
        assert!(gate.claim("gpt-sample", "three").is_err());
    }
    #[test]
    fn no_approval_on_foreign_stale_or_failed_phase() {
        let mut gate = start("cascade");
        let mut phase = json!({"fusionId":"other","phaseId":"p","model":"gpt-sample"});
        gate.observe("assistant.fusion_phase_started", &phase);
        assert!(!gate.claim("gpt-sample", "one").unwrap());
        phase["fusionId"] = json!("turn");
        gate.observe("assistant.fusion_phase_started", &phase);
        gate.observe("assistant.fusion_phase_completed", &phase);
        assert!(!gate.claim("gpt-sample", "two").unwrap());
        gate.observe("assistant.fusion_phase_failed", &phase);
        assert!(gate.claim("gpt-sample", "three").is_err());
    }
    #[test]
    fn no_ordinary_fallback_or_degraded_answer_as_success() {
        let mut rejected = Gate::default();
        rejected.observe(
            "session.fusion_route_failed",
            &json!({"fallbackModel":"gpt-sample"}),
        );
        assert!(rejected.claim("gpt-sample", "one").is_err());
        for (model, outcome, requests) in [
            ("gpt-other", "completed", 1),
            ("gpt-sample", "degraded", 1),
            ("gpt-sample", "completed", 2),
        ] {
            let mut gate = start("single");
            assert!(gate.claim("gpt-sample", "one").unwrap());
            gate.observe("session.fusion_completed",&json!({"fusionId":"turn","finalSourceModel":model,"outcome":outcome,"requestCount":requests}));
            assert!(!gate.confirmed);
        }
    }
}
