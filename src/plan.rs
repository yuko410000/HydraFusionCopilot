//! The only subscription-specific pieces are the third-party OAuth grant,
//! its fixed resource and model metadata. Use the Codex release for both
//! endpoints, auth dispatch, HTTP, request encoding and SSE decoding.
use crate::{
    auth::{Auth, RESOURCE},
    catalog::{Model, catalog},
    metrics::failure,
    router::{Inference, StreamBody, upstream_error},
};
use anyhow::{Result, anyhow, ensure};
use async_trait::async_trait;
use codex_api::{
    ApiError, AuthError, AuthProvider, Compression, ModelsClient, Provider, ReqwestTransport,
    ResponsesClient, RetryConfig, SharedAuthProvider, TransportError, build_session_headers,
};
use codex_client::{EncodedJsonBody, HttpTransport, StreamError};
use http::{HeaderMap, HeaderValue, header};
use serde_json::Value;
use std::{sync::Arc, time::Duration};

mod socket;
#[cfg(test)]
pub(crate) use socket::simulated_delta;
pub use socket::{Transport, TurnLink};

const IDLE: Duration = Duration::from_secs(180);
fn provider() -> Provider {
    Provider {
        name: env!("CARGO_PKG_NAME").into(),
        base_url: RESOURCE.into(),
        query_params: None,
        headers: HeaderMap::new(),
        // A user action may consume credits. Don't replay a paid request.
        retry: RetryConfig {
            max_attempts: 0,
            base_delay: Duration::ZERO,
            retry_429: false,
            retry_5xx: false,
            retry_transport: false,
        },
        stream_idle_timeout: IDLE,
    }
}
struct Subscription(HeaderValue);
impl AuthProvider for Subscription {
    fn add_auth_headers(&self, headers: &mut HeaderMap) -> Result<(), AuthError> {
        headers.insert(header::AUTHORIZATION, self.0.clone());
        Ok(())
    }
}
pub struct Plan {
    auth: Auth,
    account: String,
    transport: ReqwestTransport,
}
impl Plan {
    pub fn new(auth: Auth, http: reqwest::Client) -> Result<Self> {
        let account = auth.account()?;
        Ok(Self::for_account(auth, http, account))
    }
    // VS Code 启动普通 Copilot 会话时不读取授权。首次模型调用时
    // Auth::access 会重新核对 setup 绑定的账号，再获取或刷新令牌。
    pub(crate) fn for_account(auth: Auth, http: reqwest::Client, account: String) -> Self {
        Self {
            auth,
            account,
            transport: ReqwestTransport::new(http).without_request_logging(),
        }
    }
    pub fn account(&self) -> &str {
        &self.account
    }
    async fn grant(&self) -> Result<SharedAuthProvider> {
        let access = self.auth.access(&self.account).await?;
        let secret = zeroize::Zeroizing::new(format!("Bearer {}", access.as_str()));
        let mut value = HeaderValue::from_str(&secret).map_err(|_| anyhow!("本地授权格式无效"))?;
        value.set_sensitive(true);
        Ok(Arc::new(Subscription(value)))
    }
    pub async fn models(&self) -> Result<Vec<Model>> {
        models(self.transport.clone(), self.grant().await?).await
    }
}

async fn models(transport: impl HttpTransport, grant: SharedAuthProvider) -> Result<Vec<Model>> {
    let client = ModelsClient::new(transport, provider(), grant);
    let mut headers = HeaderMap::new();
    headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    let (data, _) = tokio::time::timeout(
        Duration::from_secs(35),
        client.list_models_raw(
            format!("{RESOURCE}/models"),
            headers,
            Some(12 * 1024 * 1024),
        ),
    )
    .await
    .map_err(|_| anyhow!("读取 ChatGPT 模型目录超时"))?
    .map_err(translate)?;
    catalog(&serde_json::from_slice(&data).map_err(|_| anyhow!("模型目录不是有效的 JSON"))?)
}

#[async_trait]
impl Inference for Plan {
    async fn open(&self, body: Value) -> Result<StreamBody> {
        responses(self.transport.clone(), self.grant().await?, body).await
    }
    async fn open_main(
        &self,
        body: Value,
        turn: &TurnLink,
        prefix: &crate::wire::Prefix,
    ) -> Result<Transport> {
        turn.start(self, body, prefix).await
    }
}

async fn responses(
    transport: impl HttpTransport,
    grant: SharedAuthProvider,
    body: Value,
) -> Result<StreamBody> {
    ensure!(
        body["store"] == false && body["stream"] == true && body["input"].is_array(),
        "推理协议校验失败"
    );
    let headers = build_session_headers(Some(session_key(&body)?.to_owned()), None);
    let mut encoded = EncodedJsonBody::encode(&body)?;
    encoded.omit_from_logs();
    let response = ResponsesClient::new(transport, provider(), grant)
        .stream_http(encoded, headers, Compression::None)
        .await
        .map_err(translate)?;
    Ok(frames(response.bytes))
}

