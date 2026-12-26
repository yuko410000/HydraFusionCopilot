//! Shared engine for terminal and Agent Host. Login is always a separate,
//! user-initiated interaction. Catalog lookups never submit prompts.
#[cfg(test)]
mod native_test;
mod run;
#[cfg(test)]
mod switch_tests;
use crate::{
    adapter::Adapter,
    auth::Auth,
    catalog::{self, Model, Profile, Selection},
    plan::Plan,
    router::Router,
    runtime,
    storage::Record,
    wire::digest,
};
use anyhow::{Context, Result, bail, ensure};
use copilot_sdk::Client;
pub use run::Conversation;
pub(crate) use run::TurnInput;
#[cfg(test)]
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::OnceCell;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Source {
    ChatGpt,
    Copilot,
}
impl Source {
    pub fn id(self) -> &'static str {
        match self {
            Self::ChatGpt => "chatgpt",
            Self::Copilot => "copilot",
        }
    }
    pub fn title(self) -> &'static str {
        match self {
            Self::ChatGpt => "ChatGPT",
            Self::Copilot => "GitHub Copilot",
        }
    }
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "chatgpt" => Ok(Self::ChatGpt),
            "copilot" => Ok(Self::Copilot),
            _ => bail!("请选择 chatgpt 或 copilot"),
        }
    }
}

pub struct Catalog {
    pub account: String,
    pub models: Vec<Model>,
}
impl Catalog {
    pub fn choose(
        &self,
        model: Option<&str>,
        context: Option<&str>,
        effort: Option<&str>,
    ) -> Result<Profile> {
        let m = match model {
            Some(id) => catalog::find(&self.models, id)?,
            None => self.models.first().context("当前订阅没有可用模型")?,
        };
        m.profile(context.unwrap_or("auto"), effort.unwrap_or("auto"))
    }
}
pub struct Services {
    pub root: PathBuf,
    pub cwd: PathBuf,
    pub auth: Option<Auth>,
    pub limit: Option<usize>,
    pub filter: Vec<String>,
    pub vision: bool,
    plans: OnceCell<(Catalog, Arc<Router>)>,
    plan_agent: OnceCell<PlanAgent>,

    github: OnceCell<(Catalog, Client)>,
}
struct PlanAgent {
    catalog: Catalog,
    client: Client,
    adapter: Arc<Adapter>,
}

