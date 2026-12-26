use super::*;
use crate::{permission::display, storage};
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

async fn peer(host: Arc<Host>, socket: TcpStream, key: &str) -> Result<()> {
    let port = socket.local_addr()?.port();
    socket.set_nodelay(true)?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(24 * 1024 * 1024))
        .max_frame_size(Some(24 * 1024 * 1024));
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
        Some(config),
    );
    let mut socket = timeout(Duration::from_secs(6), ws).await??;
    let mut rx = host.channel.subscribe();
    let mut client = Peer::default();
    loop {
        tokio::select! {
            _=host.stop.cancelled()=>break,
            outgoing=rx.recv()=>{
                let msg=outgoing.context("请重新连接以同步会话")?;
                if client.wants(&msg){
                    timeout(Duration::from_secs(12),socket.send(Message::Text(msg.to_string().into()))).await??;
                }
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
                if let Some(reply)=client.handle(&host,request){
                    timeout(Duration::from_secs(12),socket.send(Message::Text(reply.to_string().into()))).await??;
                }
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct Peer {
    client: Option<String>,
    channels: HashMap<String, u64>,
    unsupported_policy: bool,
}
impl Peer {
    fn wants(&self, msg: &Value) -> bool {
        let p = &msg["params"];
        let Some(channel) = p["channel"].as_str() else {
            return false;
        };
        if self.client.is_none() {
            return false;
        }
        if self.client.as_deref() == p["origin"]["clientId"].as_str() {
            return true;
        }
        self.channels
            .get(channel)
            .is_some_and(|n| p["serverSeq"].as_u64().is_none_or(|v| v > *n))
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
            Err(e) => {
                json!({"jsonrpc":"2.0","id":id,"error":{"code":if e.to_string()=="unsupported method"{-32601}else{-32602},"message":display(&e.to_string())}})
            }
        })
    }
    fn subscribe(&mut self, h: &Host, channel: &str) -> Result<Value> {
        let snapshot = h.snapshot(channel)?;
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
            let channels = &p[if resume {
                "subscriptions"
            } else {
                "initialSubscriptions"
            }];
            for ch in channels
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .take(256)
            {
                if let Ok(s) = self.subscribe(h, ch) {
                    snapshots.push(s)
                }
            }
            if resume {
                self.client = Some(name.to_owned());
                return Ok(json!({"type":"snapshot","snapshots":snapshots}));
            }
            let versions = p["protocolVersions"]
                .as_array()
                .context("缺少 AHP 协议版本")?;
            let version = ["1.1.0", "1.0.0"]
                .into_iter()
                .find(|v| versions.iter().any(|item| item == v))
                .context("需要 AHP 1.x 客户端")?;
            self.client = Some(name.to_owned());
            let seq = h.store.lock().seq;
            if std::env::var_os("C3_DIAGNOSTICS").is_some() {
                eprintln!("AHP · 已初始化 {version} · {} 个订阅", snapshots.len());
            }
            return Ok(
                json!({"protocolVersion":version,"serverSeq":seq,"defaultDirectory":h.dir,
                "serverInfo":{"name":"HydraFusionCopilot","version":env!("CARGO_PKG_VERSION")},
                "environment":{"pathStyle":"windows"},"snapshots":snapshots}),
            );
        }
        let client = self.client.as_deref().context("请先初始化 AHP 连接")?;
        match method {
            "listSessions" => Ok(h.list()),
            "createSession" => {
                ensure!(!self.unsupported_policy, "当前客户端的托管策略与宿主不兼容");
                h.create(p)?;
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
