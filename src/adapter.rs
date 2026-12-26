//! Copilot owns the agent loop. The signed-in SDK checks its normal catalog
//! and policy. Only an explicitly bound session can start plan inference.
//! Incoming URLs, cookies, identity and authorization headers never cross
//! between accounts or services.
use crate::{
    catalog::Profile,
    events::{Event, Events},
    metrics::Report,
    router::{Branch, Download, Router, Turn},
    wire::{Prefix, digest},
};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use copilot_sdk::{
    CopilotHttpRequest, CopilotHttpResponse, CopilotRequestContext, CopilotRequestError,
    CopilotRequestHandler, CopilotWebSocketHandler, CopilotWebSocketResponse,
    copilot_request_handler::forward_http,
};
use parking_lot::Mutex;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;
use url::Url;

type SdkResult<T> = std::result::Result<T, CopilotRequestError>;

#[derive(Default)]
pub(crate) struct Adapter {
    active: Mutex<HashMap<String, Arc<Active>>>,
    #[cfg(test)]
    pub(crate) test_sessions: Mutex<HashSet<String>>,
}
struct Active {
    #[cfg(feature = "fusion-preview")]
    fusion: Option<Arc<crate::fusion::SessionRoute>>,
    conversation: String,
    link: crate::plan::TurnLink,
    profile: Profile,
    router: Arc<Router>,
    events: Events,
    stop: CancellationToken,
    state: Mutex<Stats>,
}
#[derive(Default)]
struct Stats {
    final_text: Option<bool>,
    submitted: usize,
    #[cfg(feature = "fusion-preview")]
    summaries: usize,
    seen: HashSet<(String, String)>,
    reports: Vec<Report>,
    prefix: Option<Prefix>,
    failed: Option<anyhow::Error>,
}
pub(crate) struct Lease {
    adapter: Arc<Adapter>,
    id: String,
    active: Arc<Active>,
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.active.stop.cancel();
        self.adapter.active.lock().remove(&self.id);
    }
}
impl Lease {
    #[cfg(feature = "fusion-preview")]
    pub(crate) fn fusion(&self) -> Option<&crate::fusion::SessionRoute> {
        self.active.fusion.as_deref()
    }
    #[cfg(feature = "fusion-preview")]
    pub(crate) fn recovery(&self, prompt: &str) -> Option<crate::fusion::Recovery> {
        let state = self.active.state.lock();
        if state.failed.is_some()
            || self.active.stop.is_cancelled()
            || (state.submitted > 0 && state.final_text != Some(true))
            || state.submitted != state.reports.len()
        {
            return None;
        }
        self.fusion()?.recovery(prompt)
    }
    pub(crate) fn finish(self, turn: &mut Turn, branch: &mut Branch) -> Result<Option<bool>> {
        let mut state = self.active.state.lock();
        let complete = state.submitted == state.reports.len();
        turn.submitted += state.submitted;
        turn.reports.append(&mut state.reports);
        branch.prefix = state.prefix.take();
        if let Some(error) = state.failed.take() {
            let detail = format!("{error} · 未向上游重试");
            return Err(error.context(detail));
        }
        // A completely delivered tool-only response can leave a valid SDK
        // session without a final answer. Distinguish it from a broken stream.
        #[cfg(feature = "fusion-preview")]
        if let Some(fusion) = self.fusion() {
            let phases = state
                .submitted
                .checked_sub(state.summaries)
                .context("压缩计数不一致")?;
            if fusion.manual_compaction {
                ensure!(phases == 0 && complete, "未收到完整的 Copilot 压缩结果");
                return Ok(None);
            }
            fusion.finish(phases)?;
            ensure!(
                complete && state.final_text == Some(true),
                "Fusion 未完整返回最终回答"
            );
        }
        Ok(state.final_text.filter(|_| complete))
    }
}
pub(crate) struct Binding<'a> {
    pub conversation: &'a str,
    pub profile: &'a Profile,
    pub router: Arc<Router>,
    pub events: Events,
    pub previous: Option<Prefix>,
    #[cfg(feature = "fusion-preview")]
    pub fusion: Option<Arc<crate::fusion::SessionRoute>>,
}
impl Adapter {
    pub(crate) fn bind(self: &Arc<Self>, id: &str, binding: Binding<'_>) -> Result<Lease> {
        let Binding {
            conversation,
            profile,
            router,
            events,
            previous,
            #[cfg(feature = "fusion-preview")]
            fusion,
        } = binding;
        router.available()?;
        let mut bindings = self.active.lock();
        ensure!(!bindings.contains_key(id), "此 Agent 已在处理上一轮");
        #[cfg(test)]
        self.test_sessions.lock().insert(id.into());
        let active = Arc::new(Active {
            #[cfg(feature = "fusion-preview")]
            fusion,
            conversation: conversation.into(),
            link: Default::default(),
            profile: profile.clone(),
            router,
            events,
            stop: CancellationToken::new(),
            state: Mutex::new(Stats {
                prefix: previous,
                ..Default::default()
            }),
        });
        bindings.insert(id.into(), active.clone());
        Ok(Lease {
            adapter: self.clone(),
            id: id.into(),
            active,
        })
    }
}
fn denied() -> CopilotHttpResponse {
    let mut headers = http::HeaderMap::new();
    headers.insert(
        "content-type",
        http::HeaderValue::from_static("application/json"),
    );
    headers.insert("x-should-retry", http::HeaderValue::from_static("false"));
    let body=bytes::Bytes::from_static(br#"{"error":{"message":"The local subscription request was stopped.","code":"request_stopped","type":"invalid_request_error"}}"#);
    CopilotHttpResponse::new(
        400,
        None,
        headers,
        Box::pin(futures::stream::once(async move { Ok(body) })),
    )
}

/// One isolated, validated Fusion phase. The example owns the routing
/// decision and all restrictions. Reuse the normal subscription adapter
/// and keep its lease alive until Runtime has consumed the complete stream.
#[cfg(feature = "fusion-probe")]
pub async fn probe_stage(
    router: Arc<Router>,
    profile: &Profile,
    request: CopilotHttpRequest,
    ctx: &CopilotRequestContext,
) -> Result<CopilotHttpResponse> {
    use futures::StreamExt;
    let session = ctx.session_id.as_deref().context("missing session")?;
    let invocation = ctx
        .agent_invocation_id
        .as_deref()
        .context("missing invocation")?;
    ensure!(request.method == "POST" && profile.selected.model.starts_with("gpt-"));
    let url = Url::parse(&request.url)?;
    ensure!(native(&url) && matches!(url.path(), "/responses" | "/v1/responses"));
    let adapter = Arc::new(Adapter::default());
    let (tx, _) = crate::events::channel();
    let lease = adapter.bind(
        session,
        Binding {
            conversation: &format!("{session}/{invocation}"),
            profile,
            router,
            events: tx,
            previous: None,
            #[cfg(feature = "fusion-preview")]
            fusion: None,
        },
    )?;
    let mut response = adapter.send_request(request, ctx).await?;
    let mut body = response.body;
    response.body = Box::pin(async_stream::stream! {
        let _keep_alive = lease;
        while let Some(chunk) = body.next().await {
            yield chunk;
        }
    });
    Ok(response)
}
/// The native judge expects a non-streaming Responses envelope. Our
/// subscription adapter emits one validated SSE event in each chunk.
#[cfg(feature = "fusion-probe")]
#[doc(hidden)]
pub async fn complete_json(response: CopilotHttpResponse) -> Result<CopilotHttpResponse> {
    buffered_json(response, false).await
}

#[cfg(any(feature = "fusion-probe", feature = "fusion-preview"))]
async fn buffered_json(
    mut response: CopilotHttpResponse,
    review: bool,
) -> Result<CopilotHttpResponse> {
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
                && result["error"].is_null()
                && result["incomplete_details"].is_null()
                && result["output"].as_array().is_some_and(|items| {
                    items.iter().any(|item| item["type"] != "reasoning")
                        && items.iter().all(|item| match item["type"].as_str() {
                            Some("message" | "reasoning") => true,
                            Some("function_call" | "custom_tool_call") => review,
                            _ => false,
                        })
                }),
            "Fusion 返回的结果不完整或包含不允许的工具调用"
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
    anyhow::bail!("missing completed judge response")
}

impl Active {
    fn fail(&self, error: anyhow::Error) {
        self.router.note_failure(&error.to_string());
        self.state.lock().failed.get_or_insert(error);
        self.stop.cancel();
    }
    async fn start(
        &self,
        r: &CopilotHttpRequest,
        ctx: &CopilotRequestContext,
    ) -> Result<(String, Download, bool)> {
        ensure!(
            !self.stop.is_cancelled() && !r.cancel.is_cancelled(),
            "请求已取消"
        );
        let logical = ctx
            .agent_invocation_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .context("Copilot 缺少逻辑调用标识")?;
        let compaction = ctx.interaction_type.as_deref() == Some("conversation-compaction");
        let branch = if compaction {
            "compaction".to_owned()
        } else if ctx.parent_agent_id.is_some() {
            let agent = ctx.agent_id.as_deref().context("Copilot 子代理缺少标识")?;
            format!("sub/{}", digest(agent))
        } else {
            "main".to_owned()
        };
        let mut raw: Value = serde_json::from_slice(&r.body)
            .map_err(|_| anyhow::anyhow!("Copilot 请求格式不兼容"))?;
        #[cfg(feature = "fusion-preview")]
        let (profile, branch, buffered, stage) = if let Some(f) = &self.fusion {
            ensure!(
                ctx.parent_agent_id.is_none(),
                "Fusion 不能确认此辅助请求所属的阶段"
            );
            if compaction {
                let p = f.summary(&raw)?;
                raw["tools"].take();
                let name = format!("Copilot 上下文压缩 · {}", p.selected.model);
                let buffered = raw["stream"] != true;
                if buffered {
                    ensure!(
                        raw["stream"] == false || raw["stream"].is_null(),
                        "压缩流格式无效"
                    );
                    raw["stream"] = true.into();
                }
                (p, branch, buffered, Some(name))
            } else {
                let phase = f.claim(&raw, logical).await?;
                let buffered = raw["stream"] != true;
                if buffered {
                    ensure!(
                        phase.review && (raw["stream"] == false || raw["stream"].is_null()),
                        "Fusion 请求不支持此响应格式"
                    );
                    raw["stream"] = true.into();
                }
                let name = if phase.review {
                    format!("review/{}", phase.profile.selected.model)
                } else {
                    branch
                };
                (phase.profile, name, buffered, Some(phase.label))
            }
        } else {
            (self.profile.clone(), branch, false, None)
        };
        #[cfg(not(feature = "fusion-preview"))]
        let (profile, buffered) = (&self.profile, false);
        // Copilot may nominate a different utility model for its built-in
        // summary. Only the user's active subscription model is authorized.
        // Never pass the utility model or its identity through to the plan.
        if compaction && raw.is_object() {
            raw["model"] = Value::String(profile.selected.model.clone());
        }
        let prefix = if branch == "main" {
            self.state.lock().prefix.clone()
        } else {
            None
        };
        let prepared = self.router.prepare(
            #[cfg(feature = "fusion-preview")]
            &profile,
            #[cfg(not(feature = "fusion-preview"))]
            profile,
            &self.conversation,
            raw,
            &Branch {
                name: branch.clone(),
                prefix,
            },
        )?;
        // A retry of the same logical invocation must not turn into a second
        // charge. New tool output changes the normalized input digest.
        let identity = (
            format!("{branch}/{logical}"),
            prepared.prefix.input_digest(),
        );
        {
            let mut state = self.state.lock();
            ensure!(
                state.failed.is_none() && !self.stop.is_cancelled(),
                "本轮已停止"
            );
            ensure!(state.seen.insert(identity), "已拦截重复的 Copilot 请求");
            self.router.reserve()?;
            state.submitted += 1;
            #[cfg(feature = "fusion-preview")]
            if compaction {
                state.summaries += 1;
            }
        }
        let _ = self
            .events
            .send(Event::Activity("等待 ChatGPT 响应".into()));
        let download = tokio::select! {
            biased;
            _=self.stop.cancelled()=>anyhow::bail!("会话已取消"),
            _=r.cancel.cancelled()=>anyhow::bail!("Copilot 已取消本次请求"),
            result=prepared.open_for((branch == "main").then_some(&self.link))=>result?,
        };
        #[cfg(feature = "fusion-preview")]
        let download = {
            let mut download = download;
            download.monitor.report.fusion_stage = stage;
            download
        };
        Ok((branch, download, buffered))
    }
    fn respond(
        self: Arc<Self>,
        session: String,
        name: String,
        mut input: Download,
        cancel: CancellationToken,
    ) -> CopilotHttpResponse {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            "content-type",
            http::HeaderValue::from_static("text/event-stream"),
        );
        let stream = async_stream::stream! {
            loop{
                let next=tokio::select!{
                    biased;
                    _=self.stop.cancelled()=>break,
                    _=cancel.cancelled()=>{self.fail(anyhow::anyhow!("Copilot 已中止流式传输"));break},
                    value=input.read(&self.events, name=="main")=>value
                };
                let chunk=match next{
                    Ok(v)=>v,
                    Err(e)=>{
                        self.fail(e);
                        yield Err(CopilotRequestError::message("Subscription stream interrupted"));
                        break
                    }
                };
                let complete=input.monitor.complete();
                if complete{
                    let report=input.monitor.report.clone();
                    if std::env::var_os("C3_DIAGNOSTICS").is_some(){
                        eprintln!("Plan · main={} final={} · {report}",name=="main",input.monitor.has_answer());
                    }
                    {
                        let mut state=self.state.lock();
                        if name=="main"{
                            state.prefix=Some(input.prefix.clone());
                            state.final_text=Some(input.monitor.has_answer());
                        }
                        state.reports.push(report.clone());
                    }
                    let _=self.events.send(Event::Usage{session:session.clone(),main:name=="main",report:Box::new(report)});
                }
                if let Some(chunk)=chunk{yield Ok(chunk);}
                if complete{break}
            }
        };
        CopilotHttpResponse::new(200, None, headers, Box::pin(stream))
    }
}

