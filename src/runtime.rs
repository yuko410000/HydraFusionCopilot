//! One SDK-owned process per provider. No listener, no API keys in the runtime.
use anyhow::{Context, Result, bail, ensure};
use copilot_sdk::{
    Client, ClientMode, ClientOptions, CopilotRequestHandler, RuntimeConnection,
    SpawnedProcessOptions,
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub const CLI_VERSION: &str = "1.0.129";
pub const PROTOCOL: u32 = 4;
#[cfg(windows)]
const RUNTIME_SHA256: &str = "6fbee884af6adbca811a089e1a450b00c6d20829dfe8d378e94157bda6068ed9";
#[cfg(target_os = "linux")]
const RUNTIME_SHA256: &str = "d1eadd609a339dfd7131a677b375885dee1eeedf27fffe93c06a40d1db0a5bb3";
#[cfg(not(all(any(windows, target_os = "linux"), target_arch = "x86_64")))]
compile_error!("HydraFusionCopilot requires Windows x64 or Linux x64");

pub(crate) const PROGRAM: &str = if cfg!(windows) {
    "copilot.exe"
} else {
    "copilot"
};
const INSTALLER: &str = if cfg!(windows) {
    "install-runtime.ps1"
} else {
    "install-runtime.sh"
};

pub fn runtime_path() -> Result<PathBuf> {
    // Resolve relative to this program, never the project an agent is inspecting.
    let exe = env::current_exe()?;
    let dir = exe.parent().context("找不到程序目录")?;
    let mut paths = vec![dir.join("runtime").join(PROGRAM)];
    #[cfg(test)]
    if dir.ends_with("deps")
        && let Some(profile) = dir.parent()
    {
        paths.push(profile.join("runtime").join(PROGRAM));
    }
    if cfg!(debug_assertions) || dir.file_name().is_some_and(|p| p == "release") {
        for parent in dir.ancestors().take(4) {
            if parent.file_name().is_some_and(|p| p == "target")
                && let Some(root) = parent.parent()
            {
                let tools = if cfg!(windows) {
                    "copilot"
                } else {
                    "copilot-linux-x64"
                };
                paths.push(root.join(".tools").join(tools).join(PROGRAM));
            }
        }
    }
    paths.into_iter().find(|p| p.is_file()).with_context(|| {
        format!(
            "缺少 Copilot Runtime。请运行项目的 scripts/bootstrap.{} 或发布包的 {INSTALLER}",
            if cfg!(windows) { "ps1" } else { "sh" }
        )
    })
}

pub fn verify_runtime(path: &Path) -> Result<()> {
    let mut file = fs::File::open(path).context("无法读取 Copilot Runtime")?;
    let mut sha = Sha256::new();
    std::io::copy(&mut file, &mut sha)?;
    ensure!(
        format!("{:x}", sha.finalize()) == RUNTIME_SHA256,
        "Copilot Runtime 校验失败，需使用已锁定的 {} x64 {CLI_VERSION}",
        if cfg!(windows) { "Windows" } else { "Linux" }
    );
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            file.metadata()?.permissions().mode() & 0o111 != 0,
            "Copilot Runtime 缺少执行权限，请检查 chmod +x 和挂载选项"
        );
    }
    Ok(())
}

pub(crate) fn child_env(home: &Path) -> BTreeMap<OsString, OsString> {
    let mut child: BTreeMap<_, _> = env::vars_os()
        .filter(|(k, _)| {
            let key = k.to_string_lossy().to_ascii_uppercase();
            ![
                "COPILOT_",
                "GITHUB_",
                "GH_",
                "OPENAI_",
                "CODEX_",
                "AZURE_OPENAI_",
                "ANTHROPIC_",
                "CHATGPT_",
                "C3_",
                "OTEL_",
            ]
            .iter()
            .any(|p| key.starts_with(p))
                && !matches!(
                    key.as_str(),
                    "ACCESS_TOKEN"
                        | "NODE_OPTIONS"
                        | "NODE_EXTRA_CA_CERTS"
                        | "LOCALAPPDATA"
                        | "APPDATA"
                )
        })
        .collect();
    child.insert("LOCALAPPDATA".into(), home.join("cache").into());
    child.insert("APPDATA".into(), home.join("config").into());
    #[cfg(target_os = "linux")]
    for (name, dir) in [
        ("HOME", ""),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_STATE_HOME", "state"),
    ] {
        child.insert(name.into(), home.join(dir).into());
    }
    child.insert("COPILOT_CLI_AUTO_UPDATE".into(), "false".into());
    child.insert("COPILOT_CLI_DISABLE_WEBSOCKET_RESPONSES".into(), "1".into());
    child
}

