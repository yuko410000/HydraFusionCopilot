//! Observe a complete, size-limited response before Runtime sees its plan.
//! The router response is inspected without altering its model assignments.
use super::{label, names, tag};
use bytes::Bytes;
use copilot_sdk::{CopilotHttpResponse, CopilotRequestError};
use futures::StreamExt;
use serde_json::Value;
use std::{
    collections::BTreeSet,
    sync::atomic::{AtomicUsize, Ordering},
};

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum Refusal {
    /// Reject the whole plan with a local HTTP policy error.
    Policy,
    /// Reject it via the SDK handler's error channel.
    Handler,
}
#[derive(Default)]
pub struct Routes {
    reject: Option<Refusal>,
    requested: AtomicUsize,
    refused: AtomicUsize,
    compatible: AtomicUsize,
    first: parking_lot::Mutex<Option<String>>,
}
impl Routes {
    #[cfg(test)]
    pub fn refused(&self) -> bool {
        self.refused.load(Ordering::SeqCst) > 0
    }
    #[cfg(feature = "fusion-probe")]
    pub fn accepted(&self) -> bool {
        self.compatible.load(Ordering::SeqCst) == 1
    }
    pub fn new(reject: Option<Refusal>) -> Self {
        Self {
            reject,
            ..Default::default()
        }
    }
    pub fn request(&self, bytes: &[u8], data: &Value) {
        let n = self.requested.fetch_add(1, Ordering::SeqCst) + 1;
        let b = data.to_string();
        let ids = names(&b);
        let hash = hydra_fusion_copilot::wire::digest(bytes);
        let same = self.first.lock().get_or_insert_with(|| hash.clone()) == &hash;
        println!(
            "route request={n} raw_body_matches_first={same} GPT ids={} other model ids={}",
            ids.iter().filter(|s| s.starts_with("gpt-")).count(),
            ids.iter().filter(|s| !s.starts_with("gpt-")).count()
        );
    }
    pub fn request_count(&self) -> usize {
        self.requested.load(Ordering::SeqCst)
    }
    pub fn report(&self) {
        let requests = self.request_count();
        println!(
            "forwarded routes={requests} new requests={} rejected plans={} fully compatible replies={}",
            requests.saturating_sub(1),
            self.refused.load(Ordering::SeqCst),
            self.compatible.load(Ordering::SeqCst)
        );
    }
    pub async fn inspect(
        &self,
        mut response: CopilotHttpResponse,
        allowed: &BTreeSet<String>,
    ) -> Result<CopilotHttpResponse, CopilotRequestError> {
        if response.status != 200 {
            return Ok(response);
        }
        let mut bytes = Vec::new();
        while let Some(frame) = response.body.next().await {
            let chunk = frame?;
            if bytes.len().saturating_add(chunk.len()) > 512 * 1024 {
                return Err(CopilotRequestError::message("route response too large"));
            }
            bytes.extend_from_slice(&chunk);
        }
        let summary = serde_json::from_slice::<Value>(&bytes)
            .map(|v| summarize(&v, allowed))
            .unwrap_or_default();
        let compatible = summary.acceptable(allowed);
        if compatible {
            self.compatible.fetch_add(1, Ordering::SeqCst);
        } else if let Some(mode) = self.reject {
            self.refused.fetch_add(1, Ordering::SeqCst);
            println!("rejected whole route before resolution: {mode:?}");
            return match mode {
                Refusal::Handler => Err(CopilotRequestError::message(
                    "Local model policy rejected the Fusion plan",
                )),
                Refusal::Policy => {
                    let mut headers = http::HeaderMap::new();
                    headers.insert(
                        "content-type",
                        http::HeaderValue::from_static("application/json"),
                    );
                    Ok(CopilotHttpResponse::new(
                        422,
                        None,
                        headers,
                        Box::pin(futures::stream::once(async {
                            Ok(Bytes::from_static(br#"{"error":{"code":"local_model_policy","message":"Local model policy rejected the Fusion plan"}}"#))
                        })),
                    ))
                }
            };
        }
        response.body = Box::pin(futures::stream::once(async move { Ok(Bytes::from(bytes)) }));
        Ok(response)
    }
}

#[derive(Default)]
struct Check {
    total: usize,
    outside: usize,
    optional_claude_repair: bool,
}
impl Check {
    fn acceptable(&self, allowed: &BTreeSet<String>) -> bool {
        !allowed.is_empty() && self.total > 0 && self.outside == 0
    }
}
#[cfg(test)]
fn check(root: &Value, allowed: &BTreeSet<String>) -> bool {
    summarize(root, allowed).acceptable(allowed)
}
fn summarize(root: &Value, allowed: &BTreeSet<String>) -> Check {
    let mut stats = Check::default();
    slots(root, false, allowed, &mut stats);
    if allowed.is_empty() {
        println!("route models={} host_allowlist=unset", stats.total);
        return stats;
    }
    println!(
        "route models={} outside={} including optional escalations, Claude repair inside escalation target={}",
        stats.total, stats.outside, stats.optional_claude_repair
    );
    stats
}
fn slots(node: &Value, escalation: bool, allowed: &BTreeSet<String>, stats: &mut Check) {
    match node {
        Value::Array(list) => {
            for v in list {
                slots(v, escalation, allowed, stats);
            }
        }
        Value::Object(obj) => {
            for (field, value) in obj {
                let key = field.to_ascii_lowercase().replace('_', "");
                let nested = escalation || key.contains("escalat");
                if let Some(word) = value.as_str()
                    && (key.ends_with("modelid")
                        || key.ends_with("model")
                        || names(word).contains(word))
                {
                    stats.total += 1;
                    stats.optional_claude_repair |=
                        nested && node["role"] == "repair" && word.starts_with("claude-");
                    let membership = if allowed.is_empty() {
                        "host_allowlist=unset".to_owned()
                    } else {
                        let valid = permitted(word, allowed);
                        stats.outside += usize::from(!valid);
                        format!("allowed={valid}")
                    };
                    println!(
                        "route candidate role={} field={} model={} escalation={nested} {membership}",
                        tag(&node["role"]),
                        label(field),
                        label(word)
                    );
                }
                slots(value, nested, allowed, stats);
            }
        }
        _ => (),
    }
}

// This checks membership for observation. Stage execution separately requires GPT.
fn permitted(model: &str, allowed: &BTreeSet<String>) -> bool {
    (model.starts_with("gpt-") || model.starts_with("gemini-")) && allowed.contains(model)
}
/// Require the Runtime's actual planned models to match the authorized set too.
/// This includes fallback/follow-up models supplied only by the Runtime.
pub fn resolved(v: &Value, allowed: &BTreeSet<String>) -> bool {
    let permits = |value: &Value| value.as_str().is_some_and(|m| permitted(m, allowed));
    if v["routeSource"] != "capi_plan" || !permits(&v["primaryModel"]) {
        return false;
    }
    for key in [
        "judgeModel",
        "repairModel",
        "secondaryModel",
        "fallbackModel",
        "followUpModel",
    ] {
        if !v[key].is_null() && !permits(&v[key]) {
            return false;
        }
    }
    if v["critics"]
        .as_array()
        .is_some_and(|list| list.iter().any(|critic| !permits(&critic["model"])))
    {
        return false;
    }
    let target = &v["escalation"]["target"];
    if !target["modelId"].is_null() && !permits(&target["modelId"]) {
        return false;
    }
    !target["steps"]
        .as_array()
        .is_some_and(|list| list.iter().any(|step| !permits(&step["modelId"])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn allowed() -> BTreeSet<String> {
        BTreeSet::from(["gpt-fake".into()])
    }
    #[test]
    fn unset_allowlist_is_a_reference_not_a_denial_or_admission() {
        let plan = json!({"steps":[{"role":"repair","model_id":"claude-sample"}]});
        let reference = BTreeSet::new();
        let summary = summarize(&plan, &reference);
        assert_eq!((summary.total, summary.outside), (1, 0));
        assert!(!summary.acceptable(&reference));
    }
    #[test]
    fn gemini_can_match_an_observed_plan_but_never_a_gpt_only_plan() {
        let mixed = BTreeSet::from(["gpt-fake".into(), "gemini-sample".into()]);
        let plan = json!({"steps":[{"role":"draft","model_id":"gpt-fake"},{"role":"critic","model_id":"gemini-sample"}]});
        assert!(check(&plan, &mixed));
        assert!(!check(&plan, &allowed()));
    }
    #[test]
    fn single_may_still_name_claude_for_conditional_repair() {
        let plan = json!({"model_id":"gpt-fake","escalation":{"target":{"steps":[
            {"role":"repair","model_id":"claude-opus-5.5"}
        ]}}});
        let check = summarize(&plan, &allowed());
        assert!(check.optional_claude_repair);
        assert!(!check.acceptable(&allowed()));
    }
    #[test]
    fn reject_non_catalog_including_optional_paths_and_unknown_vendors() {
        let valid = json!({"plan":{"steps":[{"model_id":"gpt-fake"}]}});
        assert!(check(&valid, &allowed()));
        for spare in ["gpt-unlisted", "other-vendor", "claude-fake", ""] {
            let mut plan = valid.clone();
            plan["escalation"] = json!({"target":{"steps":[{"modelId":spare}]}});
            assert!(!check(&plan, &allowed()));
        }
        assert!(!check(&json!({}), &allowed()));
    }
    fn reply(body: &[u8]) -> CopilotHttpResponse {
        let chunks = body
            .chunks(5)
            .map(|b| Ok(Bytes::copy_from_slice(b)))
            .collect::<Vec<_>>();
        CopilotHttpResponse::new(
            200,
            None,
            http::HeaderMap::new(),
            Box::pin(futures::stream::iter(chunks)),
        )
    }
    #[tokio::test]
    async fn preserve_accepted_bytes_and_refuse_entire_mixed_plan() {
        let r = Routes::new(Some(Refusal::Policy));
        let good = br#"{ "steps": [{"model_id":"gpt-fake"}] }"#;
        let mut ok = r.inspect(reply(good), &allowed()).await.unwrap();
        assert_eq!(ok.status, 200);
        assert_eq!(ok.body.next().await.unwrap().unwrap().as_ref(), good);
        assert!(ok.body.next().await.is_none());
        let bad = br#"{"steps":[{"model_id":"claude-fake"},{"model_id":"gpt-fake"}]}"#;
        assert_eq!(r.inspect(reply(bad), &allowed()).await.unwrap().status, 422);
        assert!(r.refused());
        let handler = Routes::new(Some(Refusal::Handler));
        assert!(handler.inspect(reply(bad), &allowed()).await.is_err());
        assert!(
            handler
                .inspect(reply(b"not-json"), &allowed())
                .await
                .is_err()
        );
    }
}