impl Services {
    pub fn new(
        root: &Path,
        cwd: &Path,
        auth: Option<Auth>,
        limit: impl Into<Option<usize>>,
    ) -> Self {
        Self {
            root: root.into(),
            cwd: cwd.into(),
            auth,
            limit: limit.into(),
            filter: vec![],
            vision: false,
            plans: OnceCell::new(),
            plan_agent: OnceCell::new(),

            github: OnceCell::new(),
        }
    }
    #[cfg(test)]
    pub(crate) fn offline(
        root: &Path,
        cwd: &Path,
        models: Vec<Model>,
        source: Arc<dyn crate::router::Inference>,
        limit: usize,
    ) -> Self {
        let mut s = Self::new(root, cwd, None, limit);
        let account = digest("isolated-offline-tests");
        let router = Router::new(&account, Some(source), limit);
        s.plans = OnceCell::new_with(Some((Catalog { account, models }, Arc::new(router))));

        s
    }
    pub fn ready(&self, source: Source) -> Option<&Catalog> {
        match source {
            Source::ChatGpt => self.plans.get().map(|(c, _)| c),
            Source::Copilot => self.github.get().map(|(c, _)| c),
        }
    }
    #[cfg(all(test, windows))]
    pub(crate) fn plan_slot(&self) -> &OnceCell<(Catalog, Arc<Router>)> {
        &self.plans
    }
    pub fn router(&self) -> Option<&Router> {
        self.plans.get().map(|(_, r)| r.as_ref())
    }
    async fn plan_runtime(&self) -> Result<&PlanAgent> {
        self.plan_agent
            .get_or_try_init(|| async {
                let adapter = Arc::new(Adapter::default());
                let client = runtime::agent(None, &self.cwd, adapter.clone()).await?;
                match native_catalog(&client).await {
                    Ok(catalog) => Ok(PlanAgent {
                        catalog,
                        client,
                        adapter,
                    }),
                    Err(e) => {
                        let _ = client.stop().await;
                        Err(e)
                    }
                }
            })
            .await
    }
    async fn agent(&self, model: &str) -> Result<&PlanAgent> {
        let agent = self.plan_runtime().await?;
        #[cfg(feature = "fusion-preview")]
        if crate::fusion::tier(model).is_some()
            && self
                .ready(Source::ChatGpt)
                .is_some_and(|catalog| catalog.models.iter().any(|m| m.slug == model))
        {
            return Ok(agent);
        }
        ensure!(
            agent.catalog.models.iter().any(|m| m.slug == model),
            "当前 Copilot Runtime 不支持此订阅模型，未切换到其他模型"
        );
        Ok(agent)
    }
    pub(crate) fn filter_plan_models(
        &self,
        models: &mut Vec<Model>,
        native: &[Model],
    ) -> Result<()> {
        models.retain_mut(|m| {
            let Some(native) = native.iter().find(|other| other.slug == m.slug) else {
                return false;
            };
            m.vision &= native.vision;
            m.efforts.retain(|e| native.efforts.contains(e));
            true
        });
        for id in &self.filter {
            catalog::find(models, id)?;
        }
        models.retain(|m| {
            m.tools
                && (!self.vision || m.vision)
                && (self.filter.is_empty() || self.filter.contains(&m.slug))
        });
        ensure!(
            !models.is_empty(),
            "ChatGPT 订阅和 Copilot Runtime 没有满足当前要求的共同模型"
        );
        Ok(())
    }
    pub async fn catalog(&self, source: Source) -> Result<&Catalog> {
        match source {
            Source::ChatGpt => {
                let r = self
                    .plans
                    .get_or_try_init(|| async {
                        let auth = self.auth.as_ref().context("ChatGPT 尚未登录")?;
                        let plan = Arc::new(Plan::new(auth.clone(), crate::auth::client()?)?);
                        let account = plan.account().to_string();
                        let (mut models, agent) =
                            tokio::try_join!(plan.models(), self.plan_runtime())?;
                        self.filter_plan_models(&mut models, &agent.catalog.models)?;
                        #[cfg(feature = "fusion-preview")]
                        if self.filter.is_empty()
                            && !self.vision
                            && let Ok(metadata) = agent.client.rpc().models().list().await
                            && let Ok(auto) = serde_json::to_value(metadata.auto)
                        {
                            crate::fusion::advertise(&mut models, &auto);
                        }
                        let router = Router::new(&account, Some(plan), self.limit);
                        Ok::<_, anyhow::Error>((Catalog { account, models }, Arc::new(router)))
                    })
                    .await?;
                Ok(&r.0)
            }
            Source::Copilot => {
                let r = self
                    .github
                    .get_or_try_init(|| async {
                        let client = runtime::github(&self.cwd).await?;
                        match native_catalog(&client).await {
                            Ok(c) => Ok((c, client)),
                            Err(e) => {
                                let _ = client.stop().await;
                                Err(e)
                            }
                        }
                    })
                    .await?;
                Ok(&r.0)
            }
        }
    }
    pub async fn shutdown(&self) {
        if let Some(native) = self.plan_agent.get() {
            #[cfg(test)]
            {
                let ids = native
                    .adapter
                    .test_sessions
                    .lock()
                    .drain()
                    .collect::<Vec<_>>();
                for id in ids {
                    native
                        .client
                        .delete_session(&copilot_sdk::SessionId::new(id))
                        .await
                        .expect("clean up signed-in fixture");
                }
            }
            let _ = native.client.stop().await;
        }
        if let Some((_, c)) = self.github.get() {
            let _ = c.stop().await;
        }
    }
    pub fn records(&self) -> Result<Vec<Record>> {
        let mut out = vec![];
        for source in [Source::ChatGpt, Source::Copilot] {
            if let Some(c) = self.ready(source) {
                out.extend(crate::storage::list(&self.root, &c.account)?);
            }
        }
        out.sort_by_key(|r| std::cmp::Reverse(r.updated));
        Ok(out)
    }
    pub(crate) fn owner(&self, r: &Record) -> Result<(Source, &Catalog)> {
        let provider = Source::parse(&r.provider)?;
        let cat = self.ready(provider).context("所选订阅未连接，请先登录")?;
        let account = match provider {
            Source::ChatGpt => &r.plan_account,
            Source::Copilot => &r.github_account,
        };
        ensure!(
            account.as_ref() == Some(&cat.account),
            "{} 账号已改变，不能跨账号恢复",
            provider.title()
        );
        Ok((provider, cat))
    }
    pub fn selected(&self, r: &Record) -> Result<(Source, Profile)> {
        let (provider, cat) = self.owner(r)?;
        let s = if provider == Source::ChatGpt {
            r.selection.clone()
        } else {
            let model = r.github_model.clone().context("GitHub 模型未选择")?;
            Selection {
                context: catalog::find(&cat.models, &model)?.window,
                model,
                effort: r.github_effort.clone().unwrap_or_else(|| "auto".into()),
            }
        };
        let p = cat.choose(
            Some(&s.model),
            Some(&s.context.to_string()),
            Some(&s.effort),
        )?;
        Ok((provider, p))
    }
    pub fn select(&self, r: &mut Record, source: Source, profile: &Profile) -> Result<()> {
        let cat = self.ready(source).context("订阅尚未就绪")?;
        let m = catalog::find(&cat.models, &profile.selected.model)?;
        ensure!(
            m.profile(
                &profile.selected.context.to_string(),
                &profile.selected.effort
            )? == *profile,
            "当前模型能力已改变，请重新选择"
        );
        let existing = match source {
            Source::ChatGpt => &mut r.plan_account,
            Source::Copilot => &mut r.github_account,
        };
        ensure!(
            existing.as_ref().is_none_or(|id| id == &cat.account),
            "此会话已绑定不同账号，无法发送历史"
        );
        if source == Source::Copilot {
            ensure!(
                profile.selected.context == m.window,
                "GitHub 模式由官方 Copilot 管理上下文"
            );
            r.github_model = Some(m.slug.clone());
            r.github_effort = Some(profile.selected.effort.clone());
        } else {
            r.selection = profile.selected.clone();
        }
        *existing = Some(cat.account.clone());
        r.provider = source.id().into();
        r.history.interrupted_tool_session = None;
        r.confirmed_budget = None;
        r.native_context = None;
        r.native_usage = None;
        Ok(())
    }
    pub fn new_record(&self, provider: Source, p: &Profile) -> Result<Record> {
        let cat = self.ready(provider).context("订阅尚未就绪")?;
        let mut r = Record::new(cat.account.clone(), self.cwd.clone(), p.selected.clone());
        self.select(&mut r, provider, p)?;
        Ok(r)
    }
}