pub(crate) fn native(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url
            .host_str()
            .is_some_and(|h| h.ends_with(".githubcopilot.com"))
}
#[async_trait]
impl CopilotRequestHandler for Adapter {
    async fn send_request(
        &self,
        r: CopilotHttpRequest,
        ctx: &CopilotRequestContext,
    ) -> SdkResult<CopilotHttpResponse> {
        let Ok(url) = Url::parse(&r.url) else {
            return Ok(denied());
        };
        if !native(&url) {
            return Ok(denied());
        }
        if r.method == "GET"
            && r.body.is_empty()
            && (matches!(url.path(), "/meta" | "/models") || url.path().ends_with("/policy"))
        {
            return forward_http(r).await;
        }
        let Some(id) = ctx.session_id.as_deref() else {
            return Ok(denied());
        };
        let Some(active) = self.active.lock().get(id).cloned() else {
            return Ok(denied());
        };
        if active.stop.is_cancelled() {
            return Ok(denied());
        }
        #[cfg(feature = "fusion-preview")]
        if let Some(f) = &active.fusion {
            if f.blocked_plan() {
                return Ok(denied());
            }
            if r.method == "POST" && url.path() == "/model/fusion" {
                let result = async {
                    ensure!(
                        url.query().is_none()
                            && ctx.agent_invocation_id.is_none()
                            && ctx.parent_agent_id.is_none()
                            && !r.headers.contains_key("content-encoding"),
                        "Fusion 路由格式不受支持"
                    );
                    let v = serde_json::from_slice(&r.body).context("Fusion 路由格式未知")?;
                    f.begin(&v)?;
                    let response = forward_http(r)
                        .await
                        .map_err(|_| anyhow::anyhow!("无法连接 GitHub Fusion 路由"))?;
                    f.validate_route(response).await
                }
                .await;
                return match result {
                    Ok(response) => Ok(response),
                    Err(e) => {
                        active.fail(e);
                        Ok(denied())
                    }
                };
            }
            if r.method == "POST"
                && matches!(
                    url.path(),
                    "/responses" | "/v1/responses" | "/chat/completions" | "/v1/messages"
                )
                && ctx.agent_invocation_id.is_some()
                && ctx.parent_agent_id.is_none()
                && ctx.interaction_type.as_deref() != Some("conversation-compaction")
                && let Ok(data) = serde_json::from_slice::<Value>(&r.body)
            {
                if f.hold_single(&data, &r.cancel, &active.stop).await {
                    return Ok(denied());
                }
                if let Some(response) = f.unavailable(&data) {
                    return Ok(response);
                }
            }
        }
        if r.method != "POST" || !matches!(url.path(), "/responses" | "/v1/responses") {
            active.fail(anyhow::anyhow!(
                "Copilot 请求了套餐通道未启用的接口，未发送"
            ));
            return Ok(denied());
        }
        match active.start(&r, ctx).await {
            Ok((name, download, buffered)) => {
                #[cfg(feature = "fusion-preview")]
                let review = name.starts_with("review/");
                let response =
                    Arc::clone(&active).respond(id.to_string(), name, download, r.cancel);
                #[cfg(feature = "fusion-preview")]
                if buffered {
                    return match buffered_json(response, review).await {
                        Ok(done) => Ok(done),
                        Err(e) => {
                            active.fail(e);
                            Ok(denied())
                        }
                    };
                }
                #[cfg(not(feature = "fusion-preview"))]
                debug_assert!(!buffered);
                Ok(response)
            }
            Err(e) => {
                active.fail(e);
                Ok(denied())
            }
        }
    }
    async fn open_websocket(
        &self,
        _: &CopilotRequestContext,
        _: CopilotWebSocketResponse,
    ) -> SdkResult<Box<dyn CopilotWebSocketHandler>> {
        Err(CopilotRequestError::message(
            "Only authenticated subscription HTTP streaming is enabled",
        ))
    }
}
