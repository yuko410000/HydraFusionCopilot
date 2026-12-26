//! Terminal and script entry points. One explicit subscription per turn,
//! selected at startup or inside a running conversation.
mod console;

use crate::{
    agent::{Controls, Integration},
    auth::Auth,
    catalog::{Model, Profile},
    engine::{Catalog, Conversation, Services, Source, TurnInput},
    metrics::USAGE_URL,
    permission::{Terminal, display},
    storage::{self, Record},
};
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use std::{
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Args, Debug, Default)]
pub struct Options {
    /// 执行一次任务。省略时进入交互模式
    #[arg(short = 'p', long)]
    pub prompt: Option<String>,
    /// 当前账号模型目录中的 ID
    #[arg(long)]
    pub model: Option<String>,
    /// 当前会话的总窗口，例如 128k、272000、auto 或 max
    #[arg(long)]
    pub context: Option<String>,
    /// 目录支持的思考档位，auto 由服务决定
    #[arg(long)]
    pub effort: Option<String>,
    /// 只使用这些订阅模型，按英文逗号分隔
    #[arg(long, value_delimiter = ',')]
    pub pool: Vec<String>,
    /// 恢复同一账号、同一目录的订阅会话
    #[arg(long)]
    pub resume: Option<String>,
    /// 可选的 ChatGPT 进程请求上限，含工具回传。默认不限制
    #[arg(long)]
    pub limit: Option<usize>,
    /// 只允许自动批准工作目录内普通文件的读取
    #[arg(long)]
    pub allow_read: bool,
    /// 只向 Copilot 开放指定工具，按英文逗号分隔
    #[arg(long, value_delimiter = ',')]
    pub tools: Vec<String>,
    /// 显式加载可信任的 MCP JSON 配置
    #[arg(long)]
    pub mcp_config: Option<PathBuf>,
    /// 显式加载技能目录，可重复
    #[arg(long = "skill-dir")]
    pub skills: Vec<PathBuf>,
    /// 显式加载自定义代理目录，可重复
    #[arg(long = "agent-dir")]
    pub agents: Vec<PathBuf>,
    /// 选用指定的自定义代理
    #[arg(long)]
    pub agent: Option<String>,
    /// 附加一张本地 PNG、JPEG、GIF 或 WebP，可重复
    #[arg(long = "image")]
    pub images: Vec<PathBuf>,
}
impl Options {
    fn configure_catalog(&self, services: &mut Services) {
        services.filter = self.pool.clone();
        // 恢复时首先加载的是创建账号的目录，未必是实际发送图片的订阅。
        services.vision = self.resume.is_none() && self.prompt.is_some() && !self.images.is_empty();
    }

    fn open_chat(
        &self,
        services: &Arc<Services>,
        provider: Source,
        saved: Option<Record>,
        terminal: Arc<Terminal>,
    ) -> Result<console::Chat> {
        let catalog = services.ready(provider).context("订阅尚未就绪")?;
        let controls = controls(&terminal, self.integration()?);
        let resumed = saved
            .map(|r| Conversation::open(services.clone(), r, controls.clone()))
            .transpose()?;
        let current = resumed.as_ref().map(|c| &c.record);
        ensure!(
            current.is_none_or(|r| r.provider == provider.id()),
            "恢复期间订阅已切换，请重新打开会话"
        );
        let profile = if current.is_none() && self.model.is_none() && !self.images.is_empty() {
            let model = catalog
                .models
                .iter()
                .find(|m| m.vision)
                .context("当前目录没有支持图片的模型")?;
            catalog.choose(
                Some(&model.slug),
                self.context.as_deref(),
                self.effort.as_deref(),
            )?
        } else {
            self.profile(services, catalog, current)?
        };
        let mut attachments = vec![];
        for path in &self.images {
            console::attach(&mut attachments, path, &profile)?;
        }
        let conversation = if let Some(mut c) = resumed {
            c.select(provider, &profile)?;
            c
        } else {
            Conversation::open(
                services.clone(),
                services.new_record(provider, &profile)?,
                controls,
            )?
        };
        Ok(console::Chat {
            conversation,
            terminal,
            attachments,
        })
    }