/// The execution-only process has neither a provider connection nor a GitHub
/// login. Even an implicit model request from a background tool is denied.
struct NoModels;
#[async_trait::async_trait]
impl CopilotRequestHandler for NoModels {
    async fn send_request(
        &self,
        _: copilot_sdk::CopilotHttpRequest,
        _: &copilot_sdk::CopilotRequestContext,
    ) -> std::result::Result<copilot_sdk::CopilotHttpResponse, copilot_sdk::CopilotRequestError>
    {
        Err(copilot_sdk::CopilotRequestError::message(
            "Model calls disabled in tool process",
        ))
    }
    async fn open_websocket(
        &self,
        _: &copilot_sdk::CopilotRequestContext,
        _: copilot_sdk::CopilotWebSocketResponse,
    ) -> std::result::Result<
        Box<dyn copilot_sdk::CopilotWebSocketHandler>,
        copilot_sdk::CopilotRequestError,
    > {
        Err(copilot_sdk::CopilotRequestError::message(
            "Model calls disabled in tool process",
        ))
    }
}
pub async fn tools(home: &Path, cwd: &Path) -> Result<Client> {
    start(Some(home), cwd, None).await
}
pub async fn github(cwd: &Path) -> Result<Client> {
    start(None, cwd, None).await
}
pub async fn agent(
    home: Option<&Path>,
    cwd: &Path,
    handler: std::sync::Arc<dyn CopilotRequestHandler>,
) -> Result<Client> {
    start(home, cwd, Some(handler)).await
}
async fn start(
    home: Option<&Path>,
    cwd: &Path,
    handler: Option<std::sync::Arc<dyn CopilotRequestHandler>>,
) -> Result<Client> {
    let path = runtime_path()?;
    verify_runtime(&path)?;
    let mut process = SpawnedProcessOptions::new()
        .with_program(path)
        .with_working_directory(cwd);
    let signed_in = home.is_none() || handler.is_some();
    if let Some(home) = home
        && !signed_in
    {
        for name in ["cache", "config", "copilot"] {
            fs::create_dir_all(home.join(name))?;
        }
        process = process
            .with_owned(|o| o.with_base_directory(home.join("copilot")))
            .with_env(child_env(home));
    } else {
        // The official SDK resolves the user's original GitHub sign-in itself.
        // Never feed the native runtime any ChatGPT credentials.
        let mut env: BTreeMap<_, _> = env::vars_os()
            .filter(|(k, _)| {
                let name = k.to_string_lossy().to_ascii_uppercase();
                ![
                    "OPENAI_",
                    "CODEX_",
                    "CHATGPT_",
                    "C3_",
                    "AZURE_OPENAI_",
                    "COPILOT_PROVIDER_",
                    "ANTHROPIC_",
                    "COPILOT_API_",
                ]
                .iter()
                .any(|p| name.starts_with(p))
            })
            .collect();
        env.insert("COPILOT_CLI_AUTO_UPDATE".into(), "false".into());
        if let Some(base) = home {
            fs::create_dir_all(base)?;
            process = process.with_owned(|o| o.with_base_directory(base));
        }
        if handler.is_some() {
            env.insert("COPILOT_CLI_DISABLE_WEBSOCKET_RESPONSES".into(), "1".into());
        }
        process = process.with_env(env);
    }
    let mut opts = ClientOptions::new(ClientMode::CodingAgent)
        .with_runtime(RuntimeConnection::SpawnedStdio(process))
        .with_github(|g| g.with_use_logged_in_user(signed_in));
    if let Some(handler) = handler {
        opts = opts.with_models(|mut m| {
            m.request_handler = Some(handler);
            m
        });
    } else if home.is_some() {
        opts = opts.with_models(|m| m.with_request_handler(NoModels));
    }
    let client = tokio::time::timeout(Duration::from_secs(60), Client::start(opts))
        .await
        .context("Copilot 启动超时")?
        .context("Copilot 启动失败")?;
    let status = client.get_status().await?;
    if status.version != CLI_VERSION || status.protocol_version != PROTOCOL {
        let _ = client.stop().await;
        bail!(
            "不兼容的 Runtime {}，协议 {}。需要 {CLI_VERSION}，协议 {PROTOCOL}",
            status.version,
            status.protocol_version
        );
    }
    Ok(client)
}
