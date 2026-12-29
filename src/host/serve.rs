use super::*;
use crate::{permission::display, storage};
use ahp::ahp_types::{SUPPORTED_PROTOCOL_VERSIONS, negotiate_protocol_version};
use anyhow::bail;
use futures::{SinkExt, StreamExt};
use std::{io::IsTerminal, path::Path, time::Duration};
use subtle::ConstantTimeEq;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    time::timeout,
};
use tokio_tungstenite::{
    accept_hdr_async_with_config,
    tungstenite::{
        Message,
        handshake::server::{ErrorResponse, Request, Response},
        protocol::WebSocketConfig,
    },
};
use zeroize::Zeroizing;

fn connection_secret(root: &Path) -> Result<Zeroizing<String>> {
    let _lock = storage::lock(&root.join("host/key.lock"))?;
    let path = root.join("host/connection.bin");
    if path.try_exists()? {
        let bytes = storage::protect(&std::fs::read(&path)?, false)?;
        let key = std::str::from_utf8(&bytes)?;
        ensure!(
            key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
            "主机连接配置损坏"
        );
        return Ok(Zeroizing::new(key.to_owned()));
    }
    let key = Zeroizing::new(format!(
        "{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    ));
    storage::atomic(&path, &storage::protect(key.as_bytes(), true)?)?;
    Ok(key)
}

pub async fn serve(services: Arc<Services>, integration: Integration, port: u16) -> Result<()> {
    ensure!(
        std::io::stdout().is_terminal(),
        "请在交互终端启动 Agent Host，连接凭据不会写入日志"
    );
    eprintln!("HydraFusionCopilot · 正在启动本机 Agent Host，检查已登录的订阅…");
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .await
        .context("本机端口不可用，请检查是否已有宿主在运行")?;
    let secret = connection_secret(&services.root)?;
    let (plan, github) = tokio::join!(
        services.catalog(Source::ChatGpt),
        services.catalog(Source::Copilot)
    );
    for (name, c) in [("ChatGPT", plan), ("GitHub Copilot", github)] {
        match c {
            Ok(c) => eprintln!("  {name} · {} 个模型", c.models.len()),
            Err(e) => eprintln!("  {name} · {} · 可在模型菜单连接", display(&e.to_string())),
        }
    }
    let host = Host::new(services.clone(), integration)?;
    eprintln!("\n仅限本机 · {}", services.cwd.display());
    eprintln!(
        "首次连接请在 VS Code 的 Agents 窗口中选择 Add WebSocket Host，粘贴下方地址。\n地址含本机连接凭据，请勿共享。切换订阅时会带上可见问答。"
    );
    println!(
        "ws://127.0.0.1:{}?tkn={}",
        listener.local_addr()?.port(),
        secret.as_str()
    );
    eprintln!("\n已就绪 · 保持窗口打开 · Ctrl+C 停止");
    let result = tokio::select! {
        r=listen(host.clone(),listener,secret)=>r,
        _=tokio::signal::ctrl_c()=>Ok(())
    };
    host.stop();
    services.shutdown().await;
    result
}

fn authorized(req: &Request, key: &str, port: u16) -> bool {
    if req.uri().path() != "/" {
        return false;
    }
    let Some(host) = req.headers().get("host").and_then(|h| h.to_str().ok()) else {
        return false;
    };
    if host != format!("127.0.0.1:{port}") && host != format!("localhost:{port}") {
        return false;
    }
    if let Some(origin) = req.headers().get("origin")
        && !matches!(
            origin.to_str(),
            Ok("vscode-file://vscode-app" | "vscode-app://vscode-app")
        )
    {
        return false;
    }
    let mut args = url::form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes())
        .filter(|(k, _)| k == "tkn");
    let Some((_, t)) = args.next() else {
        return false;
    };
    args.next().is_none() && bool::from(t.as_bytes().ct_eq(key.as_bytes()))
}
pub async fn listen(
    host: Arc<Host>,
    listener: TcpListener,
    secret: Zeroizing<String>,
) -> Result<()> {
    ensure!(
        listener.local_addr()?.ip().is_loopback() && secret.len() >= 32,
        "只接受受保护的本机连接"
    );
    let gate = Arc::new(Semaphore::new(12));
    let secret = Arc::new(secret);
    loop {
        tokio::select! {
            _=host.stop.cancelled()=>return Ok(()),
            socket=listener.accept()=>{
                let (socket,addr)=socket?;
                if !addr.ip().is_loopback(){continue}
                let Ok(permit)=gate.clone().try_acquire_owned()else{continue};
                let host=host.clone();
                let secret=secret.clone();
                tokio::spawn(async move{
                    let _permit=permit;
                    // Do not print HTTP headers, query strings or prompt text.
                    let _=peer(host,socket,&secret).await;
                });
            }
        }
    }
}

fn socket_config() -> WebSocketConfig {
    // 图片按 Base64 的实际长度计，另为消息正文和 AHP 信封预留 1 MiB。
    const LIMIT: usize = MAX_IMAGES * MAX_ENCODED_IMAGE + 1024 * 1024;
    WebSocketConfig::default()
        .max_message_size(Some(LIMIT))
        .max_frame_size(Some(LIMIT))
}

#[test]
fn four_full_size_base64_images_fit_in_one_host_frame() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let data = STANDARD.encode(vec![0; 10 * 1024 * 1024]);
    let item = json!({"type":"embeddedResource","contentType":"image/png","data":data});
    let message =
        json!({"type":"chat/turnStarted","message":{"text":"describe","attachments":vec![item;4]}});
    let size = serde_json::to_vec(&message).unwrap().len();
    let config = socket_config();
    assert!(size <= config.max_message_size.unwrap() && size <= config.max_frame_size.unwrap());
}

