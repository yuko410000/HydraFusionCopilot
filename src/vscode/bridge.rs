use super::{
    inference::Handler,
    models::{Catalog, needs_restored_tier},
    picker::{Change, Choice},
};
use crate::{fusion::FusionNotice, runtime};
use anyhow::{Context, Result, ensure};
use copilot_sdk::{Client, ClientMode};
use futures::{Stream, StreamExt, stream::FuturesUnordered};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashMap, env, sync::Arc, time::Duration};
use tokio::io::{
    self, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};

// VS Code 和 Rust SDK 各自从小整数开始编号。只平移 Rust 主动发出的请求，
// Runtime 发起的回调有独立的 ID 空间，回执必须保持原值。
const SDK_BASE: u64 = 1 << 40;
const MAX_FRAME: usize = 128 * 1024 * 1024;

#[derive(Deserialize)]
struct Envelope<'a> {
    method: Option<&'a str>,
    id: Option<u64>,
}

fn frames(input: impl AsyncRead + Unpin) -> impl Stream<Item = Result<Vec<u8>>> {
    futures::stream::try_unfold(BufReader::new(input), |mut input| async move {
        let mut header = Vec::new();
        let mut length = None;
        let mut head = (&mut input).take(8192);
        loop {
            let start = header.len();
            let n = head.read_until(b'\n', &mut header).await?;
            if start == 0 && n == 0 {
                return Ok(None);
            }
            ensure!(n > 0 && header.ends_with(b"\r\n"), "SDK 帧头过长或不完整");
            if n == 2 {
                break;
            }
            let line = std::str::from_utf8(&header[start..])?;
            let (name, value) = line.split_once(':').context("SDK 帧头格式无效")?;
            if name.eq_ignore_ascii_case("content-length") {
                ensure!(length.is_none(), "SDK 帧长度重复");
                length = Some(value.trim().parse::<usize>()?);
            }
        }
        let size = length.context("缺少 SDK 帧长度")?;
        ensure!((1..=MAX_FRAME).contains(&size), "SDK 帧长度超出限制");
        let mut bytes = Vec::with_capacity(size.min(64 * 1024));
        (&mut input)
            .take(size as u64)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(bytes.len() == size, "SDK 帧意外结束");
        Ok(Some((bytes, input)))
    })
}