    fn profile(
        &self,
        services: &Services,
        catalog: &Catalog,
        saved: Option<&Record>,
    ) -> Result<Profile> {
        let prev = if let Some(record) = saved {
            services.owner(record)?;
            match services.selected(record) {
                Ok((_, p)) => self
                    .model
                    .as_ref()
                    .is_none_or(|id| id == &p.selected.model)
                    .then_some(p),
                Err(_) if self.model.is_some() => None,
                Err(e) => return Err(e.context("原模型或档位已不可用，请用 --model 重选")),
            }
        } else {
            None
        };
        let context = prev.as_ref().map(|p| p.selected.context.to_string());
        catalog.choose(
            self.model
                .as_deref()
                .or_else(|| prev.as_ref().map(|p| p.selected.model.as_str())),
            self.context.as_deref().or(context.as_deref()),
            self.effort
                .as_deref()
                .or_else(|| prev.as_ref().map(|p| p.selected.effort.as_str())),
        )
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(self.limit != Some(0), "--limit 必须大于 0");
        if let Some(p) = &self.prompt {
            ensure!(!p.trim().is_empty(), "请提供非空任务")
        } else {
            ensure!(
                io::stdin().is_terminal() && io::stderr().is_terminal(),
                "非交互终端请使用 -p 提供任务"
            )
        }
        for dir in self.skills.iter().chain(self.agents.iter()) {
            ensure!(dir.is_dir(), "找不到指定的技能或代理目录")
        }
        if let Some(path) = &self.mcp_config {
            ensure!(path.is_file(), "找不到 MCP 配置文件");
        }
        for file in &self.images {
            ensure!(file.is_file(), "找不到附加图片");
        }
        Ok(())
    }
    pub fn integration(&self) -> Result<Integration> {
        let absolute = |items: &[PathBuf]| {
            items
                .iter()
                .map(std::path::absolute)
                .collect::<std::io::Result<Vec<_>>>()
        };
        Ok(Integration {
            mcp: self.mcp_config.clone(),
            skills: absolute(&self.skills)?,
            agents: absolute(&self.agents)?,
            agent: self.agent.clone(),
            available_tools: (!self.tools.is_empty()).then(|| self.tools.clone()),
        })
    }
}
#[derive(Debug)]
pub struct Interrupted;
impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("已中止，未自动重试")
    }
}
impl std::error::Error for Interrupted {}