async fn peer(host: Arc<Host>, socket: TcpStream, key: &str) -> Result<()> {
    let port = socket.local_addr()?.port();
    socket.set_nodelay(true)?;
    let ws = accept_hdr_async_with_config(
        socket,
        |req: &Request, res: Response| {
            if authorized(req, key, port) {
                return Ok(res);
            }
            let mut error = ErrorResponse::new(Some("Forbidden".into()));
            *error.status_mut() = http::StatusCode::FORBIDDEN;
            Err(error)
        },
        Some(socket_config()),
    );
    let mut socket = timeout(Duration::from_secs(6), ws).await??;
    let mut rx = host.channel.subscribe();
    let mut client = Peer::default();
    let deliver = async |socket: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
                         peer: &Peer,
                         msg: Arc<Value>|
           -> Result<()> {
        if peer.wants(&msg) {
            timeout(
                Duration::from_secs(12),
                socket.send(Message::text(msg.to_string())),
            )
            .await??;
        }
        Ok(())
    };
    loop {
        tokio::select! {
            _=host.stop.cancelled()=>break,
            outgoing=rx.recv()=>{
                let msg=outgoing.context("请重新连接以同步会话")?;
                deliver(&mut socket,&client,msg).await?;
            }
            incoming=socket.next()=>{
                let Some(message)=incoming else{break};
                let msg=match message?{
                    Message::Text(s)=>s,
                    Message::Ping(v)=>{socket.send(Message::Pong(v)).await?;continue}
                    Message::Close(_)=>break,
                    _=>continue,
                };
                let request:Value=serde_json::from_str(&msg)?;
                if request["method"]=="subscribe" {
                    // 快照不含操作回执。先按原序送完已排队的事件，再推进订阅游标。
                    for _ in 0..rx.len() {
                        let msg=rx.try_recv().context("请重新连接以同步会话")?;
                        deliver(&mut socket,&client,msg).await?;
                    }
                }
                if let Some(reply)=client.handle(&host,request){
                    timeout(Duration::from_secs(12),socket.send(Message::Text(reply.to_string().into()))).await??;
                    if reply["error"]["code"] == -32005 {
                        timeout(Duration::from_secs(12),socket.close(None)).await??;
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

struct Presence {
    id: String,
    host: std::sync::Weak<Host>,
    sessions: HashSet<String>,
}

impl Presence {
    fn new(host: &Arc<Host>, id: &str, channels: &HashMap<String, u64>) -> Self {
        let mut store = host.store.lock();
        *store.connections.entry(id.to_owned()).or_default() += 1;
        let mut presence = Self {
            id: id.to_owned(),
            host: Arc::downgrade(host),
            sessions: HashSet::new(),
        };
        for channel in channels.keys() {
            presence.subscribe(&mut store, channel);
        }
        presence
    }
    fn subscribe(&mut self, store: &mut Store, channel: &str) {
        if let Ok(id) = id_for(channel, "session")
            && let Some(room) = store.rooms.get_mut(id)
            && self.sessions.insert(id.to_owned())
        {
            *room.subscribers.entry(self.id.clone()).or_default() += 1;
        }
    }
    fn unsubscribe(&self, store: &mut Store, id: &str) {
        if let Some(room) = store.rooms.get_mut(id)
            && let Some(count) = room.subscribers.get_mut(&self.id)
        {
            *count -= 1;
            if *count == 0 {
                room.subscribers.remove(&self.id);
            }
        }
    }
}
impl Drop for Presence {
    fn drop(&mut self) {
        if let Some(host) = self.host.upgrade() {
            let mut store = host.store.lock();
            for id in &self.sessions {
                self.unsubscribe(&mut store, id);
            }
            // 重叠连接按房间分别计数；最后一条连接还要清理未显式订阅的成员。
            if let Some(count) = store.connections.get_mut(&self.id) {
                *count -= 1;
                let last = *count == 0;
                if last {
                    store.connections.remove(&self.id);
                }
                host.leave_sessions(&mut store, &self.id, |id| {
                    last || self.sessions.contains(id)
                });
            }
        }
    }
}

#[derive(Default)]
struct Peer {
    client: Option<Presence>,
    channels: HashMap<String, u64>,
    unsupported_policy: bool,
}

#[derive(Debug, thiserror::Error)]
#[error("需要 AHP 1.x 客户端")]
struct UnsupportedVersion;

fn host_version(version: &str) -> bool {
    // 锁定库还支持 0.9.x，本宿主只实现了 1.x 的会话和聊天协议。
    version.starts_with("1.")
}

fn negotiate(versions: &Value) -> Result<String> {
    let offered: Vec<String> =
        serde_json::from_value(versions.clone()).context("缺少或无效的 AHP 协议版本")?;
    negotiate_protocol_version(&offered)
        .map_err(|_| anyhow::anyhow!("AHP 协议版本格式错误"))?
        .filter(|version| host_version(version))
        .map(str::to_owned)
        .context(UnsupportedVersion)
}

#[tokio::test]
async fn handshake_negotiates_host_versions_before_subscribing() -> Result<()> {
    use ahp::ahp_types::{commands::InitializeResult, state::RootState};
    let dir = tempfile::tempdir()?;
    let host = Host::new(
        Arc::new(Services::new(dir.path(), dir.path(), None, None)),
        Default::default(),
    )?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let token = Uuid::new_v4().simple().to_string();
    let url = format!("ws://{}/?tkn={token}", listener.local_addr()?);
    let server = tokio::spawn(listen(host.clone(), listener, token.into()));
    for (versions, expected) in [
        (json!(["1.2.0"]), json!("1.2.0")),
        (json!(["1.0.0", "1.1.1", "0.9.0"]), json!("1.1.1")),
        (json!(["1.0.0", "1.02.0"]), json!(-32602)),
        (json!(["2.0.0"]), json!(-32005)),
        (json!(["0.9.0"]), json!(-32005)),
    ] {
        let (mut socket, _) = tokio_tungstenite::connect_async(&url).await?;
        let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "channel":ROOT,"clientId":"local","protocolVersions":versions,"initialSubscriptions":[ROOT]}});
        socket.send(Message::text(init.to_string())).await?;
        let frame = timeout(Duration::from_secs(2), socket.next())
            .await?
            .context("缺少握手回执")??;
        let reply: Value = serde_json::from_str(frame.to_text()?)?;
        if expected.is_string() {
            assert_eq!(reply["result"]["protocolVersion"], expected, "{reply}");
            assert_eq!(
                reply["result"]["environment"]["pathStyle"],
                if cfg!(windows) { "windows" } else { "posix" }
            );
            let _: InitializeResult = serde_json::from_value(reply["result"].clone())?;
            let _: RootState =
                serde_json::from_value(reply["result"]["snapshots"][0]["state"].clone())?;
        } else {
            assert_eq!(reply["error"]["code"], expected, "{reply}");
            if expected == -32005 {
                assert_eq!(
                    reply["error"]["data"]["supportedVersions"],
                    json!(["1.0.0"])
                );
                assert!(matches!(
                    timeout(Duration::from_secs(2), socket.next()).await?,
                    Some(Ok(Message::Close(_)))
                ));
            }
        }
    }
    host.stop();
    server.await??;
    Ok(())
}

#[tokio::test]
async fn rejected_archive_precedes_resubscribe_snapshot_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let host = Host::new(
        Arc::new(Services::new(dir.path(), dir.path(), None, None)),
        Default::default(),
    )?;
    let session = uri("session", &Uuid::new_v4().to_string());
    host.create(&json!({"provider":PROVIDER,"channel":session}), "test")?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let token = Uuid::new_v4().simple().to_string();
    let url = format!("ws://{}/?tkn={token}", listener.local_addr()?);
    let server = tokio::spawn(listen(host.clone(), listener, token.into()));
    let (mut ws, _) = tokio_tungstenite::connect_async(url).await?;
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientId":"test","protocolVersions":["1.1.0"],"initialSubscriptions":[session]}});
    ws.send(Message::text(init.to_string())).await?;
    let next = async |ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<TcpStream>,
    >|
           -> Result<Value> {
        let msg = timeout(Duration::from_secs(3), ws.next())
            .await?
            .context("缺少确认")??;
        Ok(serde_json::from_str(msg.to_text()?)?)
    };
    assert_eq!(next(&mut ws).await?["id"], 1);
    let mut cursor = 0;
    for n in 1..=16 {
        let dispatch = |seq: i32, action: Value| {
            Message::text(json!({"jsonrpc":"2.0","method":"dispatchAction","params":{"channel":session,"clientSeq":seq,"action":action}}).to_string())
        };
        ws.feed(dispatch(
            n * 2,
            json!({"type":"session/isArchivedChanged","isArchived":true}),
        ))
        .await?;
        ws.feed(Message::text(
            json!({"jsonrpc":"2.0","method":"subscribe","id":n+1,"params":{"channel":session}})
                .to_string(),
        ))
        .await?;
        ws.send(dispatch(
            n * 2 + 1,
            json!({"type":"session/isReadChanged","isRead":true}),
        ))
        .await?;
        let reject = next(&mut ws).await?;
        assert_eq!(
            reject["params"]["origin"],
            json!({"clientId":"test","clientSeq":n*2}),
            "{reject}"
        );
        assert!(reject["params"]["rejectionReason"].is_string());
        let seq = reject["params"]["serverSeq"].as_u64().unwrap();
        let snapshot = next(&mut ws).await?;
        assert_eq!(snapshot["id"], n + 1);
        let from = snapshot["result"]["snapshot"]["fromSeq"].as_u64().unwrap();
        assert!(cursor < seq && seq <= from);
        let ack = next(&mut ws).await?;
        assert_eq!(ack["params"]["origin"]["clientSeq"], n * 2 + 1);
        cursor = ack["params"]["serverSeq"].as_u64().unwrap();
        assert!(cursor > from);
    }
    host.stop();
    server.await??;
    Ok(())
}

#[test]
fn malformed_reconnect_does_not_evict_another_connections_member() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let host = Host::new(
        Arc::new(Services::new(dir.path(), dir.path(), None, None)),
        Default::default(),
    )?;
    let channel = uri("session", &Uuid::new_v4().to_string());
    let member = json!({"clientId":"same","tools":[]});
    let mut a = Peer::default();
    a.call(
        &host,
        "initialize",
        &json!({"clientId":"same","protocolVersions":["1.0.0"]}),
    )?;
    a.call(
        &host,
        "createSession",
        &json!({"provider":PROVIDER,"channel":channel,"activeClient":member}),
    )?;
    let mut b = Peer::default();
    let mut errors = vec![];
    for params in [
        json!({"clientId":"same"}),
        json!({"clientId":"same","subscriptions":{}}),
        json!({"clientId":"same","subscriptions":[ROOT,1]}),
    ] {
        let rejected = b.call(&host, "reconnect", &params).is_err();
        let members = host.snapshot(&channel)?["state"]["activeClients"].clone();
        if !rejected || b.client.is_some() || !b.channels.is_empty() || members != json!([member]) {
            errors.push((params, members));
        }
    }
    assert!(errors.is_empty(), "{errors:?}");
    let result = b.call(
        &host,
        "reconnect",
        &json!({"clientId":"same","subscriptions":[]}),
    )?;
    assert_eq!(result["snapshots"], json!([]));
    assert_eq!(
        host.snapshot(&channel)?["state"]["activeClients"],
        json!([])
    );
    Ok(())
}

#[test]
fn concurrent_create_and_member_update_leave_one_entry() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let host = Host::new(
        Arc::new(Services::new(dir.path(), dir.path(), None, None)),
        Default::default(),
    )?;
    let mut a = Peer::default();
    let mut b = Peer::default();
    let mut observer = Peer::default();
    let init = json!({"clientId":"same","protocolVersions":["1.1.0"]});
    a.call(&host, "initialize", &init)?;
    b.call(&host, "initialize", &init)?;
    observer.call(
        &host,
        "initialize",
        &json!({"clientId":"observer","protocolVersions":["1.1.0"]}),
    )?;
    let channel = uri("session", &Uuid::new_v4().to_string());
    let member = |name: &str| json!({"clientId":"same","displayName":name,"tools":[]});
    // 通知订阅者时允许另一个连接先排队取锁，不直接访问或替换宿主锁。
    struct Listener(std::sync::mpsc::SyncSender<()>);
    impl std::task::Wake for Listener {
        fn wake(self: Arc<Self>) {
            self.0.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    let (tx, ready) = std::sync::mpsc::sync_channel(0);
    let mut rx = host.channel.subscribe();
    let mut pending = std::pin::pin!(rx.recv());
    let waker = std::task::Waker::from(Arc::new(Listener(tx)));
    assert!(
        pending
            .as_mut()
            .poll(&mut std::task::Context::from_waker(&waker))
            .is_pending()
    );
    std::thread::scope(|scope| -> Result<()> {
        let update = json!({"channel":channel,"clientSeq":1,"action":{"type":"session/activeClientSet","activeClient":member("updated")}});
        let other = &mut b;
        let service = host.clone();
        let worker = scope.spawn(move || -> Result<()> {
            ready.recv_timeout(Duration::from_secs(2))?;
            other.call(&service, "dispatchAction", &update)?;
            Ok(())
        });
        a.call(
            &host,
            "createSession",
            &json!({"provider":PROVIDER,"channel":channel,"activeClient":member("initial")}),
        )?;
        worker.join().unwrap()
    })?;
    assert_eq!(
        futures::executor::block_on(pending)?["method"],
        "root/sessionAdded"
    );
    for peer in [&mut a, &mut b, &mut observer] {
        let result = peer.call(&host, "subscribe", &json!({"channel":channel}))?;
        assert_eq!(
            result["snapshot"]["state"]["activeClients"],
            json!([member("updated")])
        );
    }
    drop((a, b));
    assert_eq!(
        host.snapshot(&channel)?["state"]["activeClients"],
        json!([])
    );
    Ok(())
}

#[tokio::test]
async fn reconnect_never_silently_drops_the_last_chat() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let host = Host::new(
        Arc::new(Services::new(dir.path(), dir.path(), None, None)),
        Default::default(),
    )?;
    let mut channels = vec![ROOT.to_owned()];
    for _ in 0..128 {
        let id = Uuid::new_v4().to_string();
        let session = uri("session", &id);
        host.create(&json!({"provider":PROVIDER,"channel":session}), "owner")?;
        channels.extend([session, uri("chat", &id)]);
    }
    let mut peer = Peer::default();
    let reconnect = |channels: &[String]| json!({"clientId":"client","subscriptions":channels});
    let result = peer.call(&host, "reconnect", &reconnect(&channels));
    let mut rx = host.channel.subscribe();
    let chat = channels.last().unwrap();
    host.dispatch(
        "owner",
        json!({"channel":chat,"clientSeq":1,"action":{"type":"chat/isReadChanged","isRead":true}}),
        false,
    )?;
    let action = rx.try_recv()?;
    assert_eq!(action["params"]["channel"], *chat);
    assert!(result.unwrap_err().to_string().contains("256"));
    assert!(!peer.wants(&action));
    assert!(peer.client.is_none() && peer.channels.is_empty());
    channels.remove(1);
    channels.splice(1..1, [ROOT.to_owned(), "invalid".to_owned()]);
    let result = peer.call(&host, "reconnect", &reconnect(&channels))?;
    assert_eq!(result["snapshots"].as_array().unwrap().len(), 256);
    let last = channels.last().unwrap();
    assert_eq!(result["snapshots"][255]["resource"], *last);
    host.dispatch(
        "owner",
        json!({"channel":last,"clientSeq":2,"action":{"type":"chat/isReadChanged","isRead":false}}),
        false,
    )?;
    assert!(
        std::iter::from_fn(|| rx.try_recv().ok())
            .any(|e| e["params"]["channel"] == *last && peer.wants(&e))
    );
    Ok(())
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn resubscribe_does_not_replay_an_own_turn_over_the_pending_question() -> Result<()> {
    use copilot_sdk::{SessionId, handler::UserInputHandler};
    let dir = tempfile::tempdir()?;
    let host = Host::new(
        Arc::new(Services::new(dir.path(), dir.path(), None, None)),
        Default::default(),
    )?;
    let id = Uuid::new_v4().to_string();
    let chat = uri("chat", &id);
    let mut peer = Peer::default();
    peer.call(
        &host,
        "initialize",
        &json!({"clientId":"client","protocolVersions":["1.1.0"]}),
    )?;
    peer.call(
        &host,
        "createSession",
        &json!({"provider":PROVIDER,"channel":uri("session",&id)}),
    )?;
    let subscribe = json!({"channel":chat});
    peer.call(&host, "subscribe", &subscribe)?;
    let mut rx = host.channel.subscribe();
    peer.call(&host,"dispatchAction",&json!({"channel":chat,"clientSeq":1,"action":{"type":"chat/turnStarted","turnId":"t","message":{"text":"/reconnect","origin":{"kind":"user"}}}}))?;
    let dialog = super::io::Dialog {
        host: Arc::downgrade(&host),
        room: id.clone(),
    };
    let mut input = dialog.handle(
        SessionId::new("local"),
        None,
        "choice".into(),
        None,
        Some(true),
    );
    assert!(futures::poll!(&mut input).is_pending());
    let snapshot = peer.call(&host, "subscribe", &subscribe)?["snapshot"].clone();
    let mut live: ChatState = serde_json::from_value(snapshot["state"].clone())?;
    assert_eq!(live.active_turn.as_ref().unwrap().response_parts.len(), 1);
    while let Ok(event) = rx.try_recv() {
        if event["params"]["channel"] == chat && peer.wants(&event) {
            let action = serde_json::from_value(event["params"]["action"].clone())?;
            ahp::reducers::apply_action_to_chat(&mut live, &action);
        }
    }
    assert_eq!(live.active_turn.unwrap().response_parts.len(), 1);
    let read =
        json!({"channel":chat,"clientSeq":2,"action":{"type":"chat/isReadChanged","isRead":true}});
    peer.call(&host, "dispatchAction", &read)?;
    assert!(peer.wants(rx.try_recv()?.as_ref()));
    while rx.try_recv().is_ok() {}
    let invalid = json!({"channel":chat,"clientSeq":3,"action":{"type":"chat/invalid"}});
    assert!(peer.call(&host, "dispatchAction", &invalid).is_err());
    assert!(peer.wants(rx.try_recv()?.as_ref()));
    peer.call(&host, "unsubscribe", &subscribe)?;
    peer.call(&host, "dispatchAction", &read)?;
    assert!(peer.wants(rx.try_recv()?.as_ref()));
    Ok(())
}

#[cfg(all(test, windows))]
#[test]
fn overlapping_connections_leave_only_their_last_session_subscription() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let host = Host::new(
        Arc::new(Services::new(dir.path(), dir.path(), None, None)),
        Default::default(),
    )?;
    let mut a = Peer::default();
    let mut b = Peer::default();
    let mut c = Peer::default();
    let init = json!({"clientId":"same","protocolVersions":["1.1.0"]});
    a.call(&host, "initialize", &init)?;
    c.call(
        &host,
        "initialize",
        &json!({"clientId":"c","protocolVersions":["1.1.0"]}),
    )?;
    let first = uri("session", &Uuid::new_v4().to_string());
    let second = uri("session", &Uuid::new_v4().to_string());
    for channel in [&first, &second] {
        a.call(&host,"createSession",&json!({"channel":channel,"provider":PROVIDER,"activeClient":{"clientId":"same","tools":[]}}))?;
        a.call(&host, "subscribe", &json!({"channel":channel}))?;
    }
    b.call(
        &host,
        "reconnect",
        &json!({"clientId":"same","subscriptions":[first]}),
    )?;
    b.call(&host, "subscribe", &json!({"channel":first}))?;
    let mut members = |channel: &str| -> Result<Value> {
        Ok(c.call(&host,"subscribe",&json!({"channel":channel}))?["snapshot"]["state"]["activeClients"].clone())
    };
    let joined = json!([{"clientId":"same","tools":[]}]);
    assert_eq!(members(&second)?, joined);
    a.call(&host, "unsubscribe", &json!({"channel":first}))?;
    assert_eq!(members(&first)?, joined);
    b.call(&host, "unsubscribe", &json!({"channel":first}))?;
    assert_eq!(members(&first)?, json!([]));
    assert_eq!(members(&second)?, joined);
    drop(a);
    assert_eq!(members(&second)?, json!([]));
    Ok(())
}

#[cfg(all(test, windows))]
#[test]
fn active_client_snapshots_follow_create_upsert_leave_and_disconnect() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let host = Host::new(
        Arc::new(Services::new(dir.path(), dir.path(), None, None)),
        Default::default(),
    )?;
    let connect = |id: &str| -> Result<Peer> {
        let mut peer = Peer::default();
        peer.call(
            &host,
            "initialize",
            &json!({"clientId":id,"protocolVersions":["1.1.0"]}),
        )?;
        Ok(peer)
    };
    let mut a = connect("a")?;
    let mut b = connect("b")?;
    let channel = uri("session", &Uuid::new_v4().to_string());
    let member = |id: &str, label: &str| json!({"clientId":id,"displayName":label,"tools":[]});
    let create = json!({"provider":PROVIDER,"channel":channel,"activeClient":member("a","A")});
    a.call(&host, "createSession", &create)?;
    let mut live: ahp::ahp_types::state::SessionState =
        serde_json::from_value(host.snapshot(&channel)?["state"].clone())?;
    let mut updates = host.channel.subscribe();
    let dispatch = |peer: &mut Peer, seq, action: Value| {
        peer.call(
            &host,
            "dispatchAction",
            &json!({"channel":channel,"clientSeq":seq,"action":action}),
        )
    };
    let set =
        |name: &str| json!({"type":"session/activeClientSet","activeClient":member("b",name)});
    dispatch(&mut b, 1, set("B"))?;
    dispatch(&mut b, 2, set("B2"))?;
    let mut c = Peer::default();
    let snapshot = c.call(
        &host,
        "reconnect",
        &json!({"clientId":"c","subscriptions":[channel]}),
    )?;
    assert_eq!(
        snapshot["snapshots"][0]["state"]["activeClients"],
        json!([member("a", "A"), member("b", "B2")])
    );
    super::state::replay_session(&mut updates, &channel, &mut live)?;
    assert_eq!(
        json!(live.active_clients),
        snapshot["snapshots"][0]["state"]["activeClients"]
    );
    assert!(dispatch(&mut a, 3, set("not B")).is_err());
    assert!(
        dispatch(
            &mut a,
            4,
            json!({"type":"session/activeClientRemoved","clientId":"b"})
        )
        .is_err()
    );
    let members =
        || -> Result<Value> { Ok(host.snapshot(&channel)?["state"]["activeClients"].clone()) };
    dispatch(
        &mut b,
        5,
        json!({"type":"session/activeClientRemoved","clientId":"b"}),
    )?;
    assert_eq!(members()?, json!([member("a", "A")]));
    dispatch(&mut b, 6, set("B3"))?;
    let mut reconnected = Peer::default();
    reconnected.call(
        &host,
        "reconnect",
        &json!({"clientId":"b","subscriptions":[channel]}),
    )?;
    drop(b);
    assert_eq!(members()?, json!([member("a", "A"), member("b", "B3")]));
    let mut events = host.channel.subscribe();
    drop(reconnected);
    assert_eq!(members()?, json!([member("a", "A")]));
    let left = events.try_recv()?;
    assert_eq!(
        left["params"]["action"],
        json!({"type":"session/activeClientRemoved","clientId":"b"})
    );
    a.call(&host, "unsubscribe", &json!({"channel":channel}))?;
    assert_eq!(members()?, json!([]));
    let invalid = json!({"provider":PROVIDER,"channel":uri("session",&Uuid::new_v4().to_string()),"activeClient":member("x","X")});
    assert!(a.call(&host, "createSession", &invalid).is_err());
    assert_eq!(host.list()["items"].as_array().unwrap().len(), 1);
    Ok(())
}