// Copilot consumes complete Responses events. A bounded queue applies
// backpressure. Dropping it cancels the Codex read even during a long pause.
#[doc(hidden)]
pub fn frames(stream: codex_client::ByteStream) -> StreamBody {
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    codex_client::sse_stream(stream, IDLE, tx);
    Box::pin(async_stream::try_stream! {
        while let Some(result)=rx.recv().await{
            let data=result.map_err(|e|match e{
                StreamError::Timeout=>upstream_error(504,"ChatGPT 连续 180 秒未返回数据"),
                StreamError::Stream(message) if message=="stream closed before completion" =>
                    anyhow!("ChatGPT 数据流提前结束，未收到 response.completed"),
                StreamError::Stream(_)=>anyhow!("ChatGPT 流读取失败，未收到 response.completed"),
            })?;
            if !data.is_empty() && data!="[DONE]" {yield data;}
        }
    })
}

// Codex core/src/client.rs::responses_session_id uses the same stable
// session identity for cache routing and the default prompt_cache_key.
// Use our own account/session-scoped, opaque identity, never any upstream
// login credential, SDK-generated tool process ID or client-provided URL.
fn session_key(body: &Value) -> Result<&str> {
    let key = body["prompt_cache_key"]
        .as_str()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| anyhow!("缺少本地会话缓存标识"))?;
    Ok(key)
}

fn translate(e: ApiError) -> anyhow::Error {
    match e {
        ApiError::Stream(message) if message.starts_with("idle timeout") => {
            upstream_error(504, "ChatGPT WebSocket 长时间无响应")
        }
        ApiError::Stream(_) => {
            upstream_error(502, "ChatGPT WebSocket 中断，未收到 response.completed")
        }
        ApiError::Transport(e) => transport_error(e),
        ApiError::ContextWindowExceeded => {
            anyhow!("ChatGPT 上下文已满，请使用 /compact 或增大当前会话的窗口")
        }
        ApiError::QuotaExceeded | ApiError::SpendLimitExceeded(_) | ApiError::UsageNotIncluded => {
            anyhow!("ChatGPT 订阅用量受限，请检查应用和套餐额度")
        }
        ApiError::Api { status, .. } => {
            upstream_error(status.as_u16(), format!("ChatGPT HTTP {}", status.as_u16()))
        }
        _ => anyhow!("ChatGPT 请求未完成，未自动重试"),
    }
}