#[derive(Debug)]
pub(crate) struct NoGitHubLogin;
impl std::fmt::Display for NoGitHubLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GitHub Copilot 尚未登录，启动原生 Agent 需要先完成 /login copilot")
    }
}
impl std::error::Error for NoGitHubLogin {}
async fn github_identity(client: &Client) -> Result<String> {
    let status = client
        .get_auth_status()
        .await
        .context("无法读取 Copilot 登录状态")?;
    if !status.is_authenticated {
        return Err(NoGitHubLogin.into());
    }
    ensure!(
        status.auth_type.as_deref() != Some("api-key"),
        "需要使用 GitHub Copilot 订阅登录"
    );
    let login = status
        .login
        .filter(|id| !id.is_empty())
        .context("无法确认 GitHub 用户名，请在原版 Copilot 中检查登录")?;
    Ok(digest(format!(
        "github\0{}\0{}",
        status.host.unwrap_or_default(),
        login.to_ascii_lowercase()
    )))
}

async fn native_catalog(client: &Client) -> Result<Catalog> {
    let account = github_identity(client).await?;
    let native = client
        .list_models()
        .await
        .context("无法获取 GitHub Copilot 模型目录")?;
    let mut models = vec![];
    for m in native {
        if m.utility == Some(true) || m.custom_model.is_some() || m.id.is_empty() {
            continue;
        }
        let v = serde_json::to_value(&m)?;
        if !v["policy"].is_null() && v["policy"]["state"] != "enabled" {
            continue;
        }
        if !v["provider"].is_null()
            && !matches!(
                v["provider"]["type"].as_str(),
                Some("copilot" | "capi") | None
            )
        {
            continue;
        }
        let limits = &v["capabilities"]["limits"];
        let read = |k: &str| {
            limits[k]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v > 0)
        };
        let supports = &v["capabilities"]["supports"];
        let max_output = read("max_output_tokens");
        let window = read("max_context_window_tokens").or_else(|| {
            read("max_prompt_tokens").map(|p| p.saturating_add(max_output.unwrap_or(0)))
        });
        if m.capabilities.supports.as_ref().and_then(|s| s.tool_calls) == Some(false) {
            continue;
        }
        let vision = supports["vision"] == true;
        models.push(Model {
            slug: m.id,
            name: m.name,
            window: window.unwrap_or(128000),
            max_window: window.unwrap_or(128000),
            inferred_window: window.is_none(),
            max_output,
            efforts: m.supported_reasoning_efforts.unwrap_or_default(),
            supports_summary: false,
            supports_verbosity: false,
            supports_fast: false,
            tools: true,
            vision,
        });
    }
    ensure!(!models.is_empty(), "GitHub Copilot 没有返回可用的模型");
    Ok(Catalog { account, models })
}
