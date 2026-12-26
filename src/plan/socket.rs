//! Use Codex's Responses websocket, owned by one root Copilot turn.
//! Keep the transport in the in-flight stream until a verified completion.
//! Dropping a pending request drops its connection and continuation together.
use super::*;
use crate::{metrics::Transfer, wire::Prefix};
use anyhow::Context;
use codex_api::{ResponsesWebsocketClient, ResponsesWebsocketConnection};
use codex_http_client::{HttpClientFactory, OutboundProxyPolicy};
use futures::StreamExt;
use parking_lot::Mutex;

#[derive(Clone, Default)]
pub struct TurnLink(Arc<Mutex<State>>);

#[derive(Default)]
enum State {
    #[default]
    Fresh,
    Http,
    Sending,
    Ready(Box<Ready>),
}

struct Ready {
    socket: ResponsesWebsocketConnection,
    previous: Previous,
}

struct Previous {
    properties: Value,
    prefix: Prefix,
    id: String,
    output: Vec<Value>,
}

pub enum Transport {
    Http(StreamBody),
    Socket(Box<Exchange>),
}

pub struct Exchange {
    socket: Option<ResponsesWebsocketConnection>,
    link: TurnLink,
    properties: Value,
    prefix: Prefix,
    transfer: Transfer,
}

impl Transport {
    pub(crate) async fn next(&mut self) -> Option<Result<String>> {
        match self {
            Self::Http(s) => s.next().await,
            Self::Socket(req) => Some(
                req.socket
                    .as_mut()?
                    .next_raw_event()
                    .await
                    .map_err(translate),
            ),
        }
    }
    pub(crate) fn transfer(&self) -> Option<Transfer> {
        match self {
            Self::Http(_) => None,
            Self::Socket(req) => Some(req.transfer.clone()),
        }
    }
    pub(crate) fn complete(&mut self, response: &Value) {
        let Self::Socket(req) = self else { return };
        let Some(socket) = req.socket.take() else {
            return;
        };
        let Some(id) = response["id"].as_str().filter(|s| !s.is_empty()) else {
            *req.link.0.lock() = State::Fresh;
            return;
        };
        if response["status"] != "completed"
            || !response["error"].is_null()
            || !response["incomplete_details"].is_null()
        {
            *req.link.0.lock() = State::Fresh;
            return;
        }
        let previous = Previous {
            properties: req.properties.take(),
            prefix: req.prefix.clone(),
            id: id.into(),
            output: response["output"].as_array().cloned().unwrap_or_default(),
        };
        *req.link.0.lock() = State::Ready(Box::new(Ready { socket, previous }));
    }
}

pub(super) fn headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        "openai-beta",
        HeaderValue::from_static("responses_websockets=2026-02-06"),
    );
    headers.insert(
        header::USER_AGENT,
        HeaderValue::from_static(crate::USER_AGENT),
    );
    headers
}
pub(super) fn factory() -> HttpClientFactory {
    HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault).with_sensitive_header_protection()
}