#[test]
fn resume_needs_an_explicit_replacement_for_a_retired_model() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let services = Services::offline(
        dir.path(),
        dir.path(),
        crate::support::models()?,
        Arc::new(crate::support::Fake::default()),
        1,
    );
    let source = Source::ChatGpt;
    let catalog = services.ready(source).unwrap();
    let old = catalog.choose(Some("gpt-6.3-astra"), Some("872000"), Some("high"))?;
    let mut record = services.new_record(source, &old)?;
    let mut options = Options::default();
    assert_eq!(options.profile(&services, catalog, Some(&record))?, old);
    record.selection.model = "retired".into();
    assert!(options.profile(&services, catalog, Some(&record)).is_err());
    options.model = Some("gpt-test".into());
    let selected = options.profile(&services, catalog, Some(&record))?;
    assert_eq!(selected, catalog.choose(Some("gpt-test"), None, None)?);
    record.plan_account = Some("other".into());
    assert!(options.profile(&services, catalog, Some(&record)).is_err());
    Ok(())
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn first_copilot_image_uses_vision_only_for_an_implicit_new_selection() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let services = Arc::new(Services::new(dir.path(), dir.path(), None, None));
    let peer = services.github_fixture(Arc::default(), true).await?;
    let source = Source::Copilot;
    let first = services.ready(source).unwrap().choose(None, None, None)?;
    assert!(!first.vision);
    let image = dir.path().join("sample.png");
    std::fs::write(&image, b"\x89PNG\r\n\x1a\n")?;
    let mut options = Options {
        images: vec![image],
        ..Default::default()
    };
    let terminal = Arc::new(Terminal::default());
    let chat = options.open_chat(&services, source, None, terminal.clone())?;
    assert_eq!(
        chat.conversation.selected()?.1.selected.model,
        "demo-vision"
    );
    assert_eq!(chat.attachments.len(), 1);
    let saved = services.new_record(source, &first)?;
    saved.save(dir.path())?;
    assert!(
        options
            .open_chat(&services, source, Some(saved), terminal.clone())
            .is_err()
    );
    options.model = Some(first.selected.model);
    assert!(
        options
            .open_chat(&services, source, None, terminal)
            .is_err()
    );
    services.shutdown().await;
    peer.abort();
    Ok(())
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn resume_image_checks_vision_in_the_selected_subscription_not_the_creator() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let image = dir.path().join("image.png");
    std::fs::write(&image, b"\x89PNG\r\n\x1a\n")?;
    let mut options = Options {
        images: vec![image],
        pool: vec!["gpt-test".into()],
        ..Default::default()
    };
    let source = Source::ChatGpt;
    let mut model = crate::support::models()?.remove(1);
    model.vision = false;
    let base = Services::offline(
        dir.path(),
        dir.path(),
        vec![model.clone()],
        Arc::new(crate::support::Fake::default()),
        1,
    );
    let peer = base.github_fixture(Arc::default(), true).await?;
    let mut record = base.new_record(
        source,
        &base.ready(source).unwrap().choose(None, None, None)?,
    )?;
    let visual = base
        .ready(Source::Copilot)
        .unwrap()
        .choose(Some("demo-vision"), None, None)?;
    base.select(&mut record, Source::Copilot, &visual)?;
    record.save(dir.path())?;
    options.resume = Some(record.id.clone());
    for scripted in [false, true] {
        options.prompt = scripted.then(|| "offline".into());
        let mut services = Services::new(dir.path(), dir.path(), None, None);
        options.configure_catalog(&mut services);
        let mut candidates = vec![model.clone()];
        services.filter_plan_models(&mut candidates, std::slice::from_ref(&model))?;
        let account = record.account.clone();
        let catalog = Catalog {
            account: account.clone(),
            models: candidates,
        };
        let router = Arc::new(crate::router::Router::new(&account, None, 1));
        assert!(services.plan_slot().set((catalog, router)).is_ok());
        let log = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let peer = services.github_fixture(log.clone(), true).await?;
        let services = Arc::new(services);
        let owner = Source::parse(Record::origin(dir.path(), &record.id)?)?;
        let saved = Record::load(
            dir.path(),
            &record.id,
            &services.catalog(owner).await?.account,
        )?;
        let provider = Source::parse(&saved.provider)?;
        let mut chat = options.open_chat(
            &services,
            provider,
            Some(saved),
            Arc::new(Terminal::default()),
        )?;
        assert_eq!(
            chat.conversation.selected()?,
            (Source::Copilot, visual.clone())
        );
        assert_eq!(chat.attachments.len(), 1);
        if let Some(prompt) = options.prompt.as_deref() {
            chat.conversation
                .send(
                    prompt,
                    chat.attachments,
                    crate::events::channel().0,
                    tokio_util::sync::CancellationToken::new(),
                )
                .await?;
            let requests = log.lock();
            assert!(
                requests
                    .iter()
                    .any(|r| r["method"] == "session.create"
                        && r["params"]["model"] == "demo-vision")
            );
            assert!(requests.iter().any(|r| r["method"] == "session.sendAndWait"
                && r["params"]["attachments"][0]["mimeType"] == "image/png"));
        }
        chat.conversation.close().await;
        services.shutdown().await;
        peer.abort();
    }
    base.shutdown().await;
    peer.abort();
    Ok(())
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn resume_uses_the_selection_under_lock_and_rejects_a_provider_race() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let fake = Arc::new(crate::support::Fake::default());
    let services = Arc::new(Services::offline(
        dir.path(),
        dir.path(),
        crate::support::models()?,
        fake.clone(),
        1,
    ));
    let peer = services.add_github_fixture().await?;
    let source = Source::ChatGpt;
    let catalog = services.ready(source).unwrap();
    let old = catalog.choose(None, None, None)?;
    let new = catalog.choose(Some("gpt-test"), None, None)?;
    let other = services
        .ready(Source::Copilot)
        .unwrap()
        .choose(None, None, None)?;
    let terminal = Arc::new(Terminal::default());
    let mut options = Options {
        prompt: Some("offline".into()),
        ..Default::default()
    };
    let record = services.new_record(source, &old)?;
    options.resume = Some(record.id.clone());
    record.save(dir.path())?;
    let load = || Record::load(dir.path(), &record.id, &record.account);
    let switch = |source, profile: &Profile| -> Result<()> {
        let mut c = Conversation::open(
            services.clone(),
            load()?,
            controls(&terminal, Default::default()),
        )?;
        c.select(source, profile)
    };
    let stale = load()?;
    switch(source, &new)?;
    let selected = options
        .open_chat(&services, source, Some(stale), terminal.clone())?
        .conversation
        .selected()?;
    let stale = load()?;
    switch(Source::Copilot, &other)?;
    let rejected = options
        .open_chat(&services, source, Some(stale), terminal.clone())
        .is_err();
    assert_eq!(
        (selected.1.selected.model.as_str(), rejected),
        ("gpt-test", true)
    );
    assert_eq!(load()?.provider, "copilot");
    switch(source, &new)?;
    options.model = Some(old.selected.model.clone());
    let explicit = options.open_chat(&services, source, Some(load()?), terminal)?;
    assert_eq!(explicit.conversation.selected()?, (source, old));
    assert!(fake.log.lock().is_empty());
    services.shutdown().await;
    peer.abort();
    Ok(())
}

