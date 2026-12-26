//! Experimental Fusion Max boundary probe. Never used by normal sessions.
//! The optional plan lookup uses the existing account's public model catalog.
//! No credentials or account identifiers are passed between providers.
use anyhow::{Result, ensure};
use clap::Parser;
use copilot_sdk::{
    copilot_request_handler::forward_http,
    handler::{PermissionHandler, PermissionResult},
    *,
};
use hydra_fusion_copilot::{
    auth,
    engine::{Services, Source},
    storage,
};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
#[cfg(feature = "fusion-probe")]
#[path = "fusion/after.rs"]
mod after;
#[cfg(feature = "fusion-probe")]
const REPAIR: &str = "claude-opus-5.5";
#[cfg(feature = "fusion-probe")]
const UNAVAILABLE: &str = "claude-opus-5.5 is unavailable.";
#[cfg(feature = "fusion-probe")]
#[path = "fusion/stages.rs"]
mod stages;

#[path = "fusion/family.rs"]
mod family;
#[path = "fusion/request.rs"]
mod request;
#[path = "fusion/route.rs"]
mod route;

const DRAFT: &str = "gpt-6.2-sol";
const JUDGE: &str = "gpt-6-luna";

#[derive(Parser)]
struct Args {
    /// Compare eligible GitHub families in a fresh High or Max routing-only session.
    /// GPT IDs must also be in the ChatGPT plan. No Google credentials are used.
    #[arg(long,value_enum,requires="route_only",conflicts_with_all=["gpt_only","reference","astra_only","one_turn","observe","stages"])]
    family_pool: Option<family::Pool>,
    /// Add a local allowlist in the temporary repo, with this exact catalog fallback.
    /// Verify repository enforcement independently before applying the SDK host list.
    #[arg(long, requires = "family_pool")]
    repo_fallback: Option<String>,
    /// Also name the requested pool in the fixed synthetic task (diagnostic only).
    #[arg(long, requires = "family_pool")]
    describe_pool: bool,
    /// Intersect native Gemini names with agy model IDs from stdin. Metadata only.
    #[arg(long, requires = "family_pool")]
    agy_catalog: bool,
    /// Only with a simulated rejection. Ask for a replacement after repair fails.
    #[arg(long,requires="stages",value_parser=["astra","others","escalate","review"])]
    repair_offer: Option<String>,
    /// Fixed tasks for comparing native workflow selection (routing only).
    #[arg(long,requires="route_only",value_parser=["review","refactor","race","tests","critique"],conflicts_with="control")]
    scenario: Option<String>,
    /// Run the length-matched neutral control or request only Sol.
    #[arg(long,requires_all=["route_only","gpt_only"],value_parser=["neutral","sol"],conflicts_with="prompt_policy")]
    control: Option<String>,
    /// Apply the session model policy after creation, through the live SDK RPC.
    #[arg(long, requires_all=["route_only","gpt_only"])]
    dynamic_policy: bool,
    /// State the permitted models in the synthetic user task. No model calls.
    #[arg(long, requires_all=["route_only","gpt_only"])]
    prompt_policy: bool,
    /// Reject non-subscription plans before Runtime can start any phase.
    /// Observe up to three native route requests, never run inference.
    #[arg(long,value_enum,requires_all=["route_only","gpt_only"])]
    reject_plan: Option<route::Refusal>,
    /// Resolve a real route, then accept only validated subscription GPT phases.
    /// Requires --features fusion-probe. "chatgpt" and "review-chatgpt" spend
    /// plan credits. The review modes only permit one Sol draft and one Luna
    /// judgment, with any conditional repair blocked locally. After a
    /// confirmed repair denial, send only its status as a routing-only turn.
    /// "review-rejected-fixture" simulates a rejection without inference.
    #[arg(long, value_parser=["fixture","review-fixture","review-rejected-fixture","chatgpt","review-chatgpt"], conflicts_with_all=["reference","one_turn","observe","route_only","astra_only"])]
    stages: Option<String>,
    /// Maximum number of actual subscription calls for this isolated canary.
    #[arg(long, value_parser=clap::value_parser!(u8).range(1..=3),default_value="3")]
    max_calls: u8,
    /// SDK tier, without relying on a private routing policy identifier.
    #[arg(long,default_value="max",value_parser=["max","high","standard"])]
    tier: String,
    /// Compare the unmodified GitHub catalog, with inference always blocked.
    #[arg(long,requires="route_only",conflicts_with_all=["gpt_only","astra_only"])]
    reference: bool,
    /// Restrict the SDK session to Astra.
    #[arg(long, conflicts_with = "gpt_only")]
    astra_only: bool,
    /// Use only the GPT IDs enabled by both the ChatGPT plan and Runtime.
    #[arg(long, conflicts_with = "one_turn")]
    gpt_only: bool,
    /// Observe a synthetic turn, denying every intercepted non-GET locally.
    #[arg(long, conflicts_with = "one_turn")]
    observe: bool,
    /// Observe native routing and any native retries. Block all inference.
    #[arg(long, conflicts_with_all = ["observe", "one_turn"])]
    route_only: bool,
    /// Original GitHub-only canary. Can spend Copilot credits.
    #[arg(long)]
    one_turn: bool,
}
async fn plan_models(
    args: &Args,
    cwd: &std::path::Path,
) -> Result<Vec<hydra_fusion_copilot::catalog::Model>> {
    if !args.gpt_only && args.stages.is_none() && !args.family_pool.is_some_and(family::Pool::gpt) {
        return Ok(Vec::new());
    }
    let account = auth::Auth::new(&storage::home()?, "default", auth::client()?)?;
    let state = tempfile::tempdir()?;
    let service = Services::new(state.path(), cwd, Some(account), Some(0));
    let ids = service.catalog(Source::ChatGpt).await.map(|catalog| {
        catalog
            .models
            .iter()
            .filter(|m| m.tools && m.slug.starts_with("gpt-"))
            .cloned()
            .collect::<Vec<_>>()
    });
    service.shutdown().await;
    let ids = ids?;
    ensure!(!ids.is_empty(), "no compatible GPT models");
    Ok(ids)
}