#[cfg(all(test, windows))]
#[test]
fn root_subscription_keeps_catalog_published_during_snapshot() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let services = Arc::new(Services::new(dir.path(), dir.path(), None, None));
    let host = Host::new(services.clone(), Default::default())?;
    let mut events = host.channel.subscribe();
    let catalog = crate::engine::Catalog {
        account: "test".into(),
        models: crate::support::models()?,
    };
    let router = Arc::new(crate::router::Router::new(
        "test",
        Some(Arc::new(crate::support::Fake::default())),
        1,
    ));
    let snapshot = host.root_snapshot(|| {
        let old = host.agents();
        assert!(services.plan_slot().set((catalog, router)).is_ok());
        host.publish_agents();
        old
    });
    let peer = Peer {
        client: Some(Presence::new(&host, "test", &HashMap::new())),
        channels: HashMap::from([(ROOT.into(), snapshot["fromSeq"].as_u64().unwrap())]),
        ..Default::default()
    };
    let event = events.try_recv()?;
    assert_eq!(event["params"]["action"]["agents"], host.agents());
    assert!(
        snapshot["state"]["agents"] == host.agents() || peer.wants(&event),
        "目录更新被快照序号 {} 过滤",
        snapshot["fromSeq"]
    );
    Ok(())
}