// Copilot replays the semantic call, dropping some server-generated item
// decorations. Always compare call ID, tool name, namespace and arguments.
fn same_output(item: &Value, replay: &Value) -> bool {
    if item == replay {
        return true;
    }
    if item["type"] != replay["type"] {
        return false;
    }
    // Map the two provider representations of local tools. The SDK need
    // not persist server-only IDs, expiry and empty optional fields.
    if matches!(
        item["type"].as_str(),
        Some("custom_tool_call" | "function_call")
    ) {
        let name = if item["type"] == "custom_tool_call" {
            "input"
        } else {
            "arguments"
        };
        let namespace = |v: &Value| v["namespace"].is_null() || v["namespace"] == "functions";
        return item["status"].as_str().is_none_or(|v| v == "completed")
            && replay["status"].as_str().is_none_or(|v| v == "completed")
            && namespace(item)
            && namespace(replay)
            && ["name", "call_id", name]
                .iter()
                .all(|&key| item[key].is_string() && item[key] == replay[key]);
    }
    // Copilot can omit summary decorations while returning the same opaque
    // provider item. Never match a missing or changed encrypted block.
    if item["type"] == "reasoning" {
        return item["encrypted_content"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
            && item["encrypted_content"] == replay["encrypted_content"];
    }
    let mut a = item.clone();
    let mut b = replay.clone();
    for v in [&mut a, &mut b] {
        // Runtime omits empty token metadata on assistant commentary.
        // Compare only copies, never change the history sent on a full call.
        if v["type"] == "message"
            && v["role"] == "assistant"
            && let Some(parts) = v["content"].as_array_mut()
        {
            for part in parts.iter_mut().filter(|p| p["type"] == "output_text") {
                if let Some(fields) = part.as_object_mut() {
                    for key in ["logprobs", "annotations"] {
                        if fields.get(key).is_some_and(|value| {
                            value.is_null() || value.as_array().is_some_and(Vec::is_empty)
                        }) {
                            fields.remove(key);
                        }
                    }
                }
            }
        }
        if let Some(m) = v.as_object_mut() {
            m.remove("id");
            if m.get("status").is_some_and(|s| s == "completed") {
                m.remove("status");
            }
        }
    }
    a == b
}

impl Previous {
    // Codex core/src/client.rs::get_incremental_items. Here the previous
    // input is represented by the existing item digests, not a second copy
    // of the workspace's images. Never guess a prefix after compaction.
    fn offset(&self, properties: &Value, prefix: &Prefix, input: &[Value]) -> Option<usize> {
        if properties != &self.properties || self.output.is_empty() || self.id.is_empty() {
            return None;
        }
        let n = prefix.prior_len(&self.prefix)?;
        let end = n.checked_add(self.output.len())?;
        let replay = input.get(n..end)?;
        if end == input.len()
            || !self
                .output
                .iter()
                .zip(replay)
                .all(|(i, j)| same_output(i, j))
        {
            return None;
        }
        Some(end)
    }
}

#[cfg(test)]
pub(crate) fn simulated_delta<'a>(
    old: &Value,
    output: &[Value],
    next: &'a Value,
) -> Option<&'a [Value]> {
    let props = |v: &Value| {
        let mut p = v.clone();
        p.as_object_mut().unwrap().remove("input");
        p
    };
    let previous = Previous {
        properties: props(old),
        prefix: Prefix::new(old),
        output: output.to_vec(),
        id: "synthetic".into(),
    };
    let input = next["input"].as_array()?;
    let offset = previous.offset(&props(next), &Prefix::new(next), input)?;
    input.get(offset..)
}

impl TurnLink {
    pub(super) async fn start(
        &self,
        plan: &Plan,
        body: Value,
        prefix: &Prefix,
    ) -> Result<Transport> {
        self.request(
            provider(),
            plan.transport.clone(),
            plan.grant().await?,
            body,
            prefix,
        )
        .await
    }

