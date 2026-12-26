//! Both subscriptions use the official Copilot session and agent loop.
use crate::catalog::Profile;
use anyhow::{Context, Result, ensure};
use copilot_sdk::{
    Client, CreateSessionOptions, InfiniteSessionConfig, ResumeSessionOptions, SessionId,
    ToolSearchConfig,
    handler::{PermissionHandler, UserInputHandler},
    session::Session,
};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
/// A single stable SDK append is shared by create and resume. Do not rewrite
/// previous turns or add a new message to the cache prefix for every tool.
pub(crate) const PUBLIC_PROGRESS: &str = "默认用简体中文展示面向用户的进度、公开摘要和标题，用户指定其他语言时遵从用户。长任务简短说明关键进展，只给可核实的工作摘要，不展示私有推理。根据用户要求判断完成条件，做与任务相称的验证。复用已有验证结果，只有发现具体问题或相关内容发生变化才重复检查。视觉验证优先选有代表性的视图，按需查看细节。满足要求后直接用普通文本给出最终结果和未验证事项，不为可选的美化或优化继续修改。";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Copilot,
    Plan,
}

#[derive(Clone, Default, Debug)]
pub struct Integration {
    pub mcp: Option<PathBuf>,
    pub skills: Vec<PathBuf>,
    pub agents: Vec<PathBuf>,
    pub agent: Option<String>,
    pub available_tools: Option<Vec<String>>,
}
#[derive(Clone)]
pub struct Controls {
    pub interactive: bool,
    pub permissions: Arc<dyn PermissionHandler>,
    pub input: Option<Arc<dyn UserInputHandler>>,
    pub integration: Integration,
}
// Runtime 1.0.129 can discover a directory yet return an empty session
// agent list when ambient discovery is off. Follow the SDK integration
// test for explicit definitions. Leave Markdown parsing to the runtime.
async fn explicit_agents(
    client: &Client,
    cfg: &Integration,
) -> Result<Vec<copilot_sdk::CustomAgentConfig>> {
    let roots = cfg
        .agents
        .iter()
        .map(|path| {
            ensure!(
                path.is_absolute() && crate::permission::local_disk(path) && path.is_dir(),
                "代理目录必须是本地目录"
            );
            Ok(path.canonicalize()?)
        })
        .collect::<Result<Vec<_>>>()?;
    let discovered = client
        .rpc()
        .agents()
        .discover(serde_json::from_value(json!({
            "agentDirectories":cfg.agents,"projectPaths":[],"excludeHostAgents":true
        }))?)
        .await
        .context("Copilot 无法发现指定目录的代理")?;
    let mut defs = Vec::new();
    for info in discovered.agents {
        let Some(path) = info.path.as_deref().map(Path::new) else {
            continue;
        };
        if !path.is_absolute() || !crate::permission::local_disk(path) {
            continue;
        }
        let path = path.canonicalize()?;
        if !roots.iter().any(|p| path.starts_with(p)) {
            continue;
        }
        ensure!(
            path.is_file() && path.metadata()?.len() <= 1_048_576,
            "代理文件过大或无效"
        );
        let markdown = std::fs::read_to_string(&path)?;
        let parsed = client
            .call("agents.parseMarkdown", Some(json!({"markdown":markdown})))
            .await
            .context("Copilot 无法解析本地代理")?;
        ensure!(parsed["kind"] == "success", "Copilot 拒绝了代理定义");
        let mut value = parsed["agent"].clone();
        ensure!(value.is_object(), "Copilot 没有返回代理定义");
        value["name"] = json!(info.name);
        if info.user_invocable == Some(false) {
            ensure!(
                cfg.agent.as_deref() != Some(&info.name),
                "此代理不允许手动选择"
            );
        }
        if info.disable_model_invocation == Some(true) {
            value["infer"] = false.into();
        }
        defs.push(serde_json::from_value(value).context("Copilot 返回了不兼容的代理定义")?);
    }
    Ok(defs)
}
impl Controls {
    pub async fn open(
        &self,
        client: &Client,
        cwd: &Path,
        id: &str,
        p: &Profile,
        mode: Mode,
        resume: bool,
    ) -> Result<Session> {
        let model = p.selected.model.as_str();
        #[cfg(feature = "fusion-preview")]
        let fusion = (mode == Mode::Plan)
            .then(|| crate::fusion::tier(model))
            .flatten();
        #[cfg(feature = "fusion-preview")]
        let model = if fusion.is_some() { "fusion" } else { model };
        let mut options = CreateSessionOptions::default()
            .with_session_id(SessionId::new(id))
            .with_working_directory(cwd)
            .with_model(model)
            .with_enable_config_discovery(false)
            .with_system_message(
                copilot_sdk::types::SystemMessageConfig::new()
                    .with_mode("append")
                    .with_content(PUBLIC_PROGRESS),
            )
            .with_events(|e| e.with_streaming(true))
            .with_permissions(|s| s.with_on_request(self.permissions.clone()));
        options.inference.reasoning_effort = p.effort.clone();
        // Let Copilot choose its compaction thresholds on create and resume.
        options.state = options
            .state
            .with_infinite_sessions(InfiniteSessionConfig::new().with_enabled(true));
        options.github = options
            .github
            .with_telemetry_enabled(false)
            .with_interactive_user(self.interactive);
        if mode == Mode::Plan {
            let capi =
                copilot_sdk::CapiSessionOptions::new().with_enable_web_socket_responses(false);
            #[cfg(feature = "fusion-preview")]
            let capi = match fusion {
                Some(tier) => capi.with_fusion_tier(tier),
                None => capi,
            };
            options.github = options.github.with_capi(capi);
            options.tools = options
                .tools
                .with_search(ToolSearchConfig::new().with_enabled(false));
            options.state = options.state.with_enable_cross_session_store(false);
            options.inference.capabilities = Some(serde_json::from_value(json!({"limits":{
                "max_context_window_tokens":p.selected.context,"max_prompt_tokens":p.prompt(),"max_output_tokens":p.output}}))?);
        }
        if let Some(handler) = &self.input {
            options.interaction = options
                .interaction
                .with_on_user_input_request(handler.clone());
        }
        if let Some(tools) = &self.integration.available_tools {
            options.tools = options.tools.with_available_tools(tools.clone());
        }
        if let Some(path) = &self.integration.mcp {
            let bytes = std::fs::read(path).context("无法读取 MCP 配置")?;
            let mut config: serde_json::Value =
                serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))
                    .map_err(|_| anyhow::anyhow!("MCP 配置不是有效的 JSON"))?;
            let servers = config
                .as_object_mut()
                .and_then(|m| m.remove("mcpServers"))
                .unwrap_or(config);
            options.mcp =
                options
                    .mcp
                    .with_servers(serde_json::from_value(servers).map_err(|_| {
                        anyhow::anyhow!("MCP 配置需要符合 Copilot SDK 的 mcpServers 格式")
                    })?);
        }
        options.skills = options
            .skills
            .with_directories(self.integration.skills.clone());
        if !self.integration.agents.is_empty() {
            options.agents = options
                .agents
                .with_local_discovery_only(true)
                .with_definitions(explicit_agents(client, &self.integration).await?);
        }
        if let Some(name) = &self.integration.agent {
            options.agents = options.agents.with_selected(name);
        }
        let result = if resume {
            let mut r = ResumeSessionOptions::new(SessionId::new(id))
                .with_working_directory(cwd)
                .with_model(model)
                .with_enable_config_discovery(false);
            r.inference = options.inference;
            r.system_message = options.system_message;
            r.permissions = options.permissions;
            r.interaction = options.interaction;
            r.github = options.github;
            r.tools = options.tools;
            r.events = options.events;
            r.state = options.state;
            r.mcp = options.mcp;
            r.skills = options.skills;
            r.agents = options.agents;
            client.resume_session(r).await
        } else {
            client.create_session(options).await
        };
        let session = result.map_err(|e| {
            let msg = e.to_string().to_ascii_lowercase();
            if e.is_transport_failure() {
                anyhow::anyhow!("Copilot Runtime 连接中断，无法建立会话")
            } else if p.effort.is_some() && (msg.contains("reasoning") || msg.contains("effort")) {
                anyhow::anyhow!("当前 Copilot 模型不接受这个思考档位，请选择自动")
            } else {
                anyhow::anyhow!("无法建立 Copilot 会话，请检查模型和本地 Runtime 状态")
            }
        })?;
        ensure!(session.id().as_str() == id, "会话标识发生变化，拒绝发送");
        Ok(session)
    }
}