fn transport_error(e: TransportError) -> anyhow::Error {
    match e {
        TransportError::Http {
            status,
            body,
            headers,
            ..
        } => {
            let detail = body
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            let id = headers
                .as_ref()
                .and_then(|h| h.get("x-request-id"))
                .and_then(|v| v.to_str().ok())
                .filter(|s| {
                    s.len() <= 100
                        && s.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
                })
                .map(|s| format!(" · 请求 {s}"))
                .unwrap_or_default();
            upstream_error(
                status.as_u16(),
                format!("{}{id}", failure(status.as_u16(), &detail)),
            )
        }
        TransportError::Timeout => upstream_error(504, "ChatGPT 请求超时，未自动重试"),
        TransportError::ResponseTooLarge { .. } => {
            upstream_error(502, "ChatGPT 响应超出本地接收限制")
        }
        _ => upstream_error(502, "连接 ChatGPT 失败或流已中断，未自动重试"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transport_errors_keep_timeout_and_disconnect_distinct() {
        use crate::router::upstream_status;
        for (error, status) in [
            (
                ApiError::Stream("idle timeout waiting for websocket".into()),
                504,
            ),
            (ApiError::Stream("connection closed".into()), 502),
            (ApiError::Transport(TransportError::Timeout), 504),
        ] {
            assert_eq!(upstream_status(&translate(error)), Some(status));
        }
    }

    #[tokio::test]
    #[ignore = "uses an authorized subscription for the official Codex websocket handshake only"]
    async fn subscription_websocket_handshake() -> Result<()> {
        if std::env::var("C3_NATIVE_TEST").as_deref() != Ok("subscription-upgrade") {
            return Ok(());
        }
        let http = crate::auth::client()?;
        let plan = Plan::new(
            Auth::new(&crate::storage::home()?, "default", http.clone())?,
            http,
        )?;
        let client = codex_api::ResponsesWebsocketClient::new(provider(), plan.grant().await?);
        let headers = socket::headers();
        let factory = socket::factory();
        let response = tokio::time::timeout(
            Duration::from_secs(25),
            client.probe_handshake(&factory, headers, HeaderMap::new(), Duration::from_secs(1)),
        )
        .await?
        .map_err(|e| translate(*e.error))?;
        eprintln!(
            "Official Codex websocket handshake · {} · closed={}",
            response.status,
            response.immediate_close.is_some()
        );
        ensure!(
            response.status.as_u16() == 101 && response.immediate_close.is_none(),
            "handshake declined"
        );
        Ok(())
    }
    #[test]
    fn affinity_is_stable_and_scoped() {
        use crate::wire::cache_key;
        use serde_json::json;
        let key = cache_key("test-user", "chat-1", "main");
        assert_eq!(
            session_key(&json!({"prompt_cache_key":key})).unwrap(),
            key.as_str()
        );
        assert_eq!(key, cache_key("test-user", "chat-1", "main"));
        assert_ne!(key, cache_key("other", "chat-1", "main"));
        assert_ne!(key, cache_key("test-user", "chat-2", "main"));
        assert_ne!(key, cache_key("test-user", "chat-1", "review"));
        assert!(session_key(&json!({})).is_err());
        assert!(session_key(&json!({"prompt_cache_key":"external"})).is_err());
    }

    use codex_client::{Request, Response, StreamResponse};
    use futures::StreamExt;
    use http::{Method, StatusCode};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone, Default)]
    pub(super) struct Mock {
        pub(super) calls: Arc<AtomicUsize>,
        status: Option<StatusCode>,
    }
    pub(super) fn auth() -> SharedAuthProvider {
        let mut value = HeaderValue::from_static("Bearer synthetic");
        value.set_sensitive(true);
        Arc::new(Subscription(value))
    }
    pub(super) fn body() -> Value {
        json!({"store":false,"stream":true,"input":[{"role":"user","content":"hello"}],
        "model":"gpt-6.3-astra","prompt_cache_key":crate::wire::cache_key("fake","one","main")})
    }
    impl HttpTransport for Mock {
        async fn execute(&self, req: Request) -> Result<Response, TransportError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(req.method, Method::GET);
            assert_eq!(req.url, format!("{RESOURCE}/models"));
            assert!(req.headers[header::AUTHORIZATION].is_sensitive());
            assert_eq!(req.response_body_limit_bytes, Some(12 * 1024 * 1024));
            Ok(Response{status:StatusCode::OK,headers:HeaderMap::new(),
                body:json!({"models":[{"slug":"gpt-6.3-astra","visibility":"list","context_window":272000,"max_context_window":872000}]}).to_string().into()})
        }
        async fn stream(&self, req: Request) -> Result<StreamResponse, TransportError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(req.method, Method::POST);
            assert_eq!(req.url, format!("{RESOURCE}/responses"));
            assert!(req.headers[header::AUTHORIZATION].is_sensitive());
            assert_eq!(req.headers[header::ACCEPT], "text/event-stream");
            assert_eq!(
                req.headers["session-id"],
                body()["prompt_cache_key"].as_str().unwrap()
            );
            assert!(!req.headers.contains_key("chatgpt-account-id"));
            let data: Value =
                serde_json::from_slice(&req.prepare_body_for_send().unwrap().body_bytes()).unwrap();
            assert_eq!(data, body());
            if let Some(status) = self.status {
                return Err(TransportError::Http{status,url:None,headers:None,retry_after:None,
                    body:Some(json!({"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"never reflect me"}}).to_string())});
            }
            let event = json!({"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":12}}});
            let bytes = format!("event: response.completed\r\ndata: {event}\r\n\r\n");
            Ok(StreamResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                bytes: Box::pin(futures::stream::once(async { Ok(bytes.into()) })),
            })
        }
    }

    #[tokio::test]
    async fn codex_clients_use_only_the_subscription_resource() -> Result<()> {
        let transport = Mock::default();
        let catalog = models(transport.clone(), auth()).await?;
        assert_eq!(catalog[0].max_window, 872000);
        let mut stream = responses(transport.clone(), auth(), body()).await?;
        let data: Value = serde_json::from_str(&stream.next().await.unwrap()?)?;
        assert_eq!(data["response"]["usage"]["input_tokens"], 12);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 2);
        Ok(())
    }
    #[tokio::test]
    async fn codex_transport_never_replays_or_echoes_server_messages() {
        for status in [
            StatusCode::UNAUTHORIZED,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::BAD_GATEWAY,
        ] {
            let transport = Mock {
                status: Some(status),
                ..Default::default()
            };
            let e = responses(transport.clone(), auth(), body())
                .await
                .err()
                .unwrap()
                .to_string();
            assert!(!e.contains("never reflect me"));
            assert!(e.contains(crate::metrics::LIMIT), "{e}");
            assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        }
    }
    #[tokio::test]
    async fn closing_subscription_stops_codex_while_waiting_for_first_event() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let input = Box::pin(futures::stream::once(async move {
            let _sentinel = tx;
            futures::future::pending().await
        }));
        let stream = frames(input);
        drop(stream);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), rx)
                .await
                .unwrap()
                .is_err()
        );
    }
}
