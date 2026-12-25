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
        HeaderValue::from_static(concat!("Copilot-Codex-Cli/", env!("CARGO_PKG_VERSION"))),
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
        socket
            .send_raw_create(text, incremental)
            .await
            .map_err(translate)?;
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
            for first in [0, 2] {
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
                    if n == 3 {
                        socket.close(None).await?;
                        break;
                    }
                    let response = json!({"type":"response.completed","response":{"id":format!("r{n}"),"status":"completed","output":[call(n)]}});
                    socket
                        .send(Message::Text(response.to_string().into()))
                        .await?;
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        let client = async {
            let mut b = body();
            for n in 0..4 {
                if n == 2 {
                    b["input"][0]["content"] = json!("changed after compaction");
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
                if n == 3 {
                    ensure!(frame.is_err() && matches!(*link.0.lock(), State::Sending));
                    break;
                }
                let data: Value = serde_json::from_str(&frame?)?;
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
