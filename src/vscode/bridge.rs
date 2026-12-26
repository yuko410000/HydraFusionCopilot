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
use std::{
    collections::{HashMap, HashSet, VecDeque},
    env,
    sync::Arc,
    time::Duration,
};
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

pub(super) fn frames(input: impl AsyncRead + Unpin) -> impl Stream<Item = Result<Vec<u8>>> {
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

pub(super) async fn write(output: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> Result<()> {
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
        owner: Option<String>,
    },
    Policy(String),
    Selection {
        change: Change,
        restore: Option<Value>,
        switch_auto: bool,
    },
    Current(String),
    FusionTier {
        session: String,
        requested: String,
        auto: bool,
    },
    QueueMutation {
        session: String,
        through: u64,
        confirmation: &'static str,
    },
    QueueSnapshot {
        session: String,
        through: u64,
    },
    RemoveQueued {
        session: String,
        item: Option<String>,
        through: u64,
        confirmation: Option<&'static str>,
    },
    Close {
        session: String,
        delete: bool,
    },
}

fn switching(pending: &HashMap<u64, Pending>, session: &str) -> bool {
    pending.values().any(|request| {
        matches!(request,Pending::Selection{change,..}
        if change.switching && change.session.as_deref()==Some(session))
    })
}

// 切换事件可能先于 deferred 回执。按发送顺序保留每一项，回执到达后改用队列 ID。
struct QueuedChange {
    order: u64,
    request: Option<u64>,
    item: Option<String>,
    change: Change,
    uncertain: bool,
}

struct QueueEdit {
    revision: u64,
    through: u64,
    query: Option<u64>,
    check_on_drain: bool,
}

fn pending_positions(result: &Value) -> Result<HashMap<String, usize>> {
    result["items"]
        .as_array()
        .context("缺少排队列表")?
        .iter()
        .enumerate()
        .map(|(index, item)| {
            item["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|id| (id.to_owned(), index))
                .context("缺少排队项标识")
        })
        .collect()
}

async fn check_pending(
    sdk: Arc<Client>,
    session: String,
    revision: u64,
    reply: Option<Vec<u8>>,
) -> (String, u64, Option<Vec<u8>>, Result<()>) {
    let read = || async {
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            sdk.call(
                "session.queue.pendingItems",
                Some(json!({"sessionId":session,"_queueRevision":revision})),
            ),
        )
        .await
        .context("等待排队列表超时")?
        .context("无法读取排队列表")?;
        pending_positions(&result).map(drop)
    };
    let result = match read().await {
        Err(first) if reply.is_some() => read()
            .await
            .with_context(|| format!("排队列表复核失败，首次错误：{first}")),
        result => result,
    };
    (session, revision, reply, result)
}

fn reconcile(
    switches: &mut VecDeque<QueuedChange>,
    session: &str,
    through: u64,
    positions: &HashMap<String, usize>,
) {
    let covered =
        |q: &QueuedChange| q.change.session.as_deref() == Some(session) && q.order <= through;
    let unresolved = switches.iter().any(|q| covered(q) && q.item.is_none());
    switches.retain_mut(|q| {
        if !covered(q) {
            return true;
        }
        let Some(item) = &q.item else {
            return true;
        };
        q.uncertain = unresolved;
        positions.contains_key(item)
    });
    // 可见位置包含普通消息，不能把 moveItem.toPosition 当作模型数组的下标。
    if !unresolved {
        switches.make_contiguous().sort_by_key(|q| {
            q.item
                .as_ref()
                .filter(|_| covered(q))
                .and_then(|id| positions.get(id))
                .copied()
                .unwrap_or(usize::MAX)
        });
    }
}

fn selection_error(id: u64, error: &anyhow::Error) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(
        &json!({"jsonrpc":"2.0","id":id,"error":{
        "code":-32603,"message":format!("无法保存模型选择，请重新选择：{error}")}}),
    )?)
}

async fn warn(
    output: &mut (impl AsyncWrite + Unpin),
    session: &str,
    event: &Value,
    message: &str,
) -> Result<()> {
    // hook_output 是独立的临时警告，不写入模型历史。
    let warning = json!({"jsonrpc":"2.0","method":"session.event","params":{
        "sessionId":session,"event":{"id":uuid::Uuid::new_v4().to_string(),
        "timestamp":event["timestamp"],"parentId":event["parentId"],"ephemeral":true,
        "type":"session.warning","data":{"warningType":"hook_output","message":message}}}});
    write(output, &serde_json::to_vec(&warning)?).await
}