#[cfg(all(test, windows))]
#[test]
fn reopening_without_activity_does_not_change_the_latest_usage_session() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let services = Arc::new(Services::offline(
        dir.path(),
        dir.path(),
        crate::support::models()?,
        Arc::new(crate::support::Fake::default()),
        1,
    ));
    let source = Source::ChatGpt;
    let profile = services.ready(source).unwrap().choose(None, None, None)?;
    let mut a = services.new_record(source, &profile)?;
    let mut b = services.new_record(source, &profile)?;
    a.record(1, &[]);
    b.record(1, &[]);
    b.updated = a.updated;
    let file = |r: &Record| dir.path().join("sessions").join(format!("{}.bin", r.id));
    let time = std::time::SystemTime::now() - std::time::Duration::from_secs(5);
    a.save(dir.path())?;
    std::fs::File::options()
        .write(true)
        .open(file(&a))?
        .set_modified(time)?;
    b.save(dir.path())?;
    std::fs::File::options()
        .write(true)
        .open(file(&b))?
        .set_modified(time + std::time::Duration::from_secs(1))?;
    let latest = || storage::latest(dir.path(), &a.account).map(|row| row.unwrap().id);
    assert_eq!(latest()?, b.id);
    drop(Options::default().open_chat(
        &services,
        source,
        Some(a.clone()),
        Arc::new(Terminal::default()),
    )?);
    assert_eq!(latest()?, b.id);
    let mut active = a.clone();
    active.record(1, &[]);
    active.updated = b.updated + 1;
    active.save(dir.path())?;
    assert_eq!(latest()?, a.id);
    Ok(())
}

