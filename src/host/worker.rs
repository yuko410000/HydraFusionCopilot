use super::io::Dialog;
use super::*;
use crate::{agent::Controls, events, host::usage::TurnUsage, permission::display};
use anyhow::bail;
use base64::{Engine, engine::general_purpose::STANDARD};
use copilot_sdk::Attachment;
use std::time::Instant;

pub(super) struct Job {
    pub host: Arc<Host>,
    pub id: String,
    pub turn: String,
    pub cancel: CancellationToken,
    pub message: Value,
    pub model: Option<Value>,
    pub previous: Option<Conversation>,
    pub record: Option<Record>,
    pub started: Instant,
}
impl Job {
    fn text(&self, content: &str) -> Result<()> {
        ensure!(!self.cancel.is_cancelled(), "本轮已取消");
        self.host.action(
            &self.id,
            json!({"type":"chat/responsePart","turnId":self.turn,
            "part":{"kind":"markdown","id":Uuid::new_v4().to_string(),"content":content}}),
        )
    }
    async fn login_catalog(&self, source: Source) -> Result<()> {
        #[cfg(all(test, windows))]
        if source == Source::Copilot && self.host.login_fixture.get().is_some() {
            return Err(crate::engine::NoGitHubLogin.into());
        }
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => bail!("本轮已取消"),
            result = self.host.services.catalog(source) => result.map(|_| ()),
        }
    }
    fn login_command(&self) -> Result<std::process::Command> {
        #[cfg(all(test, windows))]
        if let Some(dir) = self.host.login_fixture.get() {
            return super::state::fake_login_command(dir);
        }
        crate::native::command(&crate::native::resolve()?, &["login".into()])
    }
    async fn login(&self, source: Source) -> Result<()> {
        let service = &self.host.services;
        let connected = service.ready(source).is_some()
            && (source != Source::ChatGpt
                || service
                    .auth
                    .as_ref()
                    .is_none_or(|auth| auth.signed_in().unwrap_or(false)));
        match source {
            _ if connected => (),
            Source::ChatGpt => {
                let auth = service.auth.as_ref().context("当前模式不允许登录")?;
                if !auth.signed_in()? {
                    self.text("请在系统浏览器里使用 ChatGPT 登录。登录不消耗推理额度。")?;
                    tokio::select! {
                        biased;
                        _ = self.cancel.cancelled() => bail!("本轮已取消"),
                        result = auth.login(auth.has_legacy()?) => result?,
                    }
                }
            }
            Source::Copilot => {
                if let Err(e) = self.login_catalog(source).await {
                    if !e.is::<crate::engine::NoGitHubLogin>() {
                        return Err(e);
                    }
                    self.text("请在本机 Agent Host 窗口中完成 GitHub Copilot 登录。")?;
                    let mut child = tokio::process::Command::from(self.login_command()?)
                        .kill_on_drop(true)
                        .spawn()
                        .context("启动原版 Copilot 失败")?;
                    let status = tokio::select! {
                        biased;
                        _ = self.cancel.cancelled() => {
                            child.kill().await.context("未能回收本次 Copilot 登录进程")?;
                            bail!("本轮已取消");
                        }
                        result = child.wait() => result.context("等待 Copilot 登录失败")?,
                    };
                    ensure!(status.success(), "GitHub 登录没有完成");
                }
            }
        }
        self.login_catalog(source).await?;
        if source == Source::Copilot
            && service
                .auth
                .as_ref()
                .is_some_and(|a| a.signed_in().unwrap_or(false))
            && let Err(e) = self.login_catalog(Source::ChatGpt).await
        {
            self.text(&format!("Copilot 已连接。ChatGPT 模型目录暂不可用，{e}"))?;
        }
        ensure!(!self.cancel.is_cancelled(), "本轮已取消");
        self.host.publish_agents();
        self.host.restore()?;
        if connected {
            return self.text("此订阅已经连接。请在模型列表中选择要使用的模型。");
        }
        self.text("连接成功。请从上方选择模型并发送任务，刚才的消息没有发给任何模型。")
    }
    async fn execute(&mut self) -> Result<()> {
        ensure!(!self.cancel.is_cancelled(), "本轮已取消");
        let prompt = self.message["text"].as_str().context("请输入任务")?;
        let services = self.host.services.clone();
        if matches!(prompt.trim(), "/usage" | "/cache" | "/context") {
            let record = self
                .previous
                .as_ref()
                .map(|c| &c.record)
                .or(self.record.as_ref())
                .context("此会话还没有模型用量")?;
            let text = if prompt.trim() == "/context" {
                record
                    .native_context
                    .as_ref()
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "Copilot 暂未上报上下文统计".into())
            } else if prompt.trim() == "/cache" {
                crate::chat::cache(record)
            } else {
                crate::chat::usage(record)
            };
            return self.text(&text.replace('\n', "  \n"));
        }
        if prompt.trim() == "/reconnect" {
            if let Some(r) = services.router() {
                r.reconnect();
            }
            return self.text("已解除本地暂停，没有重发消息。");
        }
        if prompt.trim() == "/login chatgpt" {
            return self.login(Source::ChatGpt).await;
        }
        if prompt.trim() == "/login copilot" {
            return self.login(Source::Copilot).await;
        }
        let sel = self
            .model
            .as_ref()
            .context("请在会话的模型菜单选择 ChatGPT 或 GitHub Copilot")?;
        let (provider, model) = sel["id"]
            .as_str()
            .and_then(|v| v.split_once(':'))
            .context("请选择此宿主提供的模型")?;
        let source = Source::parse(provider)?;
        if model == "@connect" || prompt.trim() == "/login" {
            return self.login(source).await;
        }
        let config = &sel["config"];
        let effort = config
            .get("thinkingLevel")
            .or_else(|| config.get("reasoningEffort"))
            .map(|v| v.as_str().context("思考档位无效"))
            .transpose()?;
        let window = if source == Source::ChatGpt {
            config
                .get("contextSize")
                .map(|n| {
                    n.as_u64()
                        .map(|v| v.to_string())
                        .or_else(|| n.as_str().map(str::to_owned))
                        .context("上下文长度无效")
                })
                .transpose()?
        } else {
            None
        };
        let profile =
            services
                .catalog(source)
                .await?
                .choose(Some(model), window.as_deref(), effort)?;
        let (text, attachments) = attachments(&self.message, &services.cwd)?;
        if self.previous.is_none() {
            let mut record = match &self.record {
                Some(r) => r.clone(),
                None => services.new_record(source, &profile)?,
            };
            record.id = self.id.clone();
            let dialog = Arc::new(Dialog {
                host: Arc::downgrade(&self.host),
                room: self.id.clone(),
            });
            let controls = Controls {
                interactive: true,
                permissions: dialog.clone(),
                input: Some(dialog),
                integration: self.host.integration.clone(),
            };
            self.previous = Some(Conversation::open(services.clone(), record, controls)?);
            self.record = None;
        }
        let conversation = self.previous.as_mut().context("无法创建会话")?;
        let changed = conversation.select_if_changed(source, &profile)?;
        if changed {
            self.host.context(&self.id, &self.turn, None)?;
        }
        {
            let mut store = self.host.store.lock();
            let room = store.rooms.get_mut(&self.id).context("会话不存在")?;
            let sync_draft = room.seeded_draft && room.model != self.model;
            room.model = self.model.clone();
            if sync_draft {
                self.host.chat_locked(
                    &mut store,
                    &self.id,
                    json!({
                        "type":"chat/draftChanged",
                        "draft":{"text":"","origin":{"kind":"user"},"model":sel}
                    }),
                    None,
                )?;
            }
        }
        let (tx, mut rx) = events::channel();
        let task = conversation.send_visible(
            self.turn.clone(),
            crate::engine::TurnInput::parse(prompt, &text)?,
            attachments,
            tx,
            self.cancel.clone(),
        );
        tokio::pin!(task);
        let mut render = Render {
            host: &self.host,
            id: &self.id,
            turn: &self.turn,
            model: &sel["id"],
            part: None,
            thinking: None,
            usage: TurnUsage::default(),
            names: HashMap::new(),
        };
        let mut closed = false;
        let result = loop {
            tokio::select! {
                biased;
                Some(ev)=rx.recv(),if !closed=>render.render(ev)?,
                result=&mut task=>break result,
                else=>{closed=true;}
            }
        };
        while let Ok(ev) = rx.try_recv() {
            render.render(ev)?;
        }
        render.end_thinking()?;
        result?;
        Ok(())
    }
    pub(super) async fn run(mut self) {
        let result = self.execute().await;
        let _ = self.host.activity(&self.id, &self.turn, None);
        let duration = self.started.elapsed().as_millis() as u64;
        let mut store = self.host.store.lock();
        let Some(room) = store.rooms.get_mut(&self.id) else {
            return;
        };
        let Some(active) = room.active.take_if(|a| a.id == self.turn) else {
            eprintln!("Agent Host 无法归还已失效的轮次");
            return;
        };
        room.conversation = self.previous;
        room.record = self.record;
        let usage = room
            .conversation
            .as_ref()
            .map(|c| &c.record)
            .or(room.record.as_ref())
            .filter(|r| r.history.native_session.is_some())
            .and_then(|r| r.native_usage.clone());
        if let Err(e) = self.host.context_locked(&mut store, &self.id, usage) {
            eprintln!("Agent Host 无法同步最终上下文用量 · {e}");
        }
        let interrupted = active.cancel.is_cancelled();
        let terminal = if let Some((action, origin)) = active.cancellation {
            Some((action, Some(origin)))
        } else if !interrupted {
            let action = match &result {
                Ok(()) => {
                    json!({"type":"chat/turnComplete","turnId":self.turn,"duration":duration})
                }
                Err(e) => json!({"type":"chat/error","turnId":self.turn,"duration":duration,
                    "part":{"kind":"error","error":{"errorType":"provider","message":display(&e.to_string())}}}),
            };
            Some((action, None))
        } else {
            None
        };
        if let Some((action, origin)) = terminal
            && let Err(e) = self.host.chat_locked(&mut store, &self.id, action, origin)
        {
            eprintln!("Agent Host 无法完成当前轮次 · {e}");
        }
        self.host.status_locked(
            &mut store,
            &self.id,
            if result.is_ok() || interrupted { 1 } else { 2 },
            false,
        );
    }
}