async fn write(output: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> Result<()> {
    output
        .write_all(format!("Content-Length: {}\r\n\r\n", bytes.len()).as_bytes())
        .await?;
    output.write_all(bytes).await?;
    output.flush().await?;
    Ok(())
}

fn replace_id(bytes: &[u8], id: u64) -> Result<Vec<u8>> {
    let mut rpc: Value = serde_json::from_slice(bytes)?;
    rpc["id"] = id.into();
    Ok(serde_json::to_vec(&rpc)?)
}

enum Pending {
    List {
        session: bool,
    },
    Selection {
        change: Change,
        restore: Option<Value>,
    },
    Current(String),
    Close {
        session: String,
        delete: bool,
    },
}

// Runtime 持久化 contextTier，但不会保存宿主提供的窗口上限。VS Code 冷恢复时
// 常常只给 sessionId，必须等原生选择恢复后，再按实际档位补回预算。
async fn restore_budget(
    sdk: &Client,
    catalog: &Catalog,
    session_id: String,
    limits: Value,
) -> Result<Value> {
    let current = sdk
        .call(
            "session.model.getCurrent",
            Some(json!({"sessionId":session_id,"applyManagedDefaults":false})),
        )
        .await?;
    let mut patch = json!({
        "sessionId":session_id, "model":current["modelId"],
        "inference":{"contextTier":current["contextTier"],"capabilities":{"limits":limits}}
    });
    if !catalog.request("session.options.update", &mut patch)? {
        return Ok(current);
    }
    if current["modelId"] == patch["model"] {
        patch.as_object_mut().unwrap().remove("model");
    }
    let updated = sdk.call("session.options.update", Some(patch)).await?;
    ensure!(
        updated["success"] == true,
        "Copilot 未接受恢复后的上下文预算"
    );
    Ok(current)
}

fn project(choice: &Choice, result: &mut Value) {
    choice.project(result, "modelId");
    if let Some(state) = result.get_mut("modelState") {
        choice.project(state, "modelId");
    }
}

pub(super) async fn run(
    host_in: impl AsyncRead + Unpin,
    mut host_out: impl AsyncWrite + Unpin,
    child_in: impl AsyncRead + Unpin,
    mut child_out: impl AsyncWrite + Unpin,
    mut handler: Handler,
) -> Result<()> {
    let (sdk_pipe, relay_pipe) = io::duplex(128 * 1024);
    let (reader, writer) = io::split(sdk_pipe);
    let (from_sdk, mut to_sdk) = io::split(relay_pipe);
    let sdk = Arc::new(Client::from_streams(
        ClientMode::CodingAgent,
        reader,
        writer,
        env::current_dir()?,
    )?);
    handler.fusion.sdk = Arc::downgrade(&sdk);
    let handler = Arc::new(handler);
    let catalog = &handler.models;
    sdk.install_model_handler(handler.clone())?;
    let register = async {
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            sdk.rpc().llm_inference().set_provider(),
        )
        .await
        .context("注册 Copilot 模型回调超时")??;
        ensure!(result.success, "Copilot 未接受模型回调，已停止启动");
        Ok::<_, anyhow::Error>(())
    };
    let host = frames(host_in);
    let child = frames(child_in);
    let callbacks = frames(from_sdk);
    tokio::pin!(host, child, callbacks, register);
    let mut connect_id = None;
    let mut handshake: Option<Vec<u8>> = None;
    let mut ready = false;
    let mut pending = HashMap::new();
    let mut deferred: HashMap<String, Option<Choice>> = HashMap::new();
    let mut restoring = FuturesUnordered::new();
    loop {
        tokio::select! {
            // 等 Runtime 接受回调后才向 VS Code 确认握手，避免首个请求抢先走 GitHub。
            result = &mut register, if handshake.is_some() => {
                result?;
                write(&mut host_out, &handshake.take().context("缺少 SDK 握手")?).await?;
                ready = true;
            }
            Some((id, bytes, result)) = restoring.next(), if !restoring.is_empty() => {
                let reply: Vec<u8> = match result {
                    Ok(Ok(())) => bytes,
                    Ok(Err(error)) => serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,"error":{
                        "code":-32603,"message":format!("无法恢复 Copilot 上下文预算：{error}")}}))?,
                    Err(_) => serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,"error":{
                        "code":-32603,"message":"恢复 Copilot 上下文预算超时"}}))?,
                };
                write(&mut host_out, &reply).await?;
            }
            next = host.next(), if handshake.is_none() => {
                let Some(mut bytes) = next.transpose()? else { return Ok(()) };
                let Envelope { method, id } = serde_json::from_slice(&bytes)?;
                if let Some(method) = method {
                    ensure!(id.is_none_or(|id| id < SDK_BASE), "VS Code 请求 ID 超出支持范围");
                    if method == "connect" {
                        ensure!(!ready && connect_id.is_none(), "SDK 重复握手");
                        connect_id = Some(id.context("SDK 握手缺少 ID")?);
                    } else if method == "llmInference.setProvider" {
                        anyhow::bail!("当前 VS Code 同时配置了另一模型请求处理器，请关闭冲突的本地模型设置");
                    } else if matches!(method, "session.detach" | "session.delete") {
                        let rpc: Value = serde_json::from_slice(&bytes)?;
                        if let (Some(id), Some(session)) = (id, rpc["params"]["sessionId"].as_str()) {
                            pending.insert(id,Pending::Close {session:session.into(),delete:method=="session.delete"});
                        }
                    } else if method == "session.model.getCurrent" {
                        let rpc: Value = serde_json::from_slice(&bytes)?;
                        if let (Some(id), Some(session)) = (id,rpc["params"]["sessionId"].as_str()) {
                            pending.insert(id,Pending::Current(session.into()));
                        }
                    } else if matches!(method, "models.list" | "session.model.list") {
                        pending.insert(id.context("模型目录请求缺少 ID")?, Pending::List {
                            session: method == "session.model.list"
                        });
                    } else if matches!(method, "session.create" | "session.resume"
                        | "session.model.switchTo" | "session.options.update" | "session.model.setReasoningEffort") {
                        ensure!(ready, "模型回调尚未注册，拒绝启动会话");
                        let mut rpc: Value = serde_json::from_slice(&bytes)?;
                        let params = &rpc["params"];
                        let restore = (method == "session.resume" && needs_restored_tier(params))
                            .then(||params["inference"]["capabilities"]["limits"].clone());
                        let selection = handler.picker.prepare(catalog,method,&mut rpc["params"])
                            .and_then(|change| {
                                let modified = catalog.request(method, &mut rpc["params"])?;
                                Ok((change,modified))
                            });
                        match selection {
                            Ok((change,modified)) => {
                                if let Some(change) = change {
                                    if change.effort_only {
                                        rpc["method"] = "session.model.switchFusionTier".into();
                                    }
                                    pending.insert(id.context("模型选择请求缺少 ID")?,Pending::Selection{change,restore});
                                    bytes = serde_json::to_vec(&rpc)?;
                                } else if modified {
                                    bytes = serde_json::to_vec(&rpc)?;
                                }
                            }
                            Err(error) => {
                                let response = json!({"jsonrpc":"2.0","id":id,
                                    "error":{"code":-32602,"message":error.to_string()}});
                                write(&mut host_out, &serde_json::to_vec(&response)?).await?;
                                continue;
                            }
                        }
                    }
                }
                write(&mut child_out, &bytes).await?;
            }
            next = child.next() => {
                let Some(mut bytes) = next.transpose()? else { return Ok(()) };
                let Envelope { method, id } = serde_json::from_slice(&bytes)?;
                if method.is_some_and(|m| m.starts_with("llmInference.")) {
                    write(&mut to_sdk, &bytes).await?;
                    continue;
                }
                if method == Some("session.event") {
                    let mut rpc: Value = serde_json::from_slice(&bytes)?;
                    let params = &rpc["params"];
                    let event = &params["event"];
                    if let (Some(session), Some(kind)) = (params["sessionId"].as_str(), event["type"].as_str())
                        && let Some(notice) = handler.fusion.observe(session, kind, &event["data"]) {
                        let (kind, data) = match notice {
                            FusionNotice::Error(message) => ("session.error", json!({"errorType":"query","message":message})),
                            FusionNotice::Warning(message) => ("session.warning", json!({"warningType":"hook_output","message":message})),
                        };
                        let notification = json!({"jsonrpc":"2.0","method":"session.event","params":{
                            "sessionId":session, "event":{
                                "id":uuid::Uuid::new_v4().to_string(),"timestamp":event["timestamp"],
                                "parentId":event["parentId"],"ephemeral":true,"type":kind,"data":data
                            }
                        }});
                        write(&mut host_out, &serde_json::to_vec(&notification)?).await?;
                    }
                    if let Some(session) = params["sessionId"].as_str() {
                        if event["type"] == "session.idle" && let Some(message) = handler.picker.notice(session) {
                            // VS Code 将本地回调的 hook_output 显示为独立警告，不写入模型历史。
                            let notice = json!({"jsonrpc":"2.0","method":"session.event","params":{
                                "sessionId":session,"event":{
                                    "id":uuid::Uuid::new_v4().to_string(),"timestamp":event["timestamp"],
                                    "parentId":event["parentId"],"ephemeral":true,"type":"session.warning",
                                    "data":{"warningType":"hook_output","message":message}
                                }
                            }});
                            write(&mut host_out, &serde_json::to_vec(&notice)?).await?;
                        }
                        if event["agentId"].is_null() && event["type"] == "session.model_deselected" {
                            deferred.remove(session);
                            handler.picker.commit(session,None)?;
                        }
                        if event["agentId"].is_null() && event["type"] == "session.auto_tier_switch_failed"
                            && let Some(choice) = handler.picker.current(session).filter(Choice::fusion) {
                            let state = json!({"modelId":"auto","autoTier":event["data"]["effectiveAutoTier"]});
                            let restored = if state["autoTier"].is_null() {None} else {Choice::sync(Some(choice),&state)};
                            handler.picker.commit(session,restored)?;
                        }
                        if event["agentId"].is_null() && matches!(event["type"].as_str(),Some("session.model_change"|"session.start")) {
                            let field = if event["type"]=="session.start" {"selectedModel"} else {"newModel"};
                            if let Some(id) = event["data"][field].as_str()
                                && let Some(choice) = deferred.get(session)
                                && choice.as_ref().is_none_or(|c| c.matches(id)) {
                                handler.picker.commit(session,choice.clone())?;
                                deferred.remove(session);
                            }
                            let selection = pending.values().find_map(|p| match p {
                                Pending::Selection{change,..} if change.session.as_deref()==Some(session) => Some(change.choice.clone()),
                                _ => None,
                            }).unwrap_or_else(||handler.picker.current(session));
                            if let Some(choice) = selection {
                                choice.project(&mut rpc["params"]["event"]["data"],field);
                                bytes = serde_json::to_vec(&rpc)?;
                            }
                        }
                    }
                } else if let (None, Some(id)) = (method, id) {
                    if id >= SDK_BASE {
                        write(&mut to_sdk, &replace_id(&bytes, id - SDK_BASE)?).await?;
                        continue;
                    }
                    if Some(id) == connect_id {
                        connect_id = None;
                        let rpc: Value = serde_json::from_slice(&bytes)?;
                        if rpc.get("error").is_none() {
                            ensure!(rpc["result"]["protocolVersion"] == runtime::PROTOCOL,
                                "不兼容的 Copilot SDK 协议，未启用订阅推理");
                            handshake = Some(bytes);
                            continue;
                        }
                    } else if let Some(request) = pending.remove(&id) {
                        let mut rpc: Value = serde_json::from_slice(&bytes)?;
                        if let Some(result) = rpc.get_mut("result") {
                            match request {
                                Pending::List {session} => {
                                    catalog.list(session, result)?;
                                    bytes = serde_json::to_vec(&rpc)?;
                                }
                                Pending::Current(session) => {
                                    if let Some(choice) = handler.picker.current(&session) {
                                        project(&choice,result);
                                        bytes = serde_json::to_vec(&rpc)?;
                                    }
                                }
                                Pending::Close{session,delete} => {
                                    deferred.remove(&session);
                                    handler.fusion.clear(&session);
                                    if delete {
                                        handler.picker.commit(&session,None)?;
                                    } else {
                                        handler.picker.detach(&session);
                                    }
                                }
                                Pending::Selection {change,..} if result["deferred"]==true => {
                                    if let Some(session) = change.session {
                                        deferred.insert(session,change.choice);
                                    }
                                }
                                Pending::Selection {change,restore} if change.applied(result) => {
                                    let session = change.session.or_else(||result["sessionId"].as_str().map(str::to_owned))
                                        .context("Runtime 未返回模型选择所属会话")?;
                                    deferred.remove(&session);
                                    let mut choice = change.choice;
                                    if let Some(limits) = restore {
                                        let restore = restore_budget(&sdk, catalog, session.clone(), limits);
                                        let picker = handler.picker.clone();
                                        restoring.push(async move {
                                            let apply = async {
                                                let current = restore.await?;
                                                choice = Choice::sync(choice,&current);
                                                picker.commit(&session,choice)
                                            };
                                            (id, bytes, tokio::time::timeout(Duration::from_secs(10),apply).await)
                                        });
                                        continue;
                                    }
                                    if result["modelState"]["modelId"].is_string() {
                                        choice = Choice::sync(choice,&result["modelState"]);
                                    } else if let Some(id) = result["modelId"].as_str() {
                                        choice = choice.filter(|c|c.matches(id));
                                    }
                                    if let Some(c) = &choice {
                                        if change.effort_only {
                                            *result = json!({"reasoningEffort":result["pendingFusionTier"].as_str().or(result["effectiveFusionTier"].as_str())});
                                        } else {
                                            project(c,result);
                                        }
                                        bytes = serde_json::to_vec(&rpc)?;
                                    }
                                    if let Err(e) = handler.picker.commit(&session,choice) {
                                        handler.picker.detach(&session);
                                        bytes = serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,"error":{
                                            "code":-32603,"message":format!("无法保存模型速度，请重新选择：{e}")}}))?;
                                    }
                                }
                                Pending::Selection {..} => (),
                            }
                        }
                    }
                }
                write(&mut host_out, &bytes).await?;
            }
            next = callbacks.next() => {
                let mut bytes = next.context("Copilot 模型回调连接已断开")??;
                let Envelope { method, id } = serde_json::from_slice(&bytes)?;
                if let (Some(_), Some(id)) = (method, id) {
                    bytes = replace_id(&bytes, SDK_BASE + id)?;
                }
                write(&mut child_out, &bytes).await?;
            }
        }
    }
}