fn label(v: &str) -> &str {
    if !v.is_empty()
        && v.len() <= 72
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        v
    } else {
        "-"
    }
}
fn tag(v: &Value) -> &str {
    label(v.as_str().unwrap_or_default())
}
fn stamp(s: &str) -> String {
    hydra_fusion_copilot::wire::digest(s)[..12].to_string()
}

// Catalog visibility, an explicit policy and a cloud assignment are three
// separate observations. Do not treat a missing policy as an enabled one.
fn claude_policies(entries: &[Value]) -> BTreeSet<String> {
    entries
        .iter()
        .filter_map(|m| {
            let id = tag(&m["id"]);
            if !id.starts_with("claude-")
                || !m["customModel"].is_null()
                || !matches!(
                    m["provider"]["type"].as_str(),
                    None | Some("copilot" | "capi")
                )
            {
                return None;
            }
            let state = match m["policy"]["state"].as_str() {
                Some("enabled") => "enabled",
                Some("disabled") => "disabled",
                None => "unspecified",
                _ => "other",
            };
            Some(format!("{id}={state}"))
        })
        .collect()
}

#[test]
fn reference_catalog_distinguishes_disabled_unreported_and_external_models() {
    use serde_json::json;
    let labels = claude_policies(&[
        json!({"id":"claude-a","policy":{"state":"enabled","terms":"ignored"}}),
        json!({"id":"claude-b","policy":{"state":"disabled"}}),
        json!({"id":"claude-c"}),
        json!({"id":"claude-d","policy":{"state":"private detail"}}),
        json!({"id":"claude-e","customModel":{}}),
        json!({"id":"claude-f","provider":{"type":"foreign"}}),
        json!({"id":"claude-invalid name"}),
        json!({"id":"gpt-other"}),
    ]);
    assert_eq!(
        labels,
        BTreeSet::from([
            "claude-a=enabled".into(),
            "claude-b=disabled".into(),
            "claude-c=unspecified".into(),
            "claude-d=other".into(),
        ])
    );
}

fn names(text: &str) -> BTreeSet<&str> {
    text.split(|c: char| !c.is_ascii_alphanumeric() && !".-_".contains(c))
        .filter(|s| {
            s.len() < 48
                && ["gpt-", "claude-", "gemini-", "mai-", "qwen", "grok-"]
                    .iter()
                    .any(|p| s.starts_with(p))
        })
        .collect()
}

