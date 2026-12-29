use super::fusion_proxy::{self, FusionProxy, Target};
use super::models::{Catalog, is_gpt};
use super::picker::Picker;
use crate::{
    adapter::native,
    events,
    fusion::NativeFusion,
    plan::TurnLink,
    router::{Branch, Router, upstream_error, upstream_status},
};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use bytes::Bytes;
use copilot_sdk::{
    CopilotHttpRequest, CopilotHttpResponse, CopilotRequestContext, CopilotRequestError,
    CopilotRequestHandler, CopilotWebSocketForwarder, CopilotWebSocketHandler,
    CopilotWebSocketResponse, forward_http,
};
use http::{HeaderMap, HeaderValue, header};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};
use url::Url;

pub(super) struct Handler {
    pub models: Catalog,
    pub router: Arc<Router>,
    pub fusion: NativeFusion,
    pub picker: Arc<Picker>,
    pub(super) fusion_proxy: Option<FusionProxy>,
    pub(super) identity_path: Option<PathBuf>,
    #[cfg(test)]
    pub forwarder: Option<Arc<dyn CopilotRequestHandler>>,
}

fn headers(content_type: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert("x-should-retry", HeaderValue::from_static("false"));
    headers
}

fn json_response(status: u16, data: Bytes) -> CopilotHttpResponse {
    CopilotHttpResponse::new(
        status,
        None,
        headers("application/json"),
        Box::pin(futures::stream::once(async move { Ok(data) })),
    )
}

pub(super) fn model_request(
    request: &CopilotHttpRequest,
    url: &Url,
    fusion: bool,
) -> Result<Option<Value>> {
    if request.method != "POST" {
        return Ok(None);
    }
    if !native(url)
        || !matches!(
            url.path(),
            "/responses"
                | "/v1/responses"
                | "/chat/completions"
                | "/v1/chat/completions"
                | "/v1/messages"
        )
    {
        ensure!(!fusion, "Fusion 不支持此请求地址，未转发推理");
        return Ok(None);
    }
    ensure!(
        !request.headers.contains_key(header::CONTENT_ENCODING),
        "不支持此模型请求格式"
    );
    let raw: Value = serde_json::from_slice(&request.body).context("Copilot 模型请求格式无效")?;
    let model = raw["model"].as_str().context("模型请求缺少 ID")?;
    ensure!(
        super::models::base(model) != super::models::FUSION
            && !(is_gpt(model) && model.ends_with("-fast")),
        "本地展示型号不能提交推理"
    );
    if !is_gpt(model) {
        ensure!(!fusion, "Fusion 不允许使用非 GPT 模型，未转发推理");
        return Ok(None);
    }
    ensure!(
        matches!(url.path(), "/responses" | "/v1/responses"),
        "此 GPT 不是 Responses 请求，未发送到 GitHub"
    );
    Ok(Some(raw))
}

impl Handler {
    pub fn new(models: Catalog, router: Arc<Router>) -> Self {
        Self {
            models,
            router,
            fusion: NativeFusion::default(),
            picker: Arc::default(),
            fusion_proxy: None,
            identity_path: None,
            #[cfg(test)]
            forwarder: None,
        }
    }

    async fn forward(
        &self,
        request: CopilotHttpRequest,
        _ctx: &CopilotRequestContext,
    ) -> Result<CopilotHttpResponse, CopilotRequestError> {
        #[cfg(test)]
        if let Some(forwarder) = &self.forwarder {
            return forwarder.send_request(request, _ctx).await;
        }
        forward_http(request).await
    }

