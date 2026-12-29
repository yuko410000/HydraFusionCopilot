//! 保留 VS Code 的 Copilot 会话，只接管模型目录和 SDK 的推理回调。
mod bridge;
mod fusion_proxy;
mod identity;
mod inference;
mod models;
mod picker;
#[cfg(test)]
mod tests;

pub use fusion_proxy::{FusionProxyCommand, configure_fusion_proxy};
pub use identity::{IdentityCommand, configure_identity};

use crate::{
    auth::{self, Auth},
    catalog::{self, Model},
    plan::Plan,
    router::Router,
    runtime, storage,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{env, ffi::OsString, fs, path::Path, process::Stdio, sync::Arc, time::Duration};
use tokio::{io, process::Command};
use zeroize::Zeroizing;

// 兼容旧版的账号和目录快照，不再使用其中的端口或密钥。
const CONFIG: &str = "vscode/endpoint.bin";

#[derive(Serialize, Deserialize)]
struct Config {
    account: String,
    identity: String,
    models: Vec<Model>,
    limit: Option<usize>,
}

fn subscription_models(mut models: Vec<Model>, pool: &[String]) -> Result<Vec<Model>> {
    models.retain(|m| m.tools && models::is_gpt(&m.slug));
    for id in pool {
        catalog::find(&models, id)?;
    }
    models.retain(|m| pool.is_empty() || pool.contains(&m.slug));
    ensure!(!models.is_empty(), "ChatGPT 订阅没有支持工具的 GPT 模型");
    Ok(models)
}

impl Config {
    fn save(&self, root: &Path) -> Result<()> {
        let plain = Zeroizing::new(serde_json::to_vec(self)?);
        storage::atomic(&root.join(CONFIG), &storage::protect(&plain, true)?)
    }

    fn load(root: &Path) -> Result<Self> {
        let data =
            fs::read(root.join(CONFIG)).context("请先运行 HydraFusionCopilot vscode setup")?;
        let plain = storage::protect(&data, false)?;
        let mut config: Self = serde_json::from_slice(&plain).context("本机模型配置格式无效")?;
        config.models = subscription_models(config.models, &[])?;
        ensure!(
            !config.identity.is_empty() && config.limit != Some(0),
            "本机模型配置损坏，请重新运行 vscode setup"
        );
        Ok(config)
    }
}

pub async fn setup(
    root: &Path,
    account: &str,
    auth: Auth,
    pool: &[String],
    limit: Option<usize>,
) -> Result<()> {
    ensure!(limit != Some(0), "--limit 必须大于 0");
    runtime::verify_runtime(&runtime::runtime_path()?)?;
    let _lock = storage::lock(&root.join("vscode/endpoint.lock"))?;
    if !auth.signed_in()? {
        auth.login(false).await?;
    }
    let plan = Plan::new(auth, auth::client()?)?;
    let config = Config {
        account: account.into(),
        identity: plan.account().into(),
        models: subscription_models(plan.models().await?, pool)?,
        limit,
    };
    let settings = json!({"chat.agentHost.copilot.runtimePath": env::current_exe()?});
    config.save(root)?;
    println!(
        "将下列设置合并到 VS Code 用户 settings.json：\n{}",
        serde_json::to_string_pretty(&settings)?
    );
    #[cfg(target_os = "linux")]
    println!(
        "如果使用 WSL / SSH 远程 Agent Host，改在对应会话的 Open Host Settings 中合并下列根配置（不是 Remote Settings）：\n{}",
        serde_json::to_string_pretty(&json!({"runtimePath": env::current_exe()?}))?
    );
    println!("如已配置旧版 HydraFusionCopilot 自定义模型组，请删除该组及其本机密钥。");
    println!(
        "在 Agents 的 Copilot 栏选择原生 GPT。只显示双方都支持的 GPT，推理仅用 ChatGPT 订阅。"
    );
    println!("本次订阅目录：");
    for model in config.models {
        println!(
            "  {} · {} · {}",
            model.slug,
            model
                .windows()
                .into_iter()
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join(" / "),
            if model.supports_fast {
                "Standard / Fast"
            } else {
                "Standard"
            }
        );
    }
    Ok(())
}

pub async fn launch(args: &[OsString]) -> Result<i32> {
    let path = runtime::runtime_path()?;
    runtime::verify_runtime(&path)?;
    let root = storage::home()?;
    let config = Config::load(&root)?;
    let net = auth::client()?;
    let auth = Auth::new(&root, &config.account, net.clone())?;
    let plan = Plan::for_account(auth, net, config.identity.clone());
    let router = Router::new(&config.identity, Some(Arc::new(plan)), config.limit);
    let models = models::Catalog(config.models.into());
    let mut handler = inference::Handler::new(models, Arc::new(router));
    handler.fusion_proxy = Some(fusion_proxy::FusionProxy::new(root.clone()));
    handler.identity_path = Some(identity::path(&root));
    handler.picker = Arc::new(picker::Picker::persistent(
        root.join("vscode")
            .join("picker")
            .join(crate::wire::digest(&config.identity)),
    ));
    let mut runtime = Command::new(path)
        .args(args)
        // SDK 按完整 HTTP 请求分流，ChatGPT 侧仍由 Codex 选择 WSS 或 HTTPS。
        .env("COPILOT_CLI_DISABLE_WEBSOCKET_RESPONSES", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("无法启动 Copilot Runtime")?;
    let relay = bridge::run(
        io::stdin(),
        io::stdout(),
        runtime.stdout.take().context("缺少 Runtime 输出管道")?,
        runtime.stdin.take().context("缺少 Runtime 输入管道")?,
        handler,
    );
    let status = tokio::select! {
        result = relay => {
            result?;
            tokio::time::timeout(Duration::from_secs(10), runtime.wait())
                .await.context("等待 Copilot Runtime 退出超时")??
        }
        status = runtime.wait() => status?,
    };
    Ok(status.code().unwrap_or(130))
}
