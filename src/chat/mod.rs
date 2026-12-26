//! Terminal and script entry points. One explicit subscription per turn,
//! selected at startup or inside a running conversation.
mod console;

use crate::{
    agent::{Controls, Integration},
    auth::Auth,
    catalog::Model,
    engine::{Conversation, Services, Source},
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
pub fn show_sessions(root: &Path, account: &str) -> Result<()> {
    let sessions = storage::list(root, account)?;
    if sessions.is_empty() {
        println!("当前账号还没有订阅会话。");
    }
    for r in sessions {
        println!(
            "{}  ·  {}  ·  {}  ·  {}  ·  {} 次请求\n  {}",
            r.id,
            r.selection.model,
            r.selection.context,
            r.selection.effort,
            r.requests,
            display(&r.cwd.display().to_string())
        );
    }
    Ok(())
}
pub fn show_usage(root: &Path, account: &str, id: Option<&str>) -> Result<()> {
    let record = match id {
        Some(id) => Record::load(root, id, account)?,
        None => storage::list(root, account)?
            .into_iter()
            .next()
            .context("没有可查看的订阅会话")?,
    };
    println!("{}", usage(&record));
    Ok(())
}
pub fn cache(r: &Record) -> String {
    let mut lines = vec!["会话缓存 · 按上游实际报告的输入令牌统计".to_string()];
    for (source, last, total) in [
        ("ChatGPT", &r.last, &r.total),
        ("GitHub Copilot", &r.github_last, &r.github_total),
    ] {
        if let Some(last) = last {
            lines.push(format!("{source} 最近请求 · {}", last.tokens.cache_line()));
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
            "\n已完成请求合计（输入含重复历史，与当前上下文占用分开统计）\n{total}"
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
    if r.last_reports.len() > 1 {
        text.push_str("\n\n本轮请求（按完成顺序，最近 8 次）");
        let offset = r.last_model_count.saturating_sub(r.last_reports.len());
        for (n, report) in r.last_reports.iter().enumerate() {
            text.push_str(&format!("\n\n{}", offset + n + 1));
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
    services.filter = options.pool.clone();
    services.vision = !options.images.is_empty();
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
        let catalog = services.catalog(provider).await?;
        let prev = saved
            .as_ref()
            .map(|r| services.selected(r).map(|v| v.1))
            .transpose()?;
        let context = prev.as_ref().map(|p| p.selected.context.to_string());
        let profile = catalog.choose(
            options
                .model
                .as_deref()
                .or_else(|| prev.as_ref().map(|p| p.selected.model.as_str())),
            options.context.as_deref().or(context.as_deref()),
            options
                .effort
                .as_deref()
                .or_else(|| prev.as_ref().map(|p| p.selected.effort.as_str())),
        )?;
        let record = match saved {
            Some(r) => r,
            None => services.new_record(provider, &profile)?,
        };
        let mut attachments = vec![];
        for path in &options.images {
            console::attach(&mut attachments, path, &profile)?;
        }
        let mut conversation = Conversation::open(
            services.clone(),
            record,
            controls(&terminal, options.integration()?),
        )?;
        conversation.select(provider, &profile)?;
        let mut chat = console::Chat {
            conversation,
            terminal,
            attachments,
        };
        chat.banner()?;
        let r = if let Some(prompt) = &options.prompt {
            chat.send(prompt).await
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
