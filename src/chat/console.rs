use super::{connect, show_models, usage};
use crate::{
    catalog::{Profile, find},
    engine::{Conversation, Source, TurnInput},
    events::{self, Event},
    permission::{Terminal, display},
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use copilot_sdk::Attachment;
use rustyline::{DefaultEditor, error::ReadlineError};
use std::{fs, path::Path};
use std::{io::Write, sync::Arc};
use tokio_util::sync::CancellationToken;

const HELP: &str =
    "  /provider [订阅] [模型 ID]  切换 chatgpt、copilot，可同时重选模型，保留可见问答
  /login [chatgpt|copilot]  登录当前或指定订阅
  /model [模型 ID]     列出候选模型或切换
  /context [长度]      查询预算或切换窗口，例 128k、272k、max、auto
  /effort [档位]       查看可选档位或修改思考强度，auto 由服务决定
  /image <本地路径>    给下一轮附加图片，/clear-images 移除
  /usage               当前会话用量、缓存、首段和速度
  /cache               最近请求和会话累计的缓存命中率与前缀变化
  /compact             让 Copilot 压缩本会话，摘要可能消耗额度
  /sessions            列出已保存的同账号会话
  /new                 以当前设置新建会话，保留原会话
  /reconnect           核对额度后允许再次提交，不会重发消息
  /quit                退出，使用 --resume <会话 ID> 可恢复
  //开头的消息按普通文本发送一个 /。Ctrl+C 中止本轮。";

pub(super) fn attach(items: &mut Vec<Attachment>, path: &Path, p: &Profile) -> Result<()> {
    ensure!(p.vision, "当前模型未声明图片能力");
    let file = fs::metadata(path).context("无法读取指定图片")?;
    ensure!(
        file.is_file() && file.len() <= 10 * 1024 * 1024 && items.len() < 4,
        "每轮最多 4 张图片，每张不超过 10 MB"
    );
    let bytes = fs::read(path)?;
    ensure!(bytes.len() <= 10 * 1024 * 1024, "图片过大");
    let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF89a") || bytes.starts_with(b"GIF87a") {
        "image/gif"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else {
        bail!("只接受 PNG、JPEG、GIF 和 WebP 文件")
    };
    items.push(Attachment::Blob {
        data: STANDARD.encode(bytes),
        mime_type: mime.into(),
        display_name: path.file_name().map(|s| s.to_string_lossy().to_string()),
    });
    Ok(())
}
pub(super) struct Chat {
    pub(super) conversation: Conversation,
    pub(super) terminal: Arc<Terminal>,
    pub(super) attachments: Vec<Attachment>,
}
#[cfg(all(test, windows))]
#[tokio::test]
async fn startup_image_filter_expires_after_clearing_images_but_pool_remains() -> Result<()> {
    use crate::{
        engine::Services,
        support::{Fake, models},
    };
    let dir = tempfile::tempdir()?;
    let image = dir.path().join("image.png");
    fs::write(&image, b"\x89PNG\r\n\x1a\n")?;
    for restricted in [false, true] {
        let mut options = super::Options {
            images: vec![image.clone()],
            ..Default::default()
        };
        if restricted {
            options.pool = vec!["gpt-6.3-astra".into()];
        }
        let mut settings = Services::new(dir.path(), dir.path(), None, None);
        options.configure_catalog(&mut settings);
        let mut plan = models()?;
        plan.reverse();
        settings.filter_plan_models(&mut plan, &models()?)?;
        let services = Arc::new(Services::offline(
            dir.path(),
            dir.path(),
            plan,
            Arc::new(Fake::default()),
            1,
        ));
        let mut chat = options.open_chat(
            &services,
            Source::ChatGpt,
            None,
            Arc::new(Terminal::default()),
        )?;
        assert!(chat.conversation.selected()?.1.vision);
        assert!(chat.input("/model gpt-test").await.is_err());
        chat.input("/clear-images").await?;
        assert_eq!(chat.input("/model gpt-test").await.is_ok(), !restricted);
        assert_eq!(chat.conversation.selected()?.1.vision, restricted);
        if !restricted {
            assert!(
                chat.input(&format!("/image {}", image.display()))
                    .await
                    .is_err()
            );
        }
    }
    Ok(())
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn provider_can_explicitly_replace_a_retired_inactive_model() -> Result<()> {
    use crate::{
        engine::Services,
        support::{Fake, models},
    };
    let dir = tempfile::tempdir()?;
    let fake = Arc::new(Fake::default());
    let services = Arc::new(Services::offline(
        dir.path(),
        dir.path(),
        models()?,
        fake.clone(),
        1,
    ));
    let peer = services.add_github_fixture().await?;
    let profile = services
        .ready(Source::ChatGpt)
        .unwrap()
        .choose(None, None, None)?;
    let mut record = services.new_record(Source::ChatGpt, &profile)?;
    record.github_account = Some(services.ready(Source::Copilot).unwrap().account.clone());
    record.github_model = Some("retired".into());
    let terminal = Arc::new(Terminal::default());
    let mut chat = Chat {
        conversation: Conversation::open(
            services.clone(),
            record,
            super::controls(&terminal, Default::default()),
        )?,
        terminal,
        attachments: vec![],
    };
    assert!(chat.input("/provider copilot").await.is_err());
    assert_eq!(chat.conversation.selected()?.0, Source::ChatGpt);
    chat.input("/provider copilot demo-1").await?;
    assert_eq!(chat.conversation.selected()?.0, Source::Copilot);
    chat.conversation.record.selection.model = "retired".into();
    assert!(chat.input("/provider chatgpt").await.is_err());
    assert_eq!(chat.conversation.selected()?.0, Source::Copilot);
    chat.input("/provider chatgpt gpt-test").await?;
    let saved = &chat.conversation.record;
    let reloaded = crate::storage::Record::load(dir.path(), &saved.id, &saved.account)?;
    assert_eq!(reloaded.selection.model, "gpt-test");
    assert_eq!(reloaded.github_model.as_deref(), Some("demo-1"));
    assert!(reloaded.history.visible.is_empty() && fake.log.lock().is_empty());
    services.shutdown().await;
    peer.abort();
    Ok(())
}

impl Chat {
    pub(super) fn banner(&self) -> Result<()> {
        let (source, p) = self.conversation.selected()?;
        eprintln!(
            "  {} · {} · 会话 {}",
            source.title(),
            p.describe(),
            self.conversation.record.id
        );
        Ok(())
    }
    async fn provider(&mut self, arg: &str) -> Result<()> {
        let choice = if arg.is_empty() {
            self.terminal.ask("切换订阅并保留可见问答\n  1  ChatGPT 套餐或积分\n  2  GitHub Copilot\n请选择 [回车取消] ".into()).await.unwrap_or_default()
        } else {
            arg.to_owned()
        };
        let mut fields = choice.split_whitespace();
        let source = match fields
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "1" => Source::ChatGpt,
            "2" => Source::Copilot,
            "" => return Ok(()),
            s => Source::parse(s)?,
        };
        let model = fields.next();
        ensure!(fields.next().is_none(), "用法：/provider <订阅> [模型 ID]");
        let services = self.conversation.services.clone();
        connect(&services, &self.terminal, source).await?;
        let c = services.catalog(source).await?;
        let r = &self.conversation.record;
        let selected = if model.is_some() {
            c.choose(model, None, None)
        } else if source == Source::ChatGpt && r.plan_account.is_some() {
            c.choose(
                Some(&r.selection.model),
                Some(&r.selection.context.to_string()),
                Some(&r.selection.effort),
            )
        } else if source == Source::Copilot {
            c.choose(r.github_model.as_deref(), None, r.github_effort.as_deref())
        } else {
            c.choose(None, None, None)
        };
        let p = selected.with_context(|| {
            show_models(&c.models);
            format!("请用 /provider {} <模型 ID> 重选模型", source.id())
        })?;
        self.change(source, p)
    }
    fn change(&mut self, source: Source, p: Profile) -> Result<()> {
        ensure!(
            self.attachments.is_empty() || p.vision,
            "请移除待发图片或选择支持图片的模型"
        );
        let from = self.conversation.selected()?.0;
        self.conversation.select(source, &p)?;
        if from != source {
            eprintln!(
                "  已切换到 {}。下一条消息将带上本会话的可见问答。",
                source.title()
            );
        }
        self.banner()
    }
    async fn fresh(&mut self, source: Source, profile: &Profile) -> Result<()> {
        let services = self.conversation.services.clone();
        let r = services.new_record(source, profile)?;
        let new = Conversation::open(services, r, self.conversation.controls())?;
        self.conversation.close().await;
        self.conversation = new;
        self.attachments.clear();
        self.banner()
    }
    async fn input(&mut self, line: &str) -> Result<()> {
        let line = line.trim();
        if line.is_empty() {
            return Ok(());
        }
        if let Some(input) = TurnInput::terminal_text(line) {
            return self.send(input).await;
        }
        let (command, arg) = line
            .split_once(char::is_whitespace)
            .map(|(s, a)| (s, a.trim()))
            .unwrap_or((line, ""));
        let (source, profile) = self.conversation.selected()?;
        let s = &profile.selected;
        let services = self.conversation.services.clone();
        let models = &services.catalog(source).await?.models;
        let m = find(models, &s.model)?;
        match command {
            "/help" | "/?" => {
                eprintln!("{HELP}");
                #[cfg(feature = "fusion-preview")]
                if source == Source::ChatGpt && crate::fusion::tier(&s.model).is_some() {
                    eprintln!(
                        "  /escalate            使用 GitHub 为上一条回答预留的多模型复审方案，会使用订阅额度"
                    );
                }
            }
            #[cfg(feature = "fusion-preview")]
            "/escalate" if source == Source::ChatGpt && crate::fusion::tier(&s.model).is_some() => {
                ensure!(
                    arg.is_empty() && self.attachments.is_empty(),
                    "/escalate 不接受参数或附件"
                );
                self.send(TurnInput::parse(line, line)?).await?;
            }
            "/provider" => self.provider(arg).await?,
            "/login" => {
                let provider = if arg.is_empty() {
                    source
                } else {
                    Source::parse(arg)?
                };
                if provider == Source::ChatGpt {
                    let auth = services.auth.as_ref().context("当前模式不能登录")?;
                    auth.login(auth.has_legacy()?).await?;
                    eprintln!("{}", auth.status()?);
                } else {
                    let path = crate::native::resolve()?;
                    ensure!(
                        crate::native::run(&path, &["login".into()])? == 0,
                        "登录未完成"
                    );
                }
            }
            "/cache" => println!("{}", super::cache(&self.conversation.record)),
            "/usage" => {
                println!("{}", usage(&self.conversation.record));
                if let Some(router) = services.router() {
                    let (used, max) = router.counts();
                    match max {
                        Some(max) => println!("本进程 ChatGPT 请求 {used}/{max}"),
                        None => println!("本进程 ChatGPT 请求 {used} 次"),
                    }
                }
            }
            "/sessions" => {
                for r in services.records()? {
                    println!(
                        "{}  ·  {}  ·  {} 轮",
                        r.id,
                        r.provider,
                        r.history.visible.len()
                    );
                }
            }
            "/new" => self.fresh(source, &profile).await?,
            "/compact" => {
                ensure!(
                    arg.is_empty() && self.attachments.is_empty(),
                    "压缩命令不接受参数或附件"
                );
                if self
                    .terminal
                    .confirm("使用 Copilot 压缩当前会话？生成摘要可能消耗当前订阅额度。")
                    .await
                {
                    self.send(TurnInput::parse(line, line)?).await?;
                }
            }
            "/model" if arg.is_empty() => {
                self.banner()?;
                show_models(models);
            }
            "/model" => {
                let target = find(models, arg)?;
                let context = if source == Source::ChatGpt && s.context <= target.max_window {
                    s.context.to_string()
                } else {
                    "auto".into()
                };
                let effort = if target.efforts.contains(&s.effort) {
                    &s.effort
                } else {
                    "auto"
                };
                self.change(source, target.profile(&context, effort)?)?;
            }
            "/context" if arg.is_empty() => {
                eprintln!("{} · 目录上限 {}", profile.describe(), m.max_window);
                if let Some(context) = &self.conversation.record.native_context {
                    eprintln!("{context}");
                }
            }
            "/context" => {
                ensure!(
                    source == Source::ChatGpt,
                    "原生 GitHub Copilot 管理该模型的上下文"
                );
                self.change(source, m.profile(arg, &s.effort)?)?;
            }
            "/effort" if arg.is_empty() => {
                eprintln!("当前 {} · 可选 auto {}", s.effort, m.efforts.join(" "))
            }
            "/effort" => self.change(source, m.profile(&s.context.to_string(), arg)?)?,
            "/image" => {
                attach(
                    &mut self.attachments,
                    Path::new(arg.trim_matches('"')),
                    &profile,
                )?;
                eprintln!("下一轮将发送 {} 张图片。", self.attachments.len());
            }
            "/clear-images" => {
                self.attachments.clear();
                eprintln!("已移除待发图片。");
            }
            "/reconnect" => {
                if let Some(router) = services.router() {
                    router.reconnect();
                }
                eprintln!("已解除本地暂停。请重新输入任务。");
            }
            _ => bail!("未知命令，输入 /help 查看可用命令"),
        }
        Ok(())
    }
    pub(super) async fn interact(&mut self) -> Result<()> {
        let mut editor = DefaultEditor::new()?;
        loop {
            let line = match editor.readline("\n› ") {
                Ok(line) => line,
                Err(ReadlineError::Eof) => break,
                Err(ReadlineError::Interrupted) => continue,
                Err(e) => return Err(e.into()),
            };
            if matches!(line.trim(), "/quit" | "/exit") {
                break;
            }
            if !line.trim().is_empty() {
                let _ = editor.add_history_entry(line.as_str());
            }
            if let Err(e) = self.input(&line).await {
                eprintln!("× {}", display(&format!("{e:#}")));
            }
        }
        eprintln!(
            "恢复会话  HydraFusionCopilot --resume {}",
            self.conversation.record.id
        );
        Ok(())
    }
    pub(super) async fn send(&mut self, input: TurnInput<'_>) -> Result<()> {
        self.terminal.take_denied();
        let (tx, mut rx) = events::channel();
        let cancel = CancellationToken::new();
        let attachments = std::mem::take(&mut self.attachments);
        let mut line = false;
        let mut live = false;
        let mut lost = false;
        let tty = self.terminal.interactive;
        let result = {
            let task = self.conversation.send_visible(
                uuid::Uuid::new_v4().to_string(),
                input,
                attachments,
                tx,
                cancel.clone(),
            );
            tokio::pin!(task);
            let mut finished = None;
            let mut listening = true;
            loop {
                tokio::select! {
                    biased;
                    _=tokio::signal::ctrl_c(),if !cancel.is_cancelled()=>cancel.cancel(),
                    event=rx.recv(),if listening=>{
                        let Some(event)=event else{listening=false;continue;};
                        if live{eprint!("\r{:45}\r","");live=false;}
                        match event{
                            Event::Text(chunk)=>{
                                let mut out=std::io::stdout().lock();
                                if out.write_all(display(&chunk).as_bytes()).and_then(|_|out.flush()).is_err(){lost=true;cancel.cancel();}
                                line = !chunk.ends_with('\n');
                            }
                            Event::Summary(text) if tty=>{
                                if line{println!();line=false;}
                                eprint!("{}", display(&text));
                            }
                            Event::Thinking if tty && !line && !live=>eprint!("  思考中… "),
                            Event::ThinkingDone if tty=>eprintln!(),
                            Event::ToolInput {name,bytes,ms,..} if tty && self.terminal.prompt.try_lock().is_ok()=>{
                                if line{println!();line=false;}
                                eprint!("\r  {}", crate::events::generating(&name,bytes,ms));live=true;
                            }
                            Event::ToolStart{name,..}=>{
                                if line{println!();line=false;}
                                eprintln!("  → {}",display(&name));
                            }
                            Event::ToolEnd{ok,ms,..}=>eprintln!("  {} 工具 {ms} ms",if ok{"✓"}else{"×"}),
                            Event::Activity(status) if tty&&!line&&self.terminal.prompt.try_lock().is_ok()=>{
                                eprint!("\r  {}",display(&status));live=true;
                            }
                            _=>{}
                        }
                    }
                    r=&mut task,if finished.is_none()=>finished=Some(r),
                    else=>break
                }
                if finished.is_some() && rx.is_empty() {
                    break;
                }
            }
            finished.context("会话提前结束")?
        };
        if live {
            eprint!("\r{:45}\r", "");
        }
        if line {
            let _ = writeln!(std::io::stdout());
        }
        ensure!(!lost, "输出管道已关闭");
        let r = &self.conversation.record;
        eprintln!("  {}", r.timing());
        if self.terminal.take_denied() {
            bail!("操作已拒绝")
        }
        let turn = result?;
        for report in &turn.reports {
            eprintln!("  {report}");
        }
        Ok(())
    }
}