impl Peer {
    fn wants(&self, msg: &Value) -> bool {
        let p = &msg["params"];
        let Some(channel) = p["channel"].as_str() else {
            return false;
        };
        let Some(client) = &self.client else {
            return false;
        };
        match self.channels.get(channel) {
            Some(from) => p["serverSeq"].as_u64().is_none_or(|seq| seq > *from),
            None => p["origin"]["clientId"] == client.id,
        }
    }
    fn handle(&mut self, h: &Arc<Host>, request: Value) -> Option<Value> {
        let method = request["method"].as_str()?;
        let params = &request["params"];
        let result = self.call(h, method, params);
        let missing = matches!(method, "resourceResolve" | "resourceList")
            && result
                .as_ref()
                .err()
                .and_then(|e| e.downcast_ref::<std::io::Error>())
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        if std::env::var_os("C3_DIAGNOSTICS").is_some() {
            let label = match method {
                "initialize"
                | "reconnect"
                | "listSessions"
                | "createSession"
                | "resolveSessionConfig"
                | "subscribe"
                | "unsubscribe"
                | "dispatchAction"
                | "resourceResolve"
                | "resourceList"
                | "fetchTurns"
                | "shutdown"
                | "ping"
                | "setClientManagedSettingsPermissions" => method,
                _ => "other",
            };
            let label = if method == "dispatchAction" {
                match params["action"]["type"].as_str() {
                    Some(t)
                        if t.len() <= 60
                            && t.bytes().all(|b| b.is_ascii_alphabetic() || b == b'/') =>
                    {
                        t
                    }
                    _ => label,
                }
            } else {
                label
            };
            eprintln!(
                "AHP · {label} · {}",
                if result.is_ok() {
                    "ok"
                } else if missing {
                    "not-found"
                } else {
                    "rejected"
                }
            );
        }
        let id = request.get("id")?;
        Some(match result {
            Ok(value) => json!({"jsonrpc":"2.0","id":id,"result":value}),
            Err(_) if missing => {
                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32008,"message":"资源不存在"}})
            }
            Err(e) if e.is::<UnsupportedVersion>() => {
                let versions: Vec<_> = SUPPORTED_PROTOCOL_VERSIONS
                    .iter()
                    .filter(|v| host_version(v))
                    .collect();
                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32005,"message":e.to_string(),
                    "data":{"supportedVersions":versions}}})
            }
            Err(e) => {
                json!({"jsonrpc":"2.0","id":id,"error":{"code":if e.to_string()=="unsupported method"{-32601}else{-32602},"message":display(&e.to_string())}})
            }
        })
    }
    fn subscribe(&mut self, h: &Host, channel: &str) -> Result<Value> {
        let snapshot = h.snapshot(channel)?;
        if let Some(client) = &mut self.client {
            client.subscribe(&mut h.store.lock(), channel);
        }
        self.channels.insert(
            channel.to_owned(),
            snapshot["fromSeq"].as_u64().unwrap_or(0),
        );
        Ok(snapshot)
    }
    fn call(&mut self, h: &Arc<Host>, method: &str, p: &Value) -> Result<Value> {
        let channel = p["channel"].as_str().unwrap_or(ROOT);
        if method == "ping" {
            return Ok(json!({}));
        }
        if matches!(method, "initialize" | "reconnect") {
            ensure!(self.client.is_none(), "连接已经初始化");
            let name = p["clientId"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 250)
                .context("缺少客户端标识")?;
            let mut snapshots = vec![];
            let resume = method == "reconnect";
            let version = if resume {
                None
            } else {
                Some(negotiate(&p["protocolVersions"])?)
            };
            let channels = &p[if resume {
                "subscriptions"
            } else {
                "initialSubscriptions"
            }];
            if resume {
                ensure!(
                    channels
                        .as_array()
                        .is_some_and(|items| items.iter().all(Value::is_string)),
                    "重连需要 subscriptions 频道地址数组"
                );
            }
            let mut subscriptions = HashMap::new();
            for ch in channels
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if !subscriptions.contains_key(ch)
                    && let Ok(s) = h.snapshot(ch)
                {
                    ensure!(
                        snapshots.len() < 256,
                        "单次 AHP 握手最多恢复 256 个频道，请减少订阅后重连"
                    );
                    subscriptions.insert(
                        ch.to_owned(),
                        s["fromSeq"].as_u64().context("订阅快照缺少序号")?,
                    );
                    snapshots.push(s);
                }
            }
            self.channels = subscriptions;
            self.client = Some(Presence::new(h, name, &self.channels));
            let Some(version) = version else {
                h.leave_sessions(&mut h.store.lock(), name, |id| {
                    !self.channels.contains_key(&uri("session", id))
                });
                return Ok(json!({"type":"snapshot","snapshots":snapshots}));
            };
            let seq = h.store.lock().seq;
            if std::env::var_os("C3_DIAGNOSTICS").is_some() {
                eprintln!("AHP · 已初始化 {version} · {} 个订阅", snapshots.len());
            }
            return Ok(
                json!({"protocolVersion":version,"serverSeq":seq,"defaultDirectory":h.dir,
                "serverInfo":{"name":"HydraFusionCopilot","version":env!("CARGO_PKG_VERSION")},
                "environment":{"pathStyle":if cfg!(windows) {"windows"} else {"posix"}},"snapshots":snapshots}),
            );
        }
        let presence = self.client.as_mut().context("请先初始化 AHP 连接")?;
        let client = presence.id.as_str();
        match method {
            "listSessions" => Ok(h.list()),
            "createSession" => {
                ensure!(!self.unsupported_policy, "当前客户端的托管策略与宿主不兼容");
                h.create(p, client)?;
                Ok(json!({}))
            }
            "resolveSessionConfig" => {
                let restricted = self.unsupported_policy || h.store.lock().restricted;
                let approval = approvals::Approval::requested(&p["config"]).unwrap_or_default();
                Ok(approval.config(restricted, &approvals::locations(&p["config"])?))
            }
            "sessionConfigCompletions" | "completions" => Ok(json!({"items":[]})),
            "subscribe" => Ok(json!({"snapshot":self.subscribe(h,channel)?})),
            "unsubscribe" => {
                self.channels.remove(channel);
                if let Ok(id) = id_for(channel, "session") {
                    let mut store = h.store.lock();
                    if presence.sessions.remove(id) {
                        presence.unsubscribe(&mut store, id);
                    }
                    h.leave_sessions(&mut store, client, |room| room == id);
                }
                Ok(json!({}))
            }
            "setClientManagedSettingsPermissions" => {
                // VS Code sends {} to a remote host. Never treat an unsupported
                // managed policy as an implicit grant, even on an existing turn.
                self.unsupported_policy =
                    !p["permissions"].as_object().is_some_and(|m| m.is_empty());
                if self.unsupported_policy {
                    h.reset_approvals(false);
                }
                ensure!(
                    !self.unsupported_policy,
                    "此客户端要求宿主不支持的托管权限，已停用发送和授权"
                );
                Ok(json!({}))
            }
            "dispatchAction" => {
                h.dispatch(client, p.clone(), self.unsupported_policy)?;
                Ok(json!({}))
            }
            "resourceResolve" | "resourceList" => directory(&h.services.cwd, method, p),
            "fetchTurns" => Ok(json!({"turns":[]})),
            "shutdown" => {
                self.channels.clear();
                self.client = None;
                Ok(json!({}))
            }
            _ => bail!("unsupported method"),
        }
    }
}
fn directory(base: &Path, method: &str, p: &Value) -> Result<Value> {
    let url = p["uri"].as_str().context("缺少目录 URL")?;
    let path = local_file_uri(url)?;
    let base = base.canonicalize()?;
    let path = path.canonicalize()?;
    ensure!(path.starts_with(&base), "只开放当前工作目录");
    if method == "resourceResolve" {
        let item = path.metadata()?;
        return Ok(
            json!({"uri":url,"type":if item.is_dir(){"directory"}else{"file"},"size":item.len()}),
        );
    }
    let mut entries = vec![];
    for entry in std::fs::read_dir(path)?.flatten().take(4096) {
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            continue;
        }
        entries.push(json!({"name":entry.file_name().to_string_lossy(),"type":if kind.is_dir(){"directory"}else{"file"}}));
    }
    Ok(json!({"entries":entries}))
}