struct Render<'a> {
    host: &'a Host,
    id: &'a str,
    turn: &'a str,
    model: &'a Value,
    part: Option<String>,
    thinking: Option<(String, Instant)>,
    usage: TurnUsage,
    names: HashMap<String, String>,
}
impl Render<'_> {
    fn end_thinking(&mut self) -> Result<()> {
        if let Some((key, start)) = self.thinking.take() {
            self.host.action(
                self.id,
                json!({"type":"chat/reasoning","turnId":self.turn,
                "partId":key,"content":"","duration":start.elapsed().as_millis() as u64}),
            )?;
        }
        Ok(())
    }
    fn begin_tool(&mut self, id: &str, name: &str) -> Result<()> {
        self.end_thinking()?;
        self.part = None;
        if !self.names.contains_key(id) {
            let name = display(name);
            self.host.action(
                self.id,
                json!({"type":"chat/toolCallStart","turnId":self.turn,
                "toolCallId":id,"toolName":name,"displayName":name}),
            )?;
        }
        self.names.insert(id.into(), display(name));
        Ok(())
    }
    fn render(&mut self, ev: Event) -> Result<()> {
        let (host, session) = (self.host, self.id);
        let send = |a| host.action(session, a);
        match ev {
            Event::Activity(text) => self.host.activity(self.id, self.turn, Some(&text))?,
            Event::Thinking | Event::Summary(_) => {
                let chunk = if let Event::Summary(s) = ev {
                    display(&s)
                } else {
                    String::new()
                };
                if let Some((key, _)) = &self.thinking {
                    if !chunk.is_empty() {
                        send(
                            json!({"type":"chat/reasoning","turnId":self.turn,"partId":key,"content":chunk}),
                        )?;
                    }
                } else {
                    self.part = None;
                    let key = Uuid::new_v4().to_string();
                    send(json!({"type":"chat/responsePart","turnId":self.turn,
                        "part":{"kind":"reasoning","id":key,"content":chunk,"startedAt":now()}}))?;
                    self.thinking = Some((key, Instant::now()));
                }
            }
            Event::ThinkingDone => self.end_thinking()?,
            Event::Text(text) => {
                self.end_thinking()?;
                let text = display(&text);
                if let Some(key) = &self.part {
                    send(
                        json!({"type":"chat/delta","turnId":self.turn,"partId":key,"content":text}),
                    )?;
                } else {
                    let id = Uuid::new_v4().to_string();
                    send(json!({"type":"chat/responsePart","turnId":self.turn,
                        "part":{"kind":"markdown","id":id,"content":text}}))?;
                    self.part = Some(id);
                }
            }
            Event::ToolInput {
                id,
                name,
                bytes,
                ms,
            } => {
                self.begin_tool(&id, &name)?;
                let msg = events::generating(&name, bytes, ms);
                send(
                    json!({"type":"chat/toolCallDelta","turnId":self.turn,"toolCallId":id,
                    "invocationMessage":msg}),
                )?;
            }
            Event::ToolStart { id, name } => {
                self.begin_tool(&id, &name)?;
                self.host.activity(
                    self.id,
                    self.turn,
                    Some(&format!("正在执行 {}", display(&name))),
                )?;
                send(
                    json!({"type":"chat/toolCallReady","turnId":self.turn,"toolCallId":id,
                        "invocationMessage":format!("正在执行 {}", display(&name)),"confirmed":"not-needed"}),
                )?;
            }
            Event::ToolEnd { id, ok, ms } => {
                let name = self.names.remove(&id).unwrap_or_else(|| "Copilot".into());
                let desc = format!(
                    "{name} {} · {ms} ms",
                    if ok {
                        "执行完成"
                    } else {
                        "执行未完成"
                    }
                );
                send(
                    json!({"type":"chat/toolCallComplete","turnId":self.turn,"toolCallId":id,
                    "result":{"success":ok,"pastTenseMessage":desc}}),
                )?;
            }
            Event::Context(info) => host.context(self.id, self.turn, Some(info))?,
            Event::Usage {
                session,
                main,
                report,
            } => {
                let usage = self
                    .usage
                    .update(&session, self.turn, self.model, main, &report);
                send(json!({"type":"chat/usage","turnId":self.turn,"usage":usage}))?;
            }
            _ => {}
        }
        Ok(())
    }
}
fn attachments(message: &Value, cwd: &std::path::Path) -> Result<(String, Vec<Attachment>)> {
    let mut text = message["text"]
        .as_str()
        .context("缺少任务内容")?
        .to_string();
    let mut images = vec![];
    for a in message["attachments"].as_array().into_iter().flatten() {
        match a["type"].as_str().or_else(|| a["kind"].as_str()) {
            Some("embeddedResource") => {
                let data = a["data"].as_str().context("缺少图片内容")?;
                let mime = a["contentType"].as_str().context("图片格式缺失")?;
                ensure!(
                    matches!(
                        mime,
                        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                    ) && images.len() < MAX_IMAGES
                        && data.len() <= MAX_ENCODED_IMAGE,
                    "每轮只接受最多 4 张本地图片，每张不超过 10 MiB"
                );
                ensure!(STANDARD.decode(data)?.len() <= MAX_IMAGE_BYTES, "图片过大");
                images.push(Attachment::Blob {
                    data: data.to_string(),
                    mime_type: mime.to_string(),
                    display_name: None,
                });
            }
            Some("resource") => {
                let file =
                    local_file_uri(a["uri"].as_str().context("附件缺少地址")?)?.canonicalize()?;
                let cwd = cwd.canonicalize()?;
                let rel = file.strip_prefix(cwd).context("附件超出本会话的工作目录")?;
                text.push_str(&format!("\n[附加的相对路径] {}", rel.display()));
            }
            Some("simple") => {
                if let Some(model) = a["modelRepresentation"].as_str() {
                    text.push('\n');
                    text.push_str(model);
                }
            }
            _ => bail!("当前宿主不支持这种附件，未提交任务"),
        }
    }
    Ok((text, images))
}