async fn commit_event(
    output: &mut (impl AsyncWrite + Unpin),
    handler: &Handler,
    session: &str,
    event: &Value,
    choice: Option<Choice>,
) -> Result<()> {
    if let Err(error) = handler.picker.commit(session, choice) {
        handler.picker.detach(session);
        eprintln!("无法保存模型选择：{error}");
        warn(output, session, event, "无法保存模型选择，请重新选择。").await?;
    }
    Ok(())
}

// Runtime 持久化 contextTier，但不会保存宿主提供的窗口上限。VS Code 冷恢复时
// 常常只给 sessionId，必须等原生选择恢复后，再按实际档位补回预算。
async fn restore_budget(
    sdk: &Client,
    catalog: &Catalog,
    picker: &super::picker::Picker,
    id: u64,
    mut switching: tokio::sync::watch::Receiver<bool>,
    session_id: String,
    limits: Value,
) -> Result<Value> {
    let current = sdk
        .call(
            "session.model.getCurrent",
            Some(json!({"sessionId":session_id,"applyManagedDefaults":false})),
        )
        .await?;
    // 已转发的同会话切窗可能尚未回执。成功时旧恢复作废，失败才继续补原预算。
    if switching.wait_for(|busy| !*busy).await.is_err() || !picker.restoring(&session_id, id) {
        return Ok(current);
    }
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
    let mut native_models = HashMap::<String, HashSet<String>>::new();
    let mut switches = VecDeque::<QueuedChange>::new();
    let mut switch_order = 0;
    let mut queue_edits = HashMap::<String, QueueEdit>::new();
    let mut restoring = FuturesUnordered::new();
    let mut removals = FuturesUnordered::new();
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
            Some((session, revision, reply, result)) = removals.next(), if !removals.is_empty() => {
                let session:String=session;
                let reply:Option<Vec<u8>> = reply;
                if let Some(edit)=queue_edits.get_mut(&session).filter(|edit|edit.revision==revision) {
                    edit.query=None;
                    if let Err(e)=result {
                        edit.check_on_drain=reply.is_some();
                        eprintln!("无法核对 Runtime 队列，已停用未确认的模型选择：{e}");
                    }
                }
                if let Some(reply)=reply {write(&mut host_out, &reply).await?;}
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
                    } else if matches!(method,"session.queue.removeMostRecent"|"session.queue.pendingItems"|"session.queue.moveItem") {
                        let rpc:Value=serde_json::from_slice(&bytes)?;
                        if let (Some(id),Some(session))=(id,rpc["params"]["sessionId"].as_str())
                            && switches.iter().any(|q|q.change.session.as_deref()==Some(session)
                                && (q.item.is_some() || q.request.is_some())
                                && (method!="session.queue.moveItem" || q.request.is_some() || q.item.as_deref()==rpc["params"]["id"].as_str())) {
                            pending.insert(id,if method=="session.queue.pendingItems" {
                                Pending::QueueSnapshot{session:session.into(),through:switch_order}
                            } else {
                                let confirmation=if method=="session.queue.moveItem" {"changed"} else {"removed"};
                                Pending::QueueMutation{session:session.into(),through:switch_order,confirmation}
                            });
                        }
                    } else if matches!(method,"session.model.switchFusionTier" | "session.model.switchAutoTier") {
                        let rpc:Value=serde_json::from_slice(&bytes)?;
                        let params=&rpc["params"];
                        let auto=method=="session.model.switchAutoTier";
                        let requested = params[if auto {"autoTier"} else {"fusionTier"}].as_str();
                        if let (Some(id),Some(session),Some(tier))=(id,params["sessionId"].as_str(),requested)
                            && handler.picker.current(session).is_some_and(|c|c.fusion()) {
                            pending.insert(id,Pending::FusionTier{session:session.into(),requested:tier.into(),auto});
                        }
                    } else if matches!(method, "session.queue.removeAt" | "session.queue.clear" | "session.abort" | "session.interruptMainTurn") {
                        let rpc: Value = serde_json::from_slice(&bytes)?;
                        if let (Some(id),Some(session)) = (id,rpc["params"]["sessionId"].as_str()) {
                            let removal = match method {
                                "session.queue.removeAt" => rpc["params"]["id"].as_str().map(|item| (Some(item.to_owned()),Some("removed"))),
                                "session.queue.clear" => Some((None,None)),
                                "session.abort" => Some((None,Some("success"))),
                                "session.interruptMainTurn" if rpc["params"]["flushQueued"] != true => Some((None,Some("interrupted"))),
                                _ => None,
                            };
                            if let Some((item,confirmation)) = removal {
                                pending.insert(id,Pending::RemoveQueued{session:session.into(),item,through:switch_order,confirmation});
                            }
                        }
                    } else if matches!(method,"session.model.getCurrent"|"session.model.getSelectionPolicy") {
                        let rpc: Value = serde_json::from_slice(&bytes)?;
                        if let (Some(id), Some(session)) = (id,rpc["params"]["sessionId"].as_str()) {
                            pending.insert(id,if method=="session.model.getCurrent"{Pending::Current(session.into())}else{Pending::Policy(session.into())});
                        }
                    } else if matches!(method, "models.list" | "session.model.list") {
                        let rpc:Value=serde_json::from_slice(&bytes)?;
                        pending.insert(id.context("模型目录请求缺少 ID")?, Pending::List {
                            session: method == "session.model.list",
                            owner:rpc["params"]["sessionId"].as_str().map(str::to_owned),
                        });
                    } else if matches!(method, "session.create" | "session.resume"
                        | "session.model.switchTo" | "session.options.update" | "session.model.setReasoningEffort") {
                        ensure!(ready, "模型回调尚未注册，拒绝启动会话");
                        let mut rpc: Value = serde_json::from_slice(&bytes)?;
                        let params = &rpc["params"];
                        let switch_auto=method=="session.model.switchTo" && params["modelId"]=="auto"
                            && params["providerId"].is_null() && params["autoTier"].is_null();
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
                                    let id = id.context("模型选择请求缺少 ID")?;
                                    if change.switching {
                                        if let Some(session)=change.session.as_deref(){handler.picker.switching(session,true);}
                                        switch_order += 1;
                                        switches.push_back(QueuedChange { order:switch_order, request:Some(id), item:None, change:change.clone(), uncertain:false });
                                    }
                                    pending.insert(id,Pending::Selection{change,restore,switch_auto});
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
                    if let Some(session) = params["sessionId"].as_str()
                        && let Some(notice) = handler.fusion.event(session, event) {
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
                        if event["agentId"].is_null() && event["type"] == "session.idle" && let Some(message) = handler.picker.notice(session) {
                            warn(&mut host_out,session,event,&message).await?;
                        }
                        if event["agentId"].is_null() && event["type"] == "session.model_deselected" {
                            switches.retain(|q| q.change.session.as_deref()!=Some(session));
                            commit_event(&mut host_out,&handler,session,event,None).await?;
                        }
                        if event["agentId"].is_null() && event["type"] == "session.auto_tier_switch_failed"
                            && let Some(choice) = handler.picker.current(session).filter(Choice::fusion) {
                            let state = json!({"modelId":"auto","autoTier":event["data"]["effectiveAutoTier"]});
                            let restored = if state["autoTier"].is_null() {None} else {Choice::sync(Some(choice),&state)};
                            commit_event(&mut host_out,&handler,session,event,restored).await?;
                        }
                        if event["agentId"].is_null() && matches!(event["type"].as_str(),Some("session.model_change"|"session.start")) {
                            let field = if event["type"]=="session.start" {"selectedModel"} else {"newModel"};
                            if event["type"]=="session.model_change" && event["data"]["cause"].is_null()
                                && let Some(id) = event["data"][field].as_str() {
                                let matches=|q:&QueuedChange|q.change.session.as_deref()==Some(session) && q.change.matches(id);
                                // 队列移动已发出但还没回执，不能用旧顺序认领提前到达的事件。
                                for request in pending.values() {
                                    if let Pending::QueueMutation{session:owner,through,confirmation:"changed"}=request
                                        && owner==session {
                                        for q in switches.iter_mut().filter(|q| q.order<=*through && matches(q)) {
                                            q.uncertain=true;
                                        }
                                    }
                                }
                                if id=="auto" && event["data"]["previousModel"]=="auto"
                                    && event["data"]["source"]=="sdk"
                                    && (Choice::ordinary_auto(&event["data"]["autoTier"])
                                        || event["data"].get("autoTier")==Some(&Value::Null))
                                    && matches!(event["data"]["previousAutoTier"].as_str(), Some("hydrafusion"|"hydrafusion-max"))
                                    && handler.picker.current(session).is_some_and(|c| c.fusion()) {
                                    // 普通 Auto 只在原生切换已生效时清除 Fusion 速度偏好。
                                    handler.fusion.clear_ended(session);
                                    commit_event(&mut host_out,&handler,session,event,None).await?;
                                // 同型号的早期选择未核销，不能越过它认领后来的 Fast。
                                } else if let Some(index)=switches.iter().position(matches)
                                    && !switches[index].uncertain
                                    && let Some(queued)=switches.remove(index) {
                                    if queued.change.switches_to_regular_model() {
                                        handler.fusion.clear_ended(session);
                                    }
                                    // 同型号重选可能先发不含档位的 auto → auto 事件，等本次 RPC 的权威快照。
                                    let awaiting_auto=id=="auto" && event["data"]["previousModel"]=="auto"
                                        && event["data"].get("autoTier").is_none()
                                        && queued.request.and_then(|key|pending.get(&key)).is_some_and(|request|
                                            matches!(request,Pending::Selection{switch_auto:true,..}));
                                    if !awaiting_auto {
                                        commit_event(&mut host_out,&handler,session,event,queued.change.choice).await?;
                                    }
                                } else if event["data"]["source"]=="sdk" && switches.iter().any(|q|
                                    q.uncertain && q.item.is_some() && q.change.switches_to_regular_model() && matches(q)) {
                                    // 事件确认了普通型号，但无法据此认领队列项或恢复 Fast。
                                    handler.fusion.clear_ended(session);
                                    commit_event(&mut host_out,&handler,session,event,None).await?;
                                    // 双读失败后只在首次实际出队时再查一次，不轮询，也不重复队列操作。
                                    if let Some(edit)=queue_edits.get_mut(session)
                                        && std::mem::take(&mut edit.check_on_drain) {
                                        removals.push(check_pending(sdk.clone(),session.to_owned(),edit.revision,None));
                                    }
                                }
                            }
                            let selection = pending.values().find_map(|p| match p {
                                Pending::Selection{change,..} if !change.switching && change.session.as_deref()==Some(session) => Some(change.choice.clone()),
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
                        // 必须按 Runtime 帧顺序核销。SDK future 被唤醒前，后面的切换可能已出队。
                        if let Some((session,edit))=queue_edits.iter_mut().find(|(_,e)|e.query==Some(id)) {
                            edit.query=None;
                            let rpc:Value=serde_json::from_slice(&bytes)?;
                            if let Ok(ids)=pending_positions(&rpc["result"]) {
                                reconcile(&mut switches,session,edit.through,&ids);
                            }
                        }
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
                        if let Pending::Selection{change,..}=&request && change.switching
                            && let Some(session)=change.session.as_deref() {
                            handler.picker.switching(session,switching(&pending,session));
                        }
                        let mut rpc: Value = serde_json::from_slice(&bytes)?;
                        if let Some(index) = switches.iter().position(|q| q.request == Some(id)) {
                            if rpc["result"]["deferred"] == true {
                                let queued = &mut switches[index];
                                queued.request = None;
                                queued.item = rpc["result"]["queueId"].as_str().map(str::to_owned);
                            } else {
                                switches.remove(index);
                            }
                        }
                        if let Some(result) = rpc.get_mut("result") {
                            match request {
                                Pending::List {session,owner} => {
                                    if session && let Some(owner)=owner {
                                        native_models.insert(owner,catalog.native_ids(result));
                                    }
                                    catalog.list(session, result)?;
                                    bytes = serde_json::to_vec(&rpc)?;
                                }
                                Pending::Policy(session) => {
                                    if let Some(ids)=native_models.get(&session){
                                        catalog.selection_policy(result,ids);
                                        bytes=serde_json::to_vec(&rpc)?;
                                    }
                                }
                                Pending::Current(session) => {
                                    if let Some(choice) = handler.picker.current(&session) {
                                        project(&choice,result);
                                        bytes = serde_json::to_vec(&rpc)?;
                                    }
                                }
                                Pending::FusionTier{session,requested,auto} => {
                                    if let Some(choice)=handler.picker.current(&session)
                                        .and_then(|c|c.confirmed_tier(&requested,auto,result))
                                        && let Err(e)=handler.picker.commit(&session,Some(choice)) {
                                        handler.picker.detach(&session);
                                        bytes=selection_error(id,&e)?;
                                    }
                                }
                                Pending::QueueSnapshot{session,through} => {
                                    if queue_edits.get(&session).is_none_or(|edit|edit.revision<=through)
                                        && switches.iter().any(|q|q.uncertain && q.change.session.as_ref()==Some(&session)) {
                                        match pending_positions(result) {
                                            Ok(ids)=>reconcile(&mut switches,&session,through,&ids),
                                            Err(e)=>eprintln!("无法核对 Runtime 队列：{e}"),
                                        }
                                    }
                                }
                                Pending::QueueMutation{session,through,confirmation} => {
                                    if result[confirmation]==true {
                                        switch_order+=1;
                                        let revision=switch_order;
                                        queue_edits.insert(session.clone(),QueueEdit{revision,through,query:None,check_on_drain:false});
                                        for q in &mut switches {
                                            if q.change.session.as_ref()==Some(&session) && q.order<=through && q.item.is_some() {
                                                q.uncertain=true;
                                            }
                                        }
                                        removals.push(check_pending(sdk.clone(),session,revision,Some(bytes)));
                                        continue;
                                    }
                                }
                                Pending::Close{session,delete} if result["success"]!=false => {
                                    native_models.remove(&session);
                                    queue_edits.remove(&session);
                                    switches.retain(|q| q.change.session.as_ref()!=Some(&session));
                                    handler.fusion.clear(&session);
                                    handler.picker.detach(&session);
                                    if delete && let Err(e)=handler.picker.commit(&session,None) {
                                        bytes=serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,
                                            "error":{"code":-32603,"message":format!("Runtime 已删除会话，但本地偏好清理失败：{e}")}}))?;
                                    }
                                }
                                Pending::Close{..} => (),
                                Pending::RemoveQueued{session,item,through,confirmation} => {
                                    // 中断回执到达时，同一会话可能已经排入了下一次选择。
                                    if confirmation.is_none_or(|key|result[key]==true) {
                                        switches.retain(|q| q.change.session.as_ref()!=Some(&session)
                                            || q.order>through || (item.is_some() && q.item!=item));
                                    }
                                }
                                Pending::Selection {change,..} if result["deferred"]==true => {
                                    if !change.switching && change.session.is_some() {
                                        switch_order += 1;
                                        switches.push_back(QueuedChange{order:switch_order,request:None,item:result["queueId"].as_str().map(str::to_owned),change,uncertain:false});
                                    }
                                }
                                Pending::Selection {change,restore,switch_auto} if change.applied(result) => {
                                    let session = change.session.or_else(||result["sessionId"].as_str().map(str::to_owned))
                                        .context("Runtime 未返回模型选择所属会话")?;
                                    let mut choice = change.choice;
                                    if let Some(limits) = restore {
                                        let gate=handler.picker.begin_restore(&session,id,switching(&pending,&session));
                                        let restore = restore_budget(&sdk, catalog,&handler.picker,id,gate,session.clone(), limits);
                                        let picker = handler.picker.clone();
                                        restoring.push(async move {
                                            let result=tokio::time::timeout(Duration::from_secs(10),restore).await;
                                            let latest=picker.finish_restore(&session,id);
                                            let result=result.map(|r|r.and_then(|current|{
                                                if latest {picker.commit(&session,Choice::sync(choice,&current))} else {Ok(())}
                                            }));
                                            (id, bytes, result)
                                        });
                                        continue;
                                    }
                                    if result["modelState"]["modelId"].is_string() {
                                        let state=&result["modelState"];
                                        // pendingAutoTier 显式为 null 表示复位待激活，不等于已回到默认档。
                                        if switch_auto && state["modelId"]=="auto" && state["providerId"].is_null()
                                            && state.get("pendingAutoTier")==Some(&Value::Null)
                                            && matches!(state["autoTier"].as_str(),Some("hydrafusion"|"hydrafusion-max")) {
                                            choice=handler.picker.current(&session).filter(Choice::fusion);
                                        }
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
                                        bytes = selection_error(id,&e)?;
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
                if let (Some(method), Some(id)) = (method, id) {
                    if method=="session.queue.pendingItems" {
                        // 版本号仅在本地 SDK 与桥之间关联重读，不能送入 Runtime。
                        let mut rpc:Value=serde_json::from_slice(&bytes)?;
                        let revision=rpc["params"].as_object_mut().and_then(|p|p.remove("_queueRevision"))
                            .and_then(|v|v.as_u64()).context("内部队列查询缺少版本号")?;
                        if let Some(edit)=rpc["params"]["sessionId"].as_str().and_then(|s|queue_edits.get_mut(s))
                            && edit.revision==revision {
                            edit.query=Some(SDK_BASE+id);
                        }
                        rpc["id"]=(SDK_BASE+id).into();
                        bytes=serde_json::to_vec(&rpc)?;
                    } else {
                        bytes = replace_id(&bytes, SDK_BASE + id)?;
                    }
                }
                write(&mut child_out, &bytes).await?;
            }
        }
    }
}