pub fn show_models(models: &[Model]) {
    for m in models {
        println!("{}  ·  {}", m.slug, display(&m.name));
        println!(
            "  窗口 {} / {}{} · 思考 auto {} · {}{}",
            m.window,
            m.max_window,
            if m.inferred_window {
                "（保守估算）"
            } else {
                ""
            },
            m.efforts.join(" "),
            if m.tools {
                "工具"
            } else {
                "不可用于工具"
            },
            if m.vision { "、图片" } else { "" }
        );
    }
}
fn session_line(r: &Record) -> String {
    if r.provider == Source::Copilot.id() {
        return format!(
            "{}  ·  GitHub Copilot  ·  {}  ·  {}  ·  {} 轮\n  {}",
            r.id,
            display(r.github_model.as_deref().unwrap_or("未选择模型")),
            display(r.github_effort.as_deref().unwrap_or("auto")),
            r.github_turns,
            display(&r.cwd.display().to_string())
        );
    }
    format!(
        "{}  ·  {}  ·  {}  ·  {}  ·  {} 次请求\n  {}",
        r.id,
        r.selection.model,
        r.selection.context,
        r.selection.effort,
        r.requests,
        display(&r.cwd.display().to_string())
    )
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn sessions_list_shows_the_active_subscription_not_the_origin_model() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let service = Services::offline(
        dir.path(),
        dir.path(),
        crate::support::models()?,
        Arc::new(crate::support::Fake::default()),
        1,
    );
    let peer = service.add_github_fixture().await?;
    let a = service
        .ready(Source::ChatGpt)
        .unwrap()
        .choose(None, Some("272k"), Some("low"))?;
    let b = service
        .ready(Source::Copilot)
        .unwrap()
        .choose(None, None, None)?;
    let mut record = service.new_record(Source::ChatGpt, &a)?;
    record.requests = 7;
    record.github_turns = 2;
    let original = session_line(&record);
    assert!(
        original.contains(&a.selected.model)
            && original.contains("272000")
            && original.contains("low")
    );
    service.select(&mut record, Source::Copilot, &b)?;
    record.save(dir.path())?;
    let saved = storage::list(dir.path(), &record.account)?.remove(0);
    let text = session_line(&saved);
    assert_eq!(
        storage::list_map(dir.path(), &record.account, |r| session_line(&r))?,
        std::slice::from_ref(&text)
    );
    assert!(
        text.contains(&b.selected.model) && text.contains("Copilot"),
        "{text}"
    );
    assert!(!text.contains(&a.selected.model) && !text.contains("272000") && !text.contains("low"));
    assert!(text.contains("2 轮") && !text.contains("7 次请求"));
    assert!(storage::list(dir.path(), record.github_account.as_ref().unwrap())?.is_empty());
    service.shutdown().await;
    peer.abort();
    Ok(())
}

pub fn show_sessions(root: &Path, account: &str) -> Result<()> {
    let sessions = storage::list_map(root, account, |r| session_line(&r))?;
    if sessions.is_empty() {
        println!("当前账号还没有订阅会话。");
    }
    for line in sessions {
        println!("{line}");
    }
    Ok(())
}
pub fn show_usage(root: &Path, account: &str, id: Option<&str>) -> Result<()> {
    let record = match id {
        Some(id) => Record::load(root, id, account)?,
        None => storage::latest(root, account)?.context("没有可查看的订阅会话")?,
    };
    println!("{}", usage(&record));
    Ok(())
}
pub fn cache(r: &Record) -> String {
    let mut lines = vec!["会话缓存 · 按上游实际报告的输入令牌统计".to_string()];
    if let Some(report) = r.last_reports.iter().rfind(|report| report.incomplete) {
        lines.push(format!(
            "ChatGPT 最近未完成请求 · {}",
            report.tokens.cache_line()
        ));
    }
    for (source, label, last, total) in [
        ("ChatGPT", "最近完成", &r.last, &r.total),
        (
            "GitHub Copilot",
            "最近请求",
            &r.github_last,
            &r.github_total,
        ),
    ] {
        if let Some(last) = last {
            lines.push(format!("{source} {label} · {}", last.tokens.cache_line()));
            lines.push(last.prefix.clone());
        }
        if let Some(t) = total {
            lines.push(format!("{source} 累计 · {}", t.cache_line()));
        }
    }
    if lines.len() == 1 {
        lines.push("本会话暂无上游统计。".to_owned());
    }
    lines.push("写入和读取均包含在输入中。写入为 0 也可能在下次命中。".to_owned());
    lines.join("\n")
}
#[test]
fn usage_distinguishes_a_single_incomplete_call_from_last_success() -> Result<()> {
    use crate::metrics::{Report, Tokens};
    let p = crate::support::models()?[0].profile("auto", "auto")?;
    let mut record = Record::new("test".into(), Default::default(), p.selected);
    let success = Report {
        prefix: "complete-prefix".into(),
        tokens: Tokens {
            input: Some(200),
            output: Some(30),
            cached: Some(150),
            ..Default::default()
        },
        ..Default::default()
    };
    record.record(1, std::slice::from_ref(&success));
    record.last_reports = vec![success];
    assert!(!usage(&record).contains("本轮请求"));
    assert!(cache(&record).contains("命中 150 / 200"));
    let partial = Report {
        incomplete: true,
        prefix: "unconfirmed-prefix".into(),
        tokens: Tokens {
            input: Some(100),
            output: Some(20),
            cached: Some(25),
            ..Default::default()
        },
        ..Default::default()
    };
    record.record(1, std::slice::from_ref(&partial));
    record.last_reports = vec![partial];
    let text = usage(&record);
    assert!(text.contains("最近完成\n输入 200 · 输出 30"));
    assert!(text.contains("输入 300 · 输出 50"));
    let detail = text.split_once("本轮请求").context("缺少本轮用量")?.1;
    assert!(detail.contains("未完成") && detail.contains("输入 100") && detail.contains("输出 20"));
    let stats = cache(&record);
    assert!(stats.contains("最近未完成请求 · 命中 25 / 100"), "{stats}");
    assert!(stats.contains("最近完成") && stats.contains("complete-prefix"));
    assert!(!stats.contains("unconfirmed-prefix"));
    assert!(stats.contains("累计 · 命中 175 / 300"));
    record.record(1, &[]);
    record.last_reports.clear();
    record.github_last = Some(Report {
        tokens: Tokens {
            input: Some(60),
            cached: Some(10),
            ..Default::default()
        },
        ..Default::default()
    });
    assert!(!cache(&record).contains("最近未完成请求"));
    assert!(cache(&record).contains("GitHub Copilot 最近请求 · 命中 10 / 60"));
    assert!(!usage(&record).contains("本轮请求"));
    assert_eq!(record.responses, 1);
    Ok(())
}