    async fn request(
        &self,
        endpoint: Provider,
        http: impl HttpTransport,
        grant: SharedAuthProvider,
        mut body: Value,
        prefix: &Prefix,
    ) -> Result<Transport> {
        ensure!(
            body["store"] == false
                && body["stream"] == true
                && body["input"].is_array()
                && body.get("previous_response_id").is_none()
                && body.get("type").is_none(),
            "订阅请求无效"
        );
        let key = session_key(&body)?.to_owned();
        let mut items = body
            .as_object_mut()
            .and_then(|m| m.remove("input"))
            .context("缺少输入")?;
        let input = items.as_array_mut().context("无效输入")?;
        let total_items = input.len();
        let state = std::mem::replace(&mut *self.0.lock(), State::Sending);
        let http_only = matches!(state, State::Http);
        let last = match state {
            State::Ready(ready) if !ready.socket.is_closed().await => {
                // A changed history needs a complete request, not a
                // previous_response_id. Open a fresh Codex connection for
                // that request so later tools can still use deltas.
                let offset = ready.previous.offset(&body, prefix, input);
                if offset.is_none() && std::env::var_os("C3_DIAGNOSTICS").is_some() {
                    let reason = if body != ready.previous.properties {
                        "settings"
                    } else if prefix.prior_len(&ready.previous.prefix).is_none() {
                        "history"
                    } else {
                        "output"
                    };
                    eprintln!("Plan · fresh connection · reason={reason}");
                }
                offset.map(|n| (ready.socket, n, ready.previous.id))
            }
            State::Sending => anyhow::bail!("当前连接已有未完成的模型请求"),
            _ => None,
        };
        let properties = body.clone();
        let (mut socket, incremental) = if let Some((socket, n, id)) = last {
            input.drain(..n);
            body["previous_response_id"] = id.into();
            (socket, true)
        } else {
            let upgrade = if http_only {
                None
            } else {
                let ws = ResponsesWebsocketClient::new(endpoint, grant.clone());
                let mut extra = build_session_headers(Some(key), None);
                extra.extend(headers());
                let factory = factory();
                match tokio::time::timeout(
                    Duration::from_secs(12),
                    ws.connect(&factory, extra, HeaderMap::new(), None, None),
                )
                .await
                {
                    Ok(Ok(conn)) => Some(conn),
                    Ok(Err(ApiError::Transport(e @ TransportError::Http { status, .. })))
                        if matches!(status.as_u16(), 401 | 403 | 429) =>
                    {
                        return Err(transport_error(e));
                    }
                    Ok(Err(ApiError::Transport(TransportError::Policy(_)))) => {
                        anyhow::bail!("网络策略拒绝订阅连接")
                    }
                    _ => None,
                }
            };
            let Some(conn) = upgrade else {
                // Only a failed upgrade can fall back. No inference frame
                // has left the process. Never retry a possibly billed send.
                *self.0.lock() = State::Http;
                body["input"] = items;
                if std::env::var_os("C3_DIAGNOSTICS").is_some() {
                    eprintln!("Plan · HTTPS · items={total_items} · upgrade unavailable");
                }
                return responses(http, grant, body).await.map(Transport::Http);
            };
            (conn, false)
        };
        let sent_items = input.len();
        body["type"] = "response.create".into();
        body["input"] = items;
        let text = serde_json::to_string(&body)?;
        let transfer = Transfer {
            incremental,
            sent: text.len() as u64,
            sent_items,
            total_items,
        };
        if std::env::var_os("C3_DIAGNOSTICS").is_some() {
            eprintln!("Plan · {transfer}");
        }
        if let Err(error) = socket.send_raw_create(text, incremental).await {
            // Codex 在上传中断后关闭接收队列，但其中可能已有明确的限流或额度拒绝。
            // 未开始发送的旧帧已由 send_create 排空；策略错误仍优先返回。
            if matches!(error, ApiError::Stream(_)) {
                loop {
                    let frame = match socket.next_raw_event().await {
                        Ok(frame) => frame,
                        Err(ApiError::Stream(message)) if message.starts_with("close frame ") => {
                            let restart = message == "close frame 1012";
                            let error = translate(ApiError::Stream(message));
                            if restart {
                                let detail = error.to_string();
                                return Err(error.context(crate::router::UploadInterrupted(detail)));
                            }
                            return Err(error);
                        }
                        Err(_) => break,
                    };
                    let Ok(event) = serde_json::from_str::<Value>(&frame) else {
                        break;
                    };
                    if let Some(error) = crate::router::explicit_rejection(&event) {
                        return Err(error);
                    }
                    if matches!(event["type"].as_str(), Some("error" | "response.failed")) {
                        break;
                    }
                }
            }
            return Err(translate(error));
        }
        Ok(Transport::Socket(Box::new(Exchange {
            socket: Some(socket),
            link: self.clone(),
            properties,
            prefix: prefix.clone(),
            transfer,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::tests::{Mock, auth, body};
    use futures::SinkExt;
    use serde_json::json;
    use std::sync::atomic::Ordering;
    use tokio::net::TcpListener;
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    impl TurnLink {
        pub(crate) async fn interrupted_upload(
            &self,
            mut b: Value,
            rejection: Option<Value>,
            code: Option<u16>,
        ) -> Result<anyhow::Error> {
            use tokio::io::AsyncReadExt;
            use tokio_tungstenite::tungstenite::protocol::CloseFrame;
            codex_utils_rustls_provider::ensure_rustls_crypto_provider();
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let mut endpoint = provider();
            endpoint.base_url = format!("http://{}/v1", listener.local_addr()?);
            let http = Mock::default();
            let server = async {
                let mut socket = accept_async(listener.accept().await?.0).await?;
                // 只收首帧的开头，使发送方仍在分片上传。
                let mut head = [0; 32];
                socket.get_mut().read_exact(&mut head).await?;
                assert_eq!(head[0] & 0x80, 0);
                if let Some(e) = rejection {
                    socket.send(Message::text(e.to_string())).await?;
                }
                socket
                    .close(code.map(|code| CloseFrame {
                        code: code.into(),
                        reason: "private".into(),
                    }))
                    .await?;
                // 保持 TCP 连接直到客户端收到 Close，避免未读的上传数据导致 RST。
                Ok::<_, anyhow::Error>(socket)
            };
            let client = async {
                b["input"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"role":"user","content":"x".repeat(8*1024*1024)}));
                let prefix = Prefix::new(&b);
                let error = self
                    .request(endpoint.clone(), http.clone(), auth(), b, &prefix)
                    .await
                    .err()
                    .context("上传未被中断")?;
                assert_eq!(http.calls.load(Ordering::SeqCst), 0);
                Ok::<_, anyhow::Error>(error)
            };
            let (_, error) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::try_join!(server, client)
            })
            .await??;
            Ok(error)
        }
    }

    #[tokio::test]
    async fn interrupted_upload_preserves_only_confirmed_quota_errors() -> Result<()> {
        use crate::{metrics::LIMIT, router::Router, support::Fake};
        for (reason, code) in [
            (None, None),
            (Some(LIMIT), Some(1012u16)),
            (None, Some(1009)),
            (None, Some(1012)),
            (Some("rate_limit_exceeded"), Some(1009)),
        ] {
            let rejection = reason.map(|reason| {
                let mut e = json!({"type":"error","error":{"code":reason,"message":"private"}});
                if reason != LIMIT {
                    e["status"] = 429.into();
                }
                e
            });
            let router = Router::new("offline", Some(Arc::new(Fake::default())), 2);
            router.reserve()?;
            let error = TurnLink::default()
                .interrupted_upload(body(), rejection, code)
                .await?;
            router.note_failure(&error.to_string());
            assert!(!error.to_string().contains("private"));
            assert_eq!(
                router.available().is_err(),
                reason == Some(LIMIT),
                "{error}"
            );
            if let Some(reason) = reason {
                assert_eq!(crate::router::upstream_status(&error), Some(429), "{error}");
                assert!(error.to_string().contains(reason));
            }
            if let Some(code) = code
                && reason.is_none()
            {
                assert!(
                    error.to_string().contains(&format!("状态码 {code}")),
                    "{error}"
                );
            }
            assert_eq!(router.counts().0, 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn failed_response_before_upload_close_is_not_a_transport_break() -> Result<()> {
        use crate::{
            metrics::LIMIT,
            router::{Router, UploadInterrupted, upstream_status},
            support::Fake,
        };
        for (reason, status) in [
            ("rate_limit_exceeded", 429),
            ("slow_down", 429),
            ("unknown_error", 502),
            (LIMIT, 429),
        ] {
            let frame = json!({"type":"response.failed","response":{"id":"r","status":"failed","error":{
                "code":reason,"message":"private: rate limit reached","param":"private"}}});
            let error = TurnLink::default()
                .interrupted_upload(body(), Some(frame), Some(1012))
                .await?;
            assert_eq!(upstream_status(&error), Some(status), "{reason}: {error}");
            assert!(!error.is::<UploadInterrupted>() && !error.to_string().contains("private"));
            let router = Router::new("offline", Some(Arc::new(Fake::default())), 2);
            router.note_failure(&error.to_string());
            assert_eq!(router.available().is_err(), reason == LIMIT);
        }
        Ok(())
    }

    #[tokio::test]
    async fn mismatched_response_id_cannot_become_a_socket_continuation() -> Result<()> {
        invalid_continuation(vec![
            json!({"type":"response.created","response":{"id":"A"}}),
            json!({"type":"response.completed","response":{"id":"B","status":"completed","output":[{
                "type":"function_call","call_id":"one","name":"view","arguments":"{}","status":"completed"}]}}),
        ]).await
    }

    #[tokio::test]
    async fn conflicting_tool_namespace_cannot_become_a_socket_continuation() -> Result<()> {
        invalid_continuation(vec![
            json!({"type":"response.created","response":{"id":"B"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{
                "id":"tool","type":"function_call","call_id":"one","name":"view","namespace":"workspace"}}),
            json!({"type":"response.output_item.done","output_index":0,"item":{
                "id":"tool","type":"function_call","call_id":"one","name":"view","namespace":"functions","arguments":"{}","status":"completed"}}),
            json!({"type":"response.completed","response":{"id":"B"}}),
        ]).await
    }

    #[tokio::test]
    async fn websocket_failed_distinguishes_context_and_quota() -> Result<()> {
        for code in ["context_length_exceeded", "insufficient_quota"] {
            invalid_continuation(vec![
                json!({"type":"response.failed","response":{"id":"r","status":"failed",
                "error":{"code":code,"message":"private","param":"private"}}}),
            ])
            .await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn websocket_usage_limit_without_code_before_close() -> Result<()> {
        let event = json!({"type":"error","status":429,"error":{"type":"usage_limit_reached","message":"private","plan_type":"private"}});
        let error = TurnLink::default()
            .interrupted_upload(body(), Some(event), Some(1012))
            .await?;
        assert_eq!(crate::router::upstream_status(&error), Some(429), "{error}");
        assert!(
            error.to_string().contains("usage_limit_reached")
                && !error.to_string().contains("private")
        );
        assert!(!error.is::<crate::router::UploadInterrupted>());
        Ok(())
    }

    #[tokio::test]
    async fn websocket_rate_limit_received_after_upload_is_not_a_quota_pause() -> Result<()> {
        invalid_continuation(vec![json!({"type":"error","status":429,"error":{"type":"usage_limit_reached","message":"private","plan_type":"private"}})]).await?;
        invalid_continuation(vec![json!({"type":"error","status":429,"error":{"code":"rate_limit_exceeded","message":"private","param":"private"}})]).await
    }

    async fn invalid_continuation(events: Vec<Value>) -> Result<()> {
        let limited = events.last().is_some_and(|event| event["status"] == 429);
        let hint =
            events
                .last()
                .and_then(|event| match event["response"]["error"]["code"].as_str() {
                    Some("context_length_exceeded") => Some("上下文"),
                    Some("insufficient_quota") => Some("额度"),
                    _ => None,
                });
        use crate::router::{Branch, Router};
        struct Local(Provider);
        #[async_trait]
        impl Inference for Local {
            async fn open(&self, _: Value) -> Result<StreamBody> {
                anyhow::bail!("unexpected http")
            }
            async fn open_main(
                &self,
                request: Value,
                link: &TurnLink,
                prefix: &Prefix,
            ) -> Result<Transport> {
                link.request(self.0.clone(), Mock::default(), auth(), request, prefix)
                    .await
            }
        }
        codex_utils_rustls_provider::ensure_rustls_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut endpoint = provider();
        endpoint.base_url = format!("http://{}/v1", listener.local_addr()?);
        let link = TurnLink::default();
        let server = async {
            let mut socket = accept_async(listener.accept().await?.0).await?;
            socket.next().await.context("missing create")??;
            for event in events {
                socket.send(Message::text(event.to_string())).await?;
            }
            Ok::<_, anyhow::Error>(socket)
        };
        let client = async {
            let router = Router::new("test", Some(Arc::new(Local(endpoint))), 2);
            let profile = crate::support::models()?[0].profile("auto", "auto")?;
            let prepared = router.prepare(
                &profile,
                "one",
                json!({"model":profile.selected.model,"input":"hello","stream":true}),
                &Branch {
                    name: "main".into(),
                    ..Default::default()
                },
            )?;
            router.reserve()?;
            let mut download = prepared.open_for(Some(&link)).await?;
            let result = download.read_response().await;
            assert!(!matches!(&*link.0.lock(),State::Ready(ready) if ready.previous.id=="B"));
            assert!(result.is_err() && !download.monitor.complete());
            if let Some(hint) = hint {
                let error = result.as_ref().unwrap_err();
                assert!(error.to_string().contains(hint) && !error.to_string().contains("private"));
                assert!(!error.is::<crate::router::StreamInterrupted>());
                router.note_failure(&error.to_string());
                router.available()?;
            }
            if limited {
                let error = result.unwrap_err();
                assert_eq!(crate::router::upstream_status(&error), Some(429));
                assert!(!error.to_string().contains("private"));
                router.note_failure(&error.to_string());
                router.available()?;
                assert_eq!(router.counts().0, 1);
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::try_join!(server, client)
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn codex_socket_reuses_only_its_own_id_and_never_replays_a_broken_stream() -> Result<()> {
        codex_utils_rustls_provider::ensure_rustls_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut endpoint = provider();
        endpoint.base_url = format!("http://{}/v1", listener.local_addr()?);
        let http = Mock::default();
        let link = TurnLink::default();
        let call = |n| json!({"type":"function_call","call_id":format!("c{n}"),"name":"view","arguments":"{}","status":"completed"});
        let server = async {
            for first in [0, 2, 4] {
                let mut socket = accept_async(listener.accept().await?.0).await?;
                for n in first..first + 2 {
                    let request = socket.next().await.context("no frame")??;
                    let data: Value = serde_json::from_str(request.to_text()?)?;
                    ensure!(data["type"] == "response.create" && data["store"] == false);
                    if n == first {
                        ensure!(data.get("previous_response_id").is_none());
                        ensure!(data["input"][0]["role"] == "user");
                    } else {
                        ensure!(data["previous_response_id"] == format!("r{first}"));
                        ensure!(data["input"].as_array().unwrap().len() == 1);
                        ensure!(data["input"][0]["call_id"] == format!("c{first}"));
                    }
                    if n == 5 {
                        socket.close(None).await?;
                        break;
                    }
                    if n >= 3 {
                        let response = json!({"type":"response.completed","response":{"id":format!("r{n}"),"status":"completed","output":[call(n)]}});
                        socket.send(Message::text(response.to_string())).await?;
                        continue;
                    }
                    let mut item = call(n);
                    item["id"] = "tool".into();
                    for kind in ["response.output_item.added", "response.output_item.done"] {
                        socket
                            .send(Message::text(
                                json!({"type":kind,"output_index":0,"item":item}).to_string(),
                            ))
                            .await?;
                    }
                    let mut response = json!({"type":"response.completed","response":{"id":format!("r{n}"),"usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3}}});
                    match n {
                        0 => response["response"]["usage_metadata"] = json!({"amount":"0.125"}),
                        1 => {
                            response["response"]["input_transformations"] = json!([{"type":"reasoning","id":"rs-1","action":"removed","reason":"prefix_mismatch"}])
                        }
                        _ => response["response"]["input_transformations"] = json!([]),
                    };
                    socket
                        .send(Message::Text(response.to_string().into()))
                        .await?;
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        let client = async {
            let mut b = body();
            for n in 0..6 {
                if n == 2 || n == 4 {
                    b["input"][0]["content"] = json!(format!("changed after compaction {n}"));
                }
                let mut stream = link
                    .request(
                        endpoint.clone(),
                        http.clone(),
                        auth(),
                        b.clone(),
                        &Prefix::new(&b),
                    )
                    .await?;
                let transfer = stream.transfer().context("unexpected HTTP fallback")?;
                ensure!(transfer.incremental == (n % 2 == 1));
                let frame = stream.next().await.context("stream ended")?;
                if n == 5 {
                    ensure!(
                        frame
                            .unwrap_err()
                            .to_string()
                            .contains("Close 帧，无状态码")
                    );
                    ensure!(matches!(*link.0.lock(), State::Sending));
                    break;
                }
                let mut data: Value = serde_json::from_str(&frame?)?;
                if n < 3 {
                    let mut output = crate::wire::CompletedOutput::default();
                    output.complete_envelope(&mut data)?;
                    for _ in 0..2 {
                        data =
                            serde_json::from_str(&stream.next().await.context("missing output")??)?;
                        output.complete_envelope(&mut data)?;
                    }
                    assert_eq!(data["response"]["usage"]["total_tokens"], 3);
                }
                assert_eq!(data["response"]["output"][0]["call_id"], format!("c{n}"));
                if n == 0 {
                    assert_eq!(data["response"]["usage_metadata"]["amount"], "0.125");
                }
                stream.complete(&data["response"]);
                b["input"].as_array_mut().unwrap().extend([
                    call(n),
                    json!({"type":"function_call_output","call_id":format!("c{n}"),"output":"ok"}),
                ]);
            }
            ensure!(http.calls.load(Ordering::SeqCst) == 0);
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::try_join!(server, client)
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn independent_sockets_report_close_binary_and_eof_without_replay() -> Result<()> {
        use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
        codex_utils_rustls_provider::ensure_rustls_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut endpoint = provider();
        endpoint.base_url = format!("http://{}/v1", listener.local_addr()?);
        let http = Mock::default();
        let delta = r#"{"type":"response.output_text.delta","delta":"ok"}"#;
        let done = r#"{"type":"response.completed","response":{"status":"completed"}}"#;
        let server = async {
            for n in 0..3 {
                let mut first = accept_async(listener.accept().await?.0).await?;
                first.next().await.context("missing first request")??;
                let mut second = accept_async(listener.accept().await?.0).await?;
                second.next().await.context("missing second request")??;
                first.send(Message::text(delta)).await?;
                second.send(Message::text(delta)).await?;
                match n {
                    0 => {
                        first
                            .close(Some(CloseFrame {
                                code: CloseCode::Restart,
                                reason: "private detail".into(),
                            }))
                            .await?
                    }
                    1 => first.send(Message::Binary(vec![1u8].into())).await?,
                    _ => (),
                }
                drop(first);
                second.send(Message::text(done)).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let client = async {
            for cause in ["状态码 1012", "二进制帧", "未收到 Close 帧"] {
                let open = |branch| {
                    let mut request = body();
                    request["prompt_cache_key"] =
                        crate::wire::cache_key("test", "one", branch).into();
                    let endpoint = endpoint.clone();
                    let http = http.clone();
                    async move {
                        let prefix = Prefix::new(&request);
                        TurnLink::default()
                            .request(endpoint, http, auth(), request, &prefix)
                            .await
                    }
                };
                let mut first = open("main").await?;
                let mut second = open("compaction").await?;
                assert_eq!(first.next().await.unwrap()?, delta);
                assert_eq!(second.next().await.unwrap()?, delta);
                let err = first.next().await.unwrap().unwrap_err().to_string();
                ensure!(
                    err.contains(cause) && !err.contains("private detail"),
                    "{err}"
                );
                assert_eq!(second.next().await.unwrap()?, done);
            }
            ensure!(http.calls.load(Ordering::SeqCst) == 0);
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::try_join!(server, client)
        })
        .await??;
        Ok(())
    }

    #[test]
    fn delta_skips_old_images_but_never_skips_a_changed_input_or_tool() {
        let properties = json!({"model":"test","store":false,"prompt_cache_key":"session-a","tools":[{"name":"view"}]});
        let call = json!({"type":"function_call","status":"completed","id":"i","namespace":"functions","name":"view","call_id":"c","arguments":"{}"});
        let image = "data:image/png;base64,".to_string() + &"x".repeat(100_000);
        let first = json!({"input":[{"role":"user","content":"sample"},{"type":"function_call_output","call_id":"old","output":[{"type":"input_image","image_url":image}]}]});
        let last = Previous {
            properties: properties.clone(),
            prefix: Prefix::new(&first),
            id: "r".into(),
            output: vec![call.clone()],
        };
        let mut next = first;
        next["input"].as_array_mut().unwrap().extend([
            call,
            json!({"type":"function_call_output","call_id":"c","output":"ok"}),
        ]);
        next["input"][2].as_object_mut().unwrap().remove("id");
        next["input"][2].as_object_mut().unwrap().remove("status");
        let offset =
            |p: &Value, v: &Value| last.offset(p, &Prefix::new(v), v["input"].as_array().unwrap());
        assert_eq!(offset(&properties, &next), Some(3));
        let rest = &next["input"].as_array().unwrap()[3..];
        assert!(!serde_json::to_string(rest).unwrap().contains("data:image/"));
        assert_eq!(rest[0]["output"], "ok");
        for key in [
            "prompt_cache_key",
            "model",
            "tools",
            "reasoning",
            "instructions",
        ] {
            let mut changed = properties.clone();
            changed[key] = json!("different");
            assert_eq!(offset(&changed, &next), None);
        }
        for key in [
            "call_id",
            "name",
            "namespace",
            "arguments",
            "type",
            "status",
        ] {
            let mut changed = next.clone();
            changed["input"][2][key] = json!("changed");
            assert_eq!(offset(&properties, &changed), None);
        }
        next["input"][0]["content"] = json!("changed");
        assert_eq!(offset(&properties, &next), None);
        next["input"].as_array_mut().unwrap().truncate(1);
        assert_eq!(offset(&properties, &next), None);
    }
    #[test]
    fn compare_completed_calls_including_encrypted_items_without_guessing() {
        let call = json!({"type":"custom_tool_call","name":"apply_patch","namespace":"functions","input":"+x","call_id":"c","status":"completed","id":"i"});
        let mut replay =
            json!({"type":"custom_tool_call","name":"apply_patch","input":"+x","call_id":"c"});
        assert!(same_output(&call, &replay));
        replay["input"] = json!("+y");
        assert!(!same_output(&call, &replay));
        let one =
            json!({"type":"reasoning","id":"i","summary":[],"encrypted_content":"opaque-sample"});
        let mut two = json!({"type":"reasoning","encrypted_content":"opaque-sample"});
        assert!(same_output(&one, &two));
        two["encrypted_content"] = json!("changed");
        assert!(!same_output(&one, &two));
    }
    #[test]
    fn commentary_must_match_except_empty_token_metadata() {
        let item = json!({"type":"message","role":"assistant","phase":"commentary","id":"sample",
            "content":[{"type":"output_text","text":"正在检查","annotations":[],"logprobs":[]}]});
        let replay = json!({"type":"message","role":"assistant","phase":"commentary",
            "content":[{"type":"output_text","text":"正在检查"}]});
        assert!(same_output(&item, &replay));
        for pointer in ["/phase", "/role", "/content/0/text", "/content/0/type"] {
            let mut other = replay.clone();
            *other.pointer_mut(pointer).unwrap() = json!("changed");
            assert!(!same_output(&item, &other));
        }
        for field in ["logprobs", "annotations"] {
            let mut other = replay.clone();
            other["content"][0][field] = json!([{"example":true}]);
            assert!(!same_output(&item, &other));
        }
    }
}