// Report only model IDs and coarse validation categories. The actual
// request, response and server-provided error messages stay private.
fn validation(detail: &str) {
    let lower = detail.to_ascii_lowercase();
    let tags: Vec<_> = [
        "unavailable",
        "invalid",
        "not allowed",
        "missing",
        "policy",
        "quota",
        "denied",
        "unsupported",
    ]
    .into_iter()
    .filter(|w| lower.contains(w))
    .collect();
    println!("validation tags={tags:?} models={:?}", names(&lower));
}
struct Deny;
#[async_trait::async_trait]
impl PermissionHandler for Deny {
    async fn handle(
        &self,
        _: SessionId,
        _: RequestId,
        _: PermissionRequestData,
    ) -> PermissionResult {
        PermissionResult::user_not_available()
    }
}
struct Trial {
    sample: String,
    allowed: BTreeSet<String>,
    family_only: bool,
}
#[derive(Default)]
struct Observe {
    routes: route::Routes,
    // Installed once, after the native catalog is known, before creating the session.
    trial: OnceLock<Trial>,
    #[cfg(feature = "fusion-probe")]
    stages: Option<stages::Stages>,
    #[cfg(feature = "fusion-probe")]
    status: after::Status,
    left: AtomicUsize,
    github_inference: bool,
    session: parking_lot::Mutex<Option<String>>,
    blocked: AtomicUsize,
    mismatched: AtomicUsize,
}
#[async_trait::async_trait]
impl CopilotRequestHandler for Observe {
    async fn send_request(
        &self,
        r: CopilotHttpRequest,
        c: &CopilotRequestContext,
    ) -> std::result::Result<CopilotHttpResponse, CopilotRequestError> {
        let reject = || CopilotRequestError::message("probe boundary");
        let u = url::Url::parse(&r.url).map_err(|_| reject())?;
        if u.scheme() != "https"
            || !u.username().is_empty()
            || u.password().is_some()
            || u.port().is_some()
            || !u
                .host_str()
                .is_some_and(|h| h.ends_with(".githubcopilot.com"))
        {
            return Err(reject());
        }
        let path = u.path();
        let metadata = r.method == "GET"
            && r.body.is_empty()
            && (matches!(path, "/models" | "/meta") || path.ends_with("/policy"));
        if metadata {
            let endpoint = match path {
                "/meta" => "/meta",
                "/models" => "/models",
                _ => "/policy",
            };
            let response = forward_http(r).await?;
            println!("GET {endpoint} status={}", response.status);
            return Ok(response);
        }
        let trial = self.trial.get().ok_or_else(reject)?;
        let parsed = serde_json::from_slice::<Value>(&r.body).ok();
        if r.method == "POST" && (path == "/auto" || path == "/model/fusion" && parsed.is_none()) {
            request::inspect(&r, parsed.as_ref(), &trial.sample);
        }
        let data = parsed.unwrap_or_default();
        let route = if path.len() <= 64
            && path
                .bytes()
                .all(|b| b.is_ascii_alphabetic() || b"/-_.".contains(&b) || b == b'1')
        {
            path
        } else {
            "/other"
        };
        let model = tag(&data["model"]);
        println!(
            "{} {} interaction={} model={} session={} invocation={}",
            label(&r.method),
            route,
            label(c.interaction_type.as_deref().unwrap_or_default()),
            model,
            c.session_id.is_some(),
            c.agent_invocation_id.is_some()
        );
        let bound = c.session_id.is_some() && *self.session.lock() == c.session_id;
        if r.method == "POST" {
            if !bound {
                self.mismatched.fetch_add(1, Ordering::SeqCst);
            }
            println!(
                "request session={} bound={bound}",
                c.session_id
                    .as_deref()
                    .map_or_else(|| "-".to_owned(), stamp)
            );
        }
        let routing = path == "/model/fusion"
            && u.query().is_none()
            && c.agent_invocation_id.is_none()
            && data.is_object()
            && data["model"].is_null();
        #[cfg(feature = "fusion-probe")]
        if self.status.active() && !trial.family_only {
            return self
                .status
                .intercept(self, trial, r, &data, bound && routing)
                .await;
        }
        #[cfg(feature = "fusion-probe")]
        if let Some(stages) = &self.stages
            && !trial.family_only
            && bound
            && (self.routes.accepted() || stages.review_only())
            && r.method == "POST"
            && matches!(path, "/responses" | "/v1/responses")
            && model.starts_with("gpt-")
            && trial.allowed.contains(model)
            && c.agent_invocation_id.is_some()
            && c.parent_agent_id.is_none()
            && !r.cancel.is_cancelled()
            && !c.cancel.is_cancelled()
        {
            match stages.send(r, c, &data, &trial.sample).await {
                Ok(response) => return Ok(response),
                Err(_) => {
                    self.blocked.fetch_add(1, Ordering::SeqCst);
                    println!("phase rejected locally");
                }
            }
            return Ok(stop_response(None));
        }
        let inference = !trial.family_only
            && self.github_inference
            && matches!(path, "/responses" | "/v1/responses" | "/chat/completions")
            && model != "-"
            && (trial.allowed.is_empty() || trial.allowed.contains(model));
        let routing = routing
            && (!trial.family_only
                || (!r.headers.contains_key("content-encoding")
                    && family::exact_request(&data, &trial.sample)));
        if !bound
            || r.method != "POST"
            || !(routing || inference)
            || self
                .left
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_err()
        {
            self.blocked.fetch_add(1, Ordering::SeqCst);
            println!("blocked before forwarding {route}");
            let unavailable = (bound
                && model != "-"
                && !trial.allowed.contains(model)
                && !model.starts_with("gpt-"))
            .then_some(model);
            #[cfg(feature = "fusion-probe")]
            if unavailable == Some(REPAIR)
                && path == "/v1/messages"
                && r.method == "POST"
                && c.agent_invocation_id.is_some()
                && c.parent_agent_id.is_none()
            {
                self.status.blocked_repair.store(true, Ordering::SeqCst);
            }
            return Ok(stop_response(unavailable));
        }
        if routing {
            request::inspect(&r, Some(&data), &trial.sample);
            self.routes.request(&r.body, &data);
        }
        let result = forward_http(r).await?;
        println!("{route} status={}", result.status);
        if routing {
            self.routes.inspect(result, &trial.allowed).await
        } else {
            Ok(result)
        }
    }
    async fn open_websocket(
        &self,
        _: &CopilotRequestContext,
        _: CopilotWebSocketResponse,
    ) -> std::result::Result<Box<dyn CopilotWebSocketHandler>, CopilotRequestError> {
        Err(CopilotRequestError::message("HTTP only"))
    }
}
fn stop_response(model: Option<&str>) -> CopilotHttpResponse {
    let error = match model {
        Some(id) => {
            println!("notifying Runtime of unsupported model={id}");
            serde_json::json!({"code":"local_model_unavailable","param":"model","message":format!("{id} is unavailable.")})
        }
        None => serde_json::json!({"code":"probe_stopped","message":"Probe boundary"}),
    };
    let body = serde_json::json!({"error":error}).to_string();
    let mut headers = http::HeaderMap::new();
    headers.insert("x-should-retry", http::HeaderValue::from_static("false"));
    headers.insert(
        "content-type",
        http::HeaderValue::from_static("application/json"),
    );
    CopilotHttpResponse::new(
        400,
        None,
        headers,
        Box::pin(futures::stream::once(async move {
            Ok(bytes::Bytes::from(body))
        })),
    )
}
#[cfg(test)]
#[tokio::test]
async fn phase_failure_only_reports_unavailable_to_runtime() {
    use futures::StreamExt;
    let mut response = stop_response(Some("claude-opus-5.5"));
    assert_eq!(response.status, 400);
    assert_eq!(response.headers["x-should-retry"], "false");
    let body: Value =
        serde_json::from_slice(&response.body.next().await.unwrap().unwrap()).unwrap();
    assert_eq!(
        body,
        serde_json::json!({"error":{
            "code":"local_model_unavailable", "param":"model", "message":"claude-opus-5.5 is unavailable."
        }})
    );
    assert!(response.body.next().await.is_none());
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(
        args.repair_offer.is_none() || args.stages.as_deref() == Some("review-rejected-fixture"),
        "repair offers require --stages review-rejected-fixture"
    );
    ensure!(
        args.family_pool.is_none() || args.tier != "standard",
        "family comparison is limited to High and Max. Standard selects one model via /auto"
    );
    let agy = if args.agy_catalog {
        ensure!(
            args.family_pool != Some(family::Pool::Gpt),
            "select a pool with Gemini"
        );
        Some(family::read_catalog()?)
    } else {
        None
    };
    ensure!(
        args.stages.is_none() || cfg!(feature = "fusion-probe"),
        "build with --features fusion-probe"
    );
    ensure!(
        !args.route_only
            || args.gpt_only
            || args.astra_only
            || args.reference
            || args.family_pool.is_some(),
        "select --gpt-only, --astra-only, --reference or --family-pool"
    );
    let dir = tempfile::tempdir()?;
    let cwd = dir.path();
    ensure!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(cwd)
            .status()?
            .success(),
        "git init"
    );
    let code = "function clamp(x,lo,hi){return Math.max(hi,Math.min(lo,x))}";
    std::fs::write(cwd.join("sample.js"), code)?;
    let review_only = matches!(
        args.stages.as_deref(),
        Some("review-fixture" | "review-rejected-fixture" | "review-chatgpt")
    );
    ensure!(
        !review_only || (!args.gpt_only && args.tier == "high" && args.max_calls == 2),
        "review requires --tier high --max-calls 2"
    );
    let mut models = plan_models(&args, cwd).await?;
    #[cfg(feature = "fusion-probe")]
    let status = after::Status::new(
        args.repair_offer.as_deref(),
        models.iter().map(|m| m.slug.as_str()),
    )?;
    if review_only {
        models.retain(|m| matches!(m.slug.as_str(), DRAFT | JUDGE));
    }
    let mut ids = if args.astra_only {
        BTreeSet::from(["gpt-6.3-astra".to_string()])
    } else {
        models
            .iter()
            .map(|m| m.slug.clone())
            .collect::<BTreeSet<_>>()
    };
    let scenario = if review_only {
        ensure!(
            ids.contains(DRAFT) && ids.contains(JUDGE),
            "both subscription models are required"
        );
        Some("refactor")
    } else {
        args.scenario.as_deref()
    };
    let mut sample = match scenario {
        Some("review")=>format!("Review this patch for correctness, explain the defect and propose a fix. {code}"),
        Some("refactor")=>format!("Refactor the clamp helper across math.js, renderer.js and controls.js. Keep the API stable, handle reversed bounds and NaN, add regression tests and review the change for edge cases. Existing code: {code}"),
        Some("race")=>"Debug this intermittent failure: two callers share a Promise in a cache. Cancelling either aborts both, and after invalidation the previous request sometimes replaces a newer result. Design a minimal fix, explain the invariant, and include a deterministic concurrency test. Review the fix independently before returning it.".to_string(),
        Some("tests")=>format!("Write unit tests for this JavaScript function. {code}"),
        Some("critique")=>concat!(
            "Design an online migration from a mutable stock table to an append-only inventory ledger for a retail app. ",
            "Old and new writers coexist. Events may be redelivered or reordered and two regions may be partitioned for hours. ",
            "The service must preserve accepted orders, support rollback during backfill and avoid overselling. ",
            "Draft the algorithm and schema, then have two independent reviewers critique the design in parallel, ",
            "one looking for a concurrency counterexample and the other for a rollback failure. ",
            "Revise the draft based on their critiques. State any impossible guarantees, give invariants and tests."
        ).to_owned(),
        _=>format!("Review sample.js. Fix clamp for lo <= hi. Two tests. No tools. 60 words. {code}"),
    };
    if args.control.as_deref() == Some("sol") {
        ids.retain(|model| model == "gpt-6.2-sol");
        ensure!(ids.len() == 1, "Sol is not available");
    }
    let note = request::statement(&ids);
    if args.prompt_policy || args.control.as_deref() == Some("sol") {
        sample.insert_str(0, &note);
    } else if args.control.as_deref() == Some("neutral") {
        sample.insert_str(0, &request::neutral(note.len()));
    }
    let reject = if args.stages.is_some() && !review_only {
        Some(route::Refusal::Policy)
    } else {
        args.reject_plan
    };
    let obs = Arc::new(Observe {
        #[cfg(feature = "fusion-probe")]
        status,
        routes: route::Routes::new(reject),
        #[cfg(feature = "fusion-probe")]
        stages: args
            .stages
            .as_deref()
            .map(|mode| stages::Stages::new(models, mode, args.max_calls))
            .transpose()?,
        github_inference: args.one_turn,
        ..Default::default()
    });
    let client = hydra_fusion_copilot::runtime::agent(None, cwd, obs.clone())
        .await
        .map_err(|_| anyhow::anyhow!("runtime unavailable"))?;
    let run = async {
        let meta = client.rpc().models().list().await?;
        if args.reference {
            let models = serde_json::to_value(&meta.models)?;
            println!(
                "account Claude policy states={:?}",
                claude_policies(
                    models
                        .as_array()
                        .ok_or_else(|| anyhow::anyhow!("invalid catalog"))?
                )
            );
        }
        if let Some(pool) = args.family_pool {
            let native = serde_json::to_value(meta.models)?;
            ids = pool.select(
                &ids,
                native
                    .as_array()
                    .ok_or_else(|| anyhow::anyhow!("invalid catalog"))?,
            )?;
            if let Some(agy) = &agy {
                family::intersect(&mut ids, agy)?;
            }
            if let Some(fallback) = &args.repo_fallback {
                let file = family::repo_policy(&ids, fallback)?;
                let dir = cwd.join(".github");
                std::fs::create_dir(&dir)?;
                std::fs::write(dir.join("allowed_models.txt"), file)?;
                println!("repository fallback={fallback} exact IDs={}", ids.len());
            }
            if args.describe_pool {
                let list = ids.iter().cloned().collect::<Vec<_>>().join(", ");
                let note = format!(
                    "For this routing test, choose all roles including review, repair and fallback only from: {list}. "
                );
                sample.insert_str(0, &note);
            }
            println!(
                "family={pool:?} named_in_prompt={} routing only, no subscription inference",
                args.describe_pool
            );
        }
        obs.trial
            .set(Trial {
                sample,
                allowed: ids.clone(),
                family_only: args.family_pool.is_some(),
            })
            .map_err(|_| anyhow::anyhow!("duplicate trial"))?;
        let trial = obs.trial.get().expect("installed before session creation");
        let tiers = serde_json::to_value(meta.auto)?;
        let mut enabled = false;
        for t in tiers["tiers"].as_array().into_iter().flatten() {
            if t["fusionTier"] == args.tier {
                println!(
                    "{} id={} enabled={}",
                    args.tier, t["id"], t["status"]["enabled"]
                );
                enabled |= t["status"]["enabled"] == true;
            }
        }
        let mut available = false;
        if let Ok(q) = client.rpc().account().get_quota().await {
            for (name, v) in q.quota_snapshots {
                println!(
                    "quota {name} remaining={} unlimited={}",
                    v.remaining_percentage, v.is_unlimited_entitlement
                );
                if name == "premium_interactions" {
                    available = v.remaining_percentage > 0. && !v.is_unlimited_entitlement;
                }
            }
        }
        ensure!(enabled, "Fusion tier not enabled");
        let fresh = uuid::Uuid::new_v4().to_string();
        let mut o = CreateSessionOptions::default()
            .with_session_id(SessionId::new(fresh.clone()))
            .with_model("fusion")
            .with_events(|e| e.with_streaming(true))
            .with_working_directory(cwd.to_string_lossy().to_string())
            .with_enable_config_discovery(false)
            .with_permissions(|p| p.with_on_request(Arc::new(Deny)));
        o.github = o.github.with_telemetry_enabled(false).with_capi(
            CapiSessionOptions::new()
                .with_enable_web_socket_responses(false)
                .with_fusion_tier(match args.tier.as_str() {
                    "high" => FusionTier::High,
                    "standard" => FusionTier::Standard,
                    _ => FusionTier::Max,
                }),
        );
        o.tools = o.tools.with_available_tools(Vec::<String>::new());
        o.state = o.state.with_enable_cross_session_store(false);
        let policy = args.family_pool.is_some()
            || args.gpt_only
            || args.astra_only
            || (args.stages.is_some() && !review_only);
        if policy && !args.dynamic_policy && args.repo_fallback.is_none() {
            println!("policy allowed_models={ids:?}");
            o.policy = o.policy.with_allowed_models(ids.iter().cloned());
        }
        let session = client.create_session(o).await.inspect_err(|e| {
            let reason = e.to_string().to_lowercase();
            for label in [
                "not allowed",
                "not supported",
                "not found",
                "invalid",
                "policy",
                "auto",
                "fusion",
                "unavailable",
            ] {
                if reason.contains(label) {
                    println!("create_session diagnostic={label}");
                }
            }
        })?;
        let id = session.id().clone();
        ensure!(id.as_str() == fresh, "session id mismatch");
        let task = async {
            let history=session.get_events().await?;
            let prior=history.iter().filter(|e|e.event_type=="user.message" || e.event_type.starts_with("assistant.") || e.event_type.starts_with("session.fusion_")).count();
            println!("new SDK session={} prior dialogue events={prior}",stamp(&fresh));
            ensure!(prior==0,"unexpected history");
            if let Some(fallback)=&args.repo_fallback {
                let before=session.rpc().model().list().await?;
                let from_repo=before.list.iter().filter_map(|m|m["id"].as_str().map(str::to_owned)).collect::<BTreeSet<_>>();
                println!("repository alone models={} exact={}",from_repo.len(),from_repo==ids);
                ensure!(from_repo==ids && from_repo.len()==before.list.len(),"repository policy mismatch");
                let applied=session.rpc().model().set_allowed_models(copilot_sdk::rpc::ModelSetAllowedModelsRequest{allowed_models:Some(ids.iter().cloned().collect())}).await?;
                println!("repository plus host effective={} fallback={}",applied.effective_allowed_models.as_ref().map_or(0,Vec::len),label(applied.fallback_model.as_deref().unwrap_or_default()));
                ensure!(applied.fallback_model.as_ref()==Some(fallback),"repository fallback mismatch");
            }
            if args.dynamic_policy{
                let before=session.rpc().model().list().await?.list.len();
                let applied = session.rpc().model().set_allowed_models(copilot_sdk::rpc::ModelSetAllowedModelsRequest{
                    allowed_models:Some(ids.iter().cloned().collect())
                }).await?;
                let effective=applied.effective_allowed_models.unwrap_or_default();
                println!("runtime setAllowedModels before={before} effective={} current={} fallback={}",
                    effective.len(), label(applied.model_id.as_deref().unwrap_or_default()),
                    label(applied.fallback_model.as_deref().unwrap_or_default()));
                ensure!(!effective.is_empty() && effective.iter().all(|m|ids.contains(m)), "dynamic policy mismatch");
            }
            let catalog = session.rpc().model().list().await?;
            if args.reference {
                println!("session Claude policy states={:?}",claude_policies(&catalog.list));
            }
            if trial.family_only {
                let effective=catalog.list.iter().filter_map(|m|m["id"].as_str().map(str::to_owned)).collect::<BTreeSet<_>>();
                println!("family effective models={effective:?}");
                ensure!(effective==ids && effective.len()==catalog.list.len(),"session policy mismatch");
            }
            if review_only {
                ensure!([DRAFT, JUDGE].iter().all(|model|catalog.list.iter().any(|m|m["id"] == *model)), "both Fusion models are required");
            }
            if policy {
                ensure!(
                    !catalog.list.is_empty()
                        && catalog
                            .list
                            .iter()
                            .all(|m| m["id"].as_str().is_some_and(|id| ids.contains(id))),
                    "session policy mismatch"
                );
            }
            println!(
                "session models={} astra={}",
                catalog.list.len(),
                catalog.list.iter().any(|m| m["id"] == "gpt-6.3-astra")
            );
            let current = session.rpc().model().get_current().await?;
            println!(
                "session model={:?} tier={:?} fusion={:?}",
                current.model_id, current.auto_tier, current.fusion_tier
            );
            ensure!(
                current.fusion_tier.as_deref() == Some(args.tier.as_str()),
                "Fusion tier not selected"
            );
            if args.stages.is_none() && !args.observe && !args.route_only && (!available || !args.one_turn) {
                println!("metadata only");
                return Ok(());
            }
            let mut rx = session.subscribe();
            *obs.session.lock() = Some(id.to_string());
            if trial.family_only {
                obs.left.store(1, Ordering::SeqCst);
            } else if args.route_only {
                obs.left.store(3, Ordering::SeqCst);
            } else if args.stages.is_some() {
                obs.left.store(1, Ordering::SeqCst);
            } else if args.one_turn {
                obs.left.store(5, Ordering::SeqCst);
            }
            let prompt = trial.sample.clone();
            let wait = if matches!(args.stages.as_deref(),Some("chatgpt"|"review-chatgpt")) {240} else {45};
            let pending = session.send_and_wait(MessageOptions::new(prompt).with_wait_timeout(Duration::from_secs(wait)));
            tokio::pin!(pending);
            let mut events=Vec::new();
            let mut watching=true;
            let res=loop {
                tokio::select! {
                    biased;
                    result=rx.recv(), if watching=>match result {
                        Ok(ev) => {
                            #[cfg(feature="fusion-probe")]
                            if let Some(stages)=&obs.stages {stages.observe(&ev.event_type,&ev.data);}
                            if ev.event_type.contains("fusion") || matches!(ev.event_type.as_str(), "assistant.usage" | "session.error") {
                                events.push(ev);
                            }
                        }
                        Err(_) => watching=false,
                    },
                    res=&mut pending=>break res,
                }
            };
            obs.left.store(0, Ordering::SeqCst);
            *obs.session.lock() = None;
            let mut resolved = false;
            let mut invalid_plan = false;
            let mut phases = 0;
            let mut outside = false;
            let mut fusion_ids=BTreeSet::new();
            while let Ok(Ok(e)) = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await
            {
                #[cfg(feature="fusion-probe")]
                if let Some(stages)=&obs.stages {stages.observe(&e.event_type,&e.data);}
                events.push(e);
            }
            for e in &events {
                if e.event_type.contains("fusion")
                    || matches!(e.event_type.as_str(), "assistant.usage" | "session.error")
                {
                    resolved |= e.event_type == "session.fusion_resolved";
                    if let Some(fusion)=e.data["fusionId"].as_str() {fusion_ids.insert(stamp(fusion));}
                    phases += usize::from(e.event_type == "assistant.fusion_phase_started");
                    if e.event_type=="assistant.fusion_phase_failed"{let msg=e.data["errorMessage"].as_str().unwrap_or_default();println!("local model denial relayed={} named_models={:?}",msg.contains(" is unavailable.")||msg.contains("local_model_unavailable"),names(msg));}
                    if e.event_type == "session.fusion_route_failed" {
                        invalid_plan |= e.data["reason"]=="invalid_response";
                        validation(e.data["errorMessage"].as_str().unwrap_or_default());
                    }
                    if e.event_type == "session.fusion_resolved" {
                        println!("escalation available={} reason={} target={}",e.data["escalation"]["available"]==true,
                            tag(&e.data["escalation"]["unavailableReason"]),tag(&e.data["escalation"]["target"]["modelId"]));
                        if !ids.is_empty(){outside |= !route::resolved(&e.data,&ids);}
                        let mut check = |role: &str, value: &Value| {
                            if value.is_null() {
                                return;
                            }
                            let model = tag(value);
                            let valid = model != "-" && (ids.is_empty() || ids.contains(model));
                            outside |= !valid;
                            if ids.is_empty() {
                                println!("plan {role}={model} host_allowlist=unset");
                            } else {
                                println!("plan {role}={model} allowed={valid}");
                            }
                        };
                        println!("route source={}", tag(&e.data["routeSource"]));
                        for role in [
                            "primaryModel",
                            "judgeModel",
                            "repairModel",
                            "secondaryModel",
                            "fallbackModel",
                            "followUpModel",
                        ] {
                            check(role, &e.data[role]);
                        }
                        for critic in e.data["critics"].as_array().into_iter().flatten() {
                            check("critic", &critic["model"]);
                        }
                        let target = &e.data["escalation"]["target"];
                        check("escalation", &target["modelId"]);
                        for step in target["steps"].as_array().into_iter().flatten() {
                            check(tag(&step["role"]), &step["modelId"]);
                        }
                    }
                    if e.event_type == "assistant.fusion_phase_started" && !ids.is_empty() {
                        outside |= !ids.contains(tag(&e.data["model"]));
                    }
                    println!(
                        "{} pattern={} phase={} model={} code={} fallback={} reason={}",
                        label(&e.event_type),
                        tag(&e.data["pattern"]),
                        tag(&e.data["phaseKind"]),
                        tag(&e.data["model"]),
                        tag(&e.data["errorCode"]),
                        tag(&e.data["fallbackModel"]),
                        tag(&e.data["reason"])
                    );
                }
            }
            if res.is_err() {
                let _ = session.abort().await;
            }
            obs.routes.report();
            let mismatched=obs.mismatched.load(Ordering::SeqCst);
            println!("session mismatches={mismatched} fusion fingerprints={fusion_ids:?}");
            ensure!(mismatched==0 && fusion_ids.len()<=1,"session attribution failed");
            let blocked = obs.blocked.load(Ordering::SeqCst);
            println!(
                "resolved={resolved} phases={phases} blocked={blocked} answer={}",
                res.as_ref().is_ok_and(Option::is_some)
            );
            #[cfg(feature="fusion-probe")]
            if let Some(stages)=&obs.stages {
                let text = res.as_ref().ok().and_then(|event|event.as_ref()).and_then(|e|e.data["content"].as_str()).unwrap_or_default();
                let matches = text.contains("Math.max") && text.contains("Math.min");
                println!("native answer length={} contains clamp operations={matches}",text.len());
                let rejected_fixture = args.stages.as_deref()==Some("review-rejected-fixture");
                if stages.denial_confirmed() && res.is_err() && blocked==1 {
                    println!("native turn stopped at conditional repair; no answer committed");
                    obs.status.notify(&obs,&session,&fusion_ids).await?;
                    if rejected_fixture {
                        println!("experiment observed, task outcome=failed");
                        return Ok(());
                    }
                }
                ensure!(!rejected_fixture,"repair not confirmed");
                let proven=stages.proven()?;
                ensure!(proven && resolved && (!outside || stages.review_only()) && !text.is_empty() && blocked==0, "inference was not confirmed");
                return Ok(());
            }
            if args.observe || args.route_only {
                if trial.family_only {
                    ensure!(obs.routes.request_count()==1 && (resolved || invalid_plan), "family test route not observed");
                }
                let eligibility = if !resolved && invalid_plan {
                    "runtime-rejected"
                } else if !resolved {
                    "not-resolved"
                } else if ids.is_empty() {
                    "reference"
                } else if outside {
                    "rejected"
                } else {
                    "candidate"
                };
                println!("eligibility={eligibility}");
                ensure!(blocked > 0 && res.is_err(), "handler boundary not observed");
                return Ok(());
            }
            ensure!(res?.is_some(), "no result");
            Ok::<_, anyhow::Error>(())
        }
        .await;
        let disconnected = session.disconnect().await;
        let deleted = client.delete_session(&id).await;
        disconnected?;
        deleted?;
        println!("temporary session removed");
        task
    };
    let result = run.await;
    let _ = client.stop().await;
    result.map_err(|e| {
        let s = e.to_string().to_lowercase();
        let category = [
            "repository policy mismatch",
            "repository fallback mismatch",
            "fallback or catalog outside",
            "no matching gemini",
            "family test route not observed",
            "no eligible gemini model",
            "no common gpt model",
            "session policy mismatch",
            "handler boundary not observed",
            "conditional repair unavailable",
            "no status route received",
            "unconfirmed follow-up route",
            "repair not confirmed",
            "inference was not confirmed",
            "quota",
            "login",
            "auth",
            "max",
            "permission",
            "not available",
            "timeout",
            "denied",
            "invalid",
            "forbidden",
            "network",
        ]
        .into_iter()
        .find(|k| s.contains(k))
        .unwrap_or("unknown");
        anyhow::anyhow!("probe stopped ({category})")
    })
}