pub fn usage(r: &Record) -> String {
    let mut text = format!(
        "会话 {} · 当前 {} · 共 {} 轮\nChatGPT 套餐 · 已提交 {} 次 · 完成 {} 次",
        r.id,
        r.provider,
        r.history.visible.len(),
        r.requests,
        r.responses
    );
    if let Some(last) = &r.last {
        text.push_str(&format!("\n最近完成\n{last}"));
    }
    if let Some(total) = &r.total {
        text.push_str(&format!(
            "\n上游已报告用量合计（含未完成请求和重复历史，与当前上下文占用分开统计）\n{total}"
        ));
    }
    text.push_str(&format!("\nGitHub Copilot · {} 轮", r.github_turns));
    if let Some(total) = &r.github_total {
        text.push_str(&format!("\n{total}"));
    }
    if r.provider == "chatgpt" {
        text.push_str(&format!(
            "\n当前模型 {} · 上下文 {} · 思考 {}",
            r.selection.model, r.selection.context, r.selection.effort
        ));
    }
    if let Some(c) = &r.native_context {
        text.push_str(&format!("\n{c}"));
    } else if let Some(n) = r.confirmed_budget {
        text.push_str(&format!("\nCopilot 上报的输入预算 {n}"));
    }
    if r.last_reports.len() > 1
        || r.last_reports
            .first()
            .is_some_and(|report| report.incomplete)
    {
        text.push_str("\n\n本轮请求（按上报顺序，最近 8 次）");
        let offset = r.last_model_count.saturating_sub(r.last_reports.len());
        for (n, report) in r.last_reports.iter().enumerate() {
            text.push_str(&format!("\n\n{}", offset + n + 1));
            if report.incomplete {
                text.push_str(&format!(
                    " · 未完成 · 输入 {}",
                    report.tokens.input.map_or("—".into(), |n| n.to_string())
                ));
            }
            #[cfg(feature = "fusion-preview")]
            if let Some(stage) = &report.fusion_stage {
                text.push_str(&format!(" · {stage}"));
            }
            let hit = report
                .tokens
                .hit_rate()
                .map_or("—".to_string(), |p| format!("{p:.1}%"));
            let output = report
                .tokens
                .output
                .map_or("—".to_string(), |n| n.to_string());
            let thinking = report
                .tokens
                .reasoning
                .map_or("—".to_string(), |n| n.to_string());
            text.push_str(&format!(
                " · {:.1} 秒 · 首段 {} · 输出 {}（含推理 {}） · 缓存命中 {}",
                report.total_ms as f64 / 1000.,
                crate::metrics::ms(report.first_delta_ms),
                output,
                thinking,
                hit
            ));
            if let Some(t) = &report.transfer {
                text.push_str(&format!(" · {t}"));
            }
        }
    }
    text.push_str(&format!(
        "\n最近一轮 · {}\nChatGPT 套餐、积分和应用上限请查看 {USAGE_URL}",
        r.timing()
    ));
    text
}
pub fn controls(terminal: &Arc<Terminal>, integration: Integration) -> Controls {
    Controls {
        interactive: terminal.interactive,
        permissions: terminal.clone(),
        input: terminal
            .interactive
            .then(|| terminal.clone() as Arc<dyn copilot_sdk::handler::UserInputHandler>),
        integration,
    }
}

