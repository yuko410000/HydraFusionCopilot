//! Observe a complete, size-limited response before Runtime sees its plan.
//! The probe never requests another route itself or edits an upstream plan.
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
    /// Name only the unavailable model and status.
    Unavailable,
}
#[derive(Default)]
pub struct Routes {
    reject: Option<Refusal>,
    requested: AtomicUsize,
    refused: AtomicUsize,
    compatible: AtomicUsize,
    first: parking_lot::Mutex<Option<String>>,
    notice: parking_lot::Mutex<Option<String>>,
}
impl Routes {
    pub fn notice(&self) -> Option<String> {
        self.notice.lock().clone()
    }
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
        let hash = copilot_codex_cli::wire::digest(bytes);
        let same = self.first.lock().get_or_insert_with(|| hash.clone()) == &hash;
        if let Some(reason) = self.notice() {
            println!(
                "unavailable notice in outgoing route={}",
                b.contains(&reason)
            );
        }
        println!(
            "route request={n} raw_body_matches_first={same} GPT ids={} other model ids={}",
            ids.iter().filter(|s| s.starts_with("gpt-")).count(),
            ids.iter().filter(|s| !s.starts_with("gpt-")).count()
        );
    }
    pub fn report(&self) {
        let requests = self.requested.load(Ordering::SeqCst);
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
                Refusal::Unavailable if !summary.unsupported.is_empty() => {
                    let models = summary
                        .unsupported
                        .into_iter()
                        .collect::<Vec<_>>()
                        .join(", ");
                    let reason = format!("{models} is unavailable.");
                    println!("local status: {reason}");
                    *self.notice.lock() = Some(reason.clone());
                    Err(CopilotRequestError::message(reason))
                }
                Refusal::Unavailable => Err(CopilotRequestError::message("No compatible route")),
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
    unsupported: BTreeSet<String>,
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
    println!(
        "route models={} outside={} including optional escalations",
        stats.total, stats.outside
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
                    let valid = allowed.contains(word) && word.starts_with("gpt-");
                    stats.outside += usize::from(!valid);
                    if !valid
                        && names(word).contains(word)
                        && label(word) != "-"
                        && stats.unsupported.len() < 8
                    {
                        stats.unsupported.insert(word.to_owned());
                    }
                    println!(
                        "route candidate role={} field={} model={} escalation={nested} allowed={valid}",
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

/// Require the Runtime's actual planned models to match the authorized set too.
/// This includes fallback/follow-up models supplied only by the Runtime.
pub fn resolved(v: &Value, allowed: &BTreeSet<String>) -> bool {
    let permits = |value: &Value| {
        value
            .as_str()
            .is_some_and(|m| m.starts_with("gpt-") && allowed.contains(m))
    };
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
    async fn unavailable_notice_contains_only_the_rejected_model_and_status() {
        let r = Routes::new(Some(Refusal::Unavailable));
        let plan = br#"{"steps":[{"model_id":"gpt-fake"},{"model_id":"claude-opus-5.5","role":"repair"}]}"#;
        assert!(r.inspect(reply(plan), &allowed()).await.is_err());
        assert_eq!(
            r.notice().as_deref(),
            Some("claude-opus-5.5 is unavailable.")
        );
        assert!(r.refused());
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