    async fn respond(
        &self,
        mut raw: Value,
        ctx: &CopilotRequestContext,
    ) -> Result<CopilotHttpResponse> {
        let mut claim = self.fusion.claim(ctx, &raw).await?;
        let role = claim.as_ref().map(|c| c.role.as_str());
        if role == Some("compaction") {
            // 切换模型时 Runtime 会沿用工具定义，但以 tool_choice=none 禁用它们。
            raw["tools"].take();
        }
        let model = self
            .models
            .find(raw["model"].as_str().context("缺少 GPT 型号")?)?;
        let session = ctx.session_id.as_deref().unwrap_or(&ctx.request_id);
        let foreground = ctx.parent_agent_id.is_none()
            && ctx.agent_invocation_id.is_some()
            && matches!(
                ctx.interaction_type.as_deref(),
                Some("conversation-agent" | "conversation-user" | "conversation") | None
            );
        // 从 Fusion 切回同名 GPT 后，Runtime 可能继续带上前一阶段的强度。
        // 只在普通主会话使用已确认的设置，Fusion 每一步均保留其原生请求。
        let choice = (foreground && role.is_none())
            .then(|| self.picker.current(session))
            .flatten();
        let selected = choice
            .as_ref()
            .and_then(|c| c.effort(&model.slug))
            .filter(|level| model.efforts.iter().any(|e| e == level));
        let effort = match (selected, &raw["reasoning"]["effort"]) {
            (Some(level), _) => level,
            (_, Value::Null) => "auto",
            // 切换模型后 Runtime 仍可能附上上一型号的默认档位。目录无档位时不能发送该参数。
            (_, Value::String(_)) if role.is_none() && model.efforts.is_empty() => "auto",
            (_, value) => value.as_str().context("思考档位格式无效")?,
        };
        // 窗口和压缩由 Runtime 按选定的 contextTier 管理；Responses 不接受该参数。
        let mut profile = model.profile("auto", effort)?;
        if let Some(path) = &self.identity_path {
            super::identity::inject(path, &mut raw, &model.slug, claim.as_ref())?;
        }
        let mut speed = if foreground {
            self.picker
                .speed(session, &model.slug, model.supports_fast, role)?
        } else {
            None
        };
        profile.priority = speed.as_ref().is_some_and(|s| s.priority);
        let streaming = match raw.get("stream") {
            None => false,
            Some(Value::Bool(b)) => *b,
            _ => anyhow::bail!("stream 必须为布尔值"),
        };
        raw["stream"] = true.into();
        // Runtime 同时列出延迟加载的工具和搜索标记；订阅协议直接声明全部工具。
        if let Some(tools) = raw["tools"].as_array_mut()
            && tools.iter().any(|t| {
                t["defer_loading"] == true
                    || t["tools"]
                        .as_array()
                        .is_some_and(|group| group.iter().any(|m| m["defer_loading"] == true))
            })
        {
            tools.retain(|t| {
                !(t["type"] == "tool_search" && t.as_object().is_some_and(|o| o.len() == 1))
            });
        }
        let name = match role {
            Some("judge" | "critic") => format!("vscode/review/{}", model.slug),
            Some("compaction") => "vscode/compaction".into(),
            Some("subagent") => format!(
                "vscode/sub/{}",
                crate::wire::digest(ctx.agent_id.as_deref().context("子代理缺少标识")?)
            ),
            Some(_) => "vscode/fusion/main".into(),
            None => format!(
                "vscode/{}/{}",
                ctx.interaction_type.as_deref().unwrap_or("main"),
                ctx.agent_id.as_deref().unwrap_or("root")
            ),
        };
        let branch = Branch { name, prefix: None };
        let prepared = self.router.prepare(&profile, session, raw, &branch)?;
        self.router.reserve()?;
        let mut download = prepared.open_for(Some(&TurnLink::default())).await?;
        if !streaming {
            let response = download
                .read_response()
                .await
                .map_err(|e| upstream_error(upstream_status(&e).unwrap_or(502), e.to_string()))?;
            if let Some(claim) = claim {
                claim.complete();
            }
            if let Some(speed) = speed {
                speed.completed(download.service_tier.as_deref());
            }
            return Ok(json_response(200, response));
        }
        let router = self.router.clone();
        let stream = async_stream::stream! {
            let (events, _) = events::channel();
            loop {
                match download.read(&events, false).await {
                    Ok(Some(bytes)) => {
                        if download.monitor.complete() {
                            if let Some(claim) = claim.take() {
                                claim.complete();
                            }
                            if let Some(speed) = speed.take() {
                                speed.completed(download.service_tier.as_deref());
                            }
                        }
                        yield Ok(bytes)
                    },
                    Ok(None) => break,
                    Err(e) => {
                        let message = e.to_string();
                        router.note_failure(&message);
                        let status=upstream_status(&e);
                        let code = match status {
                            Some(504) => "upstream_timeout",
                            Some(502) => "upstream_error",
                            Some(429) if e.is::<crate::router::OrdinaryRateLimit>() => "rate_limit_exceeded",
                            Some(429) => "upstream_error",
                            _ => "inference_interrupted",
                        };
                        let mut data = json!({"type":"error","code":code,"message":message});
                        if status==Some(429) {data["status"]=429.into();}
                        yield Ok(Bytes::from(format!("event: error\ndata: {data}\n\n")));
                        break;
                    }
                }
            }
        };
        Ok(CopilotHttpResponse::new(
            200,
            None,
            headers("text/event-stream"),
            Box::pin(stream),
        ))
    }
}

