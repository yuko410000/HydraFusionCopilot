use super::io::Dialog;
use super::*;
use crate::{agent::Controls, events, metrics::Tokens, permission::display};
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
        self.host.action(
            &self.id,
            json!({"type":"chat/responsePart","turnId":self.turn,
            "part":{"kind":"markdown","id":Uuid::new_v4().to_string(),"content":content}}),
        )
    }
    async fn login(&self, source: Source) -> Result<()> {
        let service = &self.host.services;
        if service.ready(source).is_some()
            && (source != Source::ChatGpt
                || service
                    .auth
                    .as_ref()
                    .is_none_or(|auth| auth.signed_in().unwrap_or(false)))
        {
            return self.text("此订阅已经连接。请在模型列表中选择要使用的模型。");
        }
        match source {
            Source::ChatGpt => {
                let auth = service.auth.as_ref().context("当前模式不允许登录")?;
                if !auth.signed_in()? {
                    self.text("请在系统浏览器里使用 ChatGPT 登录。登录不消耗推理额度。")?;
                    auth.login(auth.has_legacy()?).await?;
                }
            }
            Source::Copilot => {
                if let Err(e) = service.catalog(source).await {
                    if !e.is::<crate::engine::NoGitHubLogin>() {
                        return Err(e);
                    }
                    self.text("请在本机 Agent Host 窗口中完成 GitHub Copilot 登录。")?;
                    let path = crate::native::resolve()?;
                    let code = tokio::task::spawn_blocking(move || {
                        crate::native::run(&path, &["login".into()])
                    })
                    .await??;
                    ensure!(code == 0, "GitHub 登录没有完成");
                }
            }
        }
        service.catalog(source).await?;
        if source == Source::Copilot
            && service
                .auth
                .as_ref()
                .is_some_and(|a| a.signed_in().unwrap_or(false))
            && let Err(e) = service.catalog(Source::ChatGpt).await
        {
            self.text(&format!("Copilot 已连接。ChatGPT 模型目录暂不可用，{e}"))?;
        }
        self.host.publish_agents();
        self.host.restore()?;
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
        conversation.select(source, &profile)?;
        if let Some(room) = self.host.store.lock().rooms.get_mut(&self.id) {
            room.model = self.model.clone();
        }
        let (tx, mut rx) = events::channel();
        let task = conversation.send_visible(
            self.turn.clone(),
            prompt,
            &text,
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
            tokens: None,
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
        let interrupted = self.cancel.is_cancelled();
        if !interrupted {
            let action = match &result {
                Ok(()) => {
                    json!({"type":"chat/turnComplete","turnId":self.turn,"duration":duration})
                }
                Err(e) => json!({"type":"chat/error","turnId":self.turn,"duration":duration,
                    "part":{"kind":"error","error":{"errorType":"provider","message":display(&e.to_string())}}}),
            };
            if let Err(e) = self.host.action(&self.id, action) {
                eprintln!("Agent Host 无法完成当前轮次 · {e}");
            }
        }
        {
            let mut store = self.host.store.lock();
            if let Some(room) = store.rooms.get_mut(&self.id) {
                room.active = None;
                room.conversation = self.previous;
                room.record = self.record;
            }
        }
        self.host
            .status(&self.id, if result.is_ok() || interrupted { 1 } else { 2 });
    }
}

struct Render<'a> {
    host: &'a Host,
    id: &'a str,
    turn: &'a str,
    model: &'a Value,
    part: Option<String>,
    thinking: Option<(String, Instant)>,
    tokens: Option<Tokens>,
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
            Event::Usage { session, report } => {
                let t = self
                    .tokens
                    .as_ref()
                    .map_or_else(|| report.tokens.clone(), |t| t.merge(&report.tokens));
                let mut usage = json!({"model":self.model,"_meta":{"copilotCodex":{"speed":report.speed(),
                    "cacheHitPercent":t.hit_rate(),"lastRequestPrefix":report.prefix,
                    "durationMs":report.total_ms,"firstTextMs":report.first_text_ms,"firstSummaryMs":report.first_summary_ms,
                    "firstToolMs":report.first_tool_ms,"reasoningTokens":t.reasoning,"cacheWriteTokens":t.written}}});
                for (name, count) in [
                    ("inputTokens", t.input),
                    ("outputTokens", t.output),
                    ("cacheReadTokens", t.cached),
                ] {
                    if let Some(n) = count {
                        usage[name] = n.into();
                    }
                }
                // VS Code reads the most recent *single* call for its native
                // speed indicator, and per-model turn totals for the footer.
                if report.total_ms > 0 && report.tokens.output.is_some() {
                    usage["_meta"]["vscode.modelCall"] = json!({
                        "schemaVersion":1,"sdkSessionId":session,"eventId":Uuid::new_v4().to_string(),
                        "model":self.model,"turnId":self.turn,"durationMs":report.total_ms,
                        "timeToFirstTokenMs":report.first_delta_ms,
                        "outputTtftMs":report.first_text_ms.into_iter().chain(report.first_tool_ms).min(),
                        "inputTokens":report.tokens.input,"outputTokens":report.tokens.output,
                        "cacheReadTokens":report.tokens.cached
                    });
                }
                if let (Some(input), Some(output), Some(cached)) = (t.input, t.output, t.cached) {
                    usage["_meta"]["turnTokenTotals"] = json!([{"model":self.model,"inputTokens":input,
                        "outputTokens":output,"cachedTokens":cached}]);
                }
                self.tokens = Some(t);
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
                    ) && images.len() < 4
                        && data.len() < 14 * 1024 * 1024,
                    "每轮只接受最多 4 张本地图片，每张不超过 10 MB"
                );
                ensure!(STANDARD.decode(data)?.len() <= 10 * 1024 * 1024, "图片过大");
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