async fn connect(services: &Services, t: &Terminal, source: Source) -> Result<()> {
    if services.ready(source).is_some() {
        return Ok(());
    }
    let auth = services.auth.as_ref().context("本地登录功能不可用")?;
    match source {
        Source::ChatGpt => {
            if !auth.signed_in()? {
                let reuse = auth.has_legacy()?;
                let message = if reuse {
                    "已找到原应用注册。要使用同一 ChatGPT 账号和工作区在浏览器里重新登录吗？"
                } else {
                    "尚未登录 ChatGPT。现在用默认浏览器登录吗？"
                };
                if !t.confirm(message).await {
                    bail!("ChatGPT 未登录。请打开交互模式，在会话内选择 ChatGPT 登录")
                }
                auth.login(reuse).await?;
            }
        }
        Source::Copilot => {}
    }
    match services.catalog(source).await {
        Ok(_) => return Ok(()),
        Err(e) if e.is::<crate::engine::NoGitHubLogin>() => {
            if !t
                .confirm(
                    "启动原生 Agent 需要 GitHub Copilot 登录。现在登录吗？登录不会提交模型请求。",
                )
                .await
            {
                bail!("已取消 GitHub 登录")
            }
            let path = crate::native::resolve()?;
            let code =
                tokio::task::spawn_blocking(move || crate::native::run(&path, &["login".into()]))
                    .await??;
            ensure!(code == 0, "GitHub 登录未完成");
        }
        Err(e) => return Err(e),
    }
    services.catalog(source).await?;
    Ok(())
}

pub async fn run(options: Options, root: &Path, auth: Auth) -> Result<()> {
    options.validate()?;
    let cwd = std::env::current_dir()?;
    let mut services = Services::new(root, &cwd, Some(auth.clone()), options.limit);
    options.configure_catalog(&mut services);
    let services = Arc::new(services);
    let terminal = Arc::new(Terminal::new(cwd.canonicalize()?, options.allow_read));
    let result = async {
        let interactive = options.prompt.is_none();
        if interactive {
            eprintln!("\nHydraFusionCopilot  ·  终端会话\n  /provider 切换订阅  ·  /help 查看命令");
        }
        let mut provider = Source::ChatGpt;
        let mut saved = None;
        if let Some(id) = &options.resume {
            let owner = Source::parse(Record::origin(root, id)?)?;
            connect(&services, &terminal, owner).await?;
            let record = Record::load(root, id, &services.catalog(owner).await?.account)?;
            provider = Source::parse(&record.provider)?;
            saved = Some(record);
        } else if interactive && !auth.signed_in()? {
            let answer = terminal
                .ask(
                    "本次使用哪个订阅？\n  1  ChatGPT\n  2  GitHub Copilot\n  q  退出\n请选择 [1] "
                        .into(),
                )
                .await;
            match answer.as_deref() {
                Some("2" | "copilot") => provider = Source::Copilot,
                Some("" | "1" | "chatgpt") => {}
                _ => return Ok(()),
            }
        }
        connect(&services, &terminal, provider).await?;
        let mut chat = options.open_chat(&services, provider, saved, terminal)?;
        chat.banner()?;
        let r = if let Some(prompt) = &options.prompt {
            chat.send(TurnInput::parse(prompt, prompt)?).await
        } else {
            chat.interact().await
        };
        chat.conversation.close().await;
        r
    }
    .await;
    services.shutdown().await;
    result
}