#[async_trait]
impl CopilotRequestHandler for Handler {
    async fn send_request(
        &self,
        request: CopilotHttpRequest,
        ctx: &CopilotRequestContext,
    ) -> Result<CopilotHttpResponse, CopilotRequestError> {
        let url = Url::parse(&request.url)
            .map_err(|_| CopilotRequestError::message("Copilot 模型地址无效"))?;
        let routing = native(&url) && request.method == "POST" && url.path() == "/model/fusion";
        let result = if routing {
            let selected = ctx
                .session_id
                .as_deref()
                .and_then(|id| self.picker.current(id));
            self.fusion
                .route(
                    ctx,
                    request,
                    &self.models.0,
                    selected.as_ref().and_then(|c| c.tier()),
                    async |r| {
                        if let Some(proxy) = &self.fusion_proxy
                            && let Some(client) = proxy.client(Target::Route)?
                        {
                            return fusion_proxy::send(&client, r).await;
                        }
                        self.forward(r, ctx)
                            .await
                            .map_err(|_| upstream_error(502, "无法连接 GitHub Fusion 路由"))
                    },
                )
                .await
        } else if request.method == "GET"
            && native(&url)
            && matches!(url.path(), "/meta" | "/models")
            && request.body.is_empty()
            && let Some(proxy) = &self.fusion_proxy
        {
            match proxy.client(Target::Catalog) {
                Ok(Some(client)) => fusion_proxy::send(&client, request).await,
                Ok(None) => return self.forward(request, ctx).await,
                Err(e) => Err(e),
            }
        } else {
            match model_request(&request, &url, self.fusion.active(ctx)) {
                Ok(None) => return self.forward(request, ctx).await,
                Ok(Some(raw)) => {
                    drop(request);
                    tokio::select! {
                        biased;
                        _ = ctx.cancel.cancelled() => return Err(CopilotRequestError::message("请求已取消")),
                        result = self.respond(raw, ctx) => result,
                    }
                }
                Err(e) => Err(e),
            }
        };
        Ok(result.unwrap_or_else(|e| {
            let message = if e.is::<crate::router::QuotaPaused>() {
                "套餐共享额度受限，请核对用量，恢复后完全退出并重新启动 VS Code，再自行发送任务"
                    .to_owned()
            } else {
                e.to_string()
            };
            // 只有本地拒绝越界方案时才等待 Runtime 的回退事件。
            if routing {
                self.fusion.route_error(ctx, &e);
            }
            self.router.note_failure(&message);
            let (status, kind) = match upstream_status(&e) {
                Some(504) => (504, "upstream_timeout"),
                Some(status) => (status, "upstream_error"),
                None => (400, "invalid_request_error"),
            };
            let error = json!({"error":{"type":kind,"message":message}});
            json_response(status, Bytes::from(error.to_string()))
        }))
    }

    async fn open_websocket(
        &self,
        ctx: &CopilotRequestContext,
        response: CopilotWebSocketResponse,
    ) -> Result<Box<dyn CopilotWebSocketHandler>, CopilotRequestError> {
        let mut url =
            Url::parse(&ctx.url).map_err(|_| CopilotRequestError::message("无效的模型地址"))?;
        if url.scheme() == "wss" {
            url.set_scheme("https")
                .map_err(|_| CopilotRequestError::message("无效的模型协议"))?;
        }
        if native(&url) || self.fusion.active(ctx) {
            return Err(CopilotRequestError::message(
                "无法为此连接确认 GPT 订阅路由，已停止请求",
            ));
        }
        Ok(Box::new(
            CopilotWebSocketForwarder::builder(ctx.url.clone(), ctx.headers.clone())
                .connect(response)
                .await?,
        ))
    }
}
