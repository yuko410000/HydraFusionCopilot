use anyhow::{Result, ensure};
use clap::{Parser, Subcommand};
use hydra_fusion_copilot::{
    auth::{self, Auth},
    chat::{self, Options},
    native,
    permission::display,
    plan::Plan,
    runtime, storage, upstream, vscode,
};
use std::{env, ffi::OsString};

#[derive(Parser)]
#[command(
    version,
    about = "Copilot 执行工具，ChatGPT 套餐提供模型",
    after_help = "直接启动，在会话中用 /provider 切换订阅。需要时才提示登录。\n也可用 --provider copilot ... 原样调用原版 CLI。"
)]
struct Cli {
    /// 计费来源。GitHub 模式请把 --provider copilot 放在最前
    #[arg(long, default_value="chatgpt", value_parser=["chatgpt","copilot"])]
    provider: String,
    /// 本地账号别名，各自独立登录
    #[arg(long, default_value = "default", global = true)]
    account: String,
    #[command(flatten)]
    options: Options,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// 用 setup 配置原生 Copilot；不带子命令时启动独立 WebSocket Host
    Vscode {
        /// 独立 WebSocket Host 监听端口，默认 49821
        #[arg(long)]
        port: Option<u16>,
        #[command(subcommand)]
        action: Option<VscodeCommand>,
    },
    /// 仅查看本地登录状态
    Status,
    /// 清除本地登录，并尝试撤销此应用的授权
    Logout,
    /// 从当前 ChatGPT 账号获取订阅模型目录
    Models,
    /// 列出当前账号保存的会话
    Sessions,
    /// 最近会话或指定会话的令牌、缓存与速度
    Usage { id: Option<String> },
    /// 验证本地 Runtime 的文件、版本和握手，不发推理请求
    Doctor {
        /// 同时检查 OpenAI 公共登录配置及签名密钥
        #[arg(long)]
        network: bool,
    },
    /// 查看锁定版本和上游变化
    Upstream {
        #[command(subcommand)]
        action: UpstreamCommand,
    },
}
#[derive(Subcommand)]
enum VscodeCommand {
    /// 授权 ChatGPT，让原生 Copilot 的 GPT 推理只使用此订阅
    Setup,
    /// 设置原生 Fusion 编排出口，可选包含共享模型目录，不改变推理出口
    FusionProxy {
        #[command(subcommand)]
        action: Option<vscode::FusionProxyCommand>,
    },
    /// 查看或设置原生 GPT 的执行身份标注
    Identity {
        #[command(subcommand)]
        action: Option<vscode::IdentityCommand>,
    },
}
#[derive(Subcommand)]
enum UpstreamCommand {
    /// 查询三份官方发布记录，不修改安装
    Check,
    /// 显示当前构建使用的版本
    Versions,
}

fn native_arguments(args: &[OsString]) -> Option<&[OsString]> {
    match args {
        [opt, rest @ ..] if opt == "--provider=copilot" => Some(rest),
        [opt, value, rest @ ..] if opt == "--provider" && value == "copilot" => Some(rest),
        _ => None,
    }
}
fn sdk_stdio(args: &[OsString]) -> bool {
    args.first()
        .is_some_and(|arg| arg == "--headless" || arg == "--server")
        && args.iter().any(|arg| arg == "--stdio")
}
fn main() {
    let result = run();
    let code = match result {
        Ok(n) => n,
        Err(e) => {
            eprintln!("× {}", display(&format!("{e:#}")));
            if e.is::<chat::Interrupted>() { 130 } else { 1 }
        }
    };
    std::process::exit(code);
}
fn run() -> Result<i32> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if let Some(rest) = native_arguments(&args) {
        let path = native::resolve()?;
        eprintln!("GitHub Copilot · 使用原版登录和计费");
        return native::run(&path, rest);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    if sdk_stdio(&args) {
        let result = runtime.block_on(vscode::launch(&args));
        // Runtime 先退出时，系统标准输入仍可能阻塞在 VS Code 持有的管道上。
        runtime.shutdown_background();
        return result;
    }
    let cli = Cli::parse();
    ensure!(
        cli.provider == "chatgpt",
        "请把 --provider copilot 放在所有参数之前"
    );
    runtime.block_on(dispatch(cli))?;
    Ok(0)
}

async fn dispatch(cli: Cli) -> Result<()> {
    if let Some(Command::Upstream { action }) = cli.command {
        return match action {
            UpstreamCommand::Check => upstream::check(auth::client()?).await,
            UpstreamCommand::Versions => {
                upstream::versions();
                Ok(())
            }
        };
    }
    let root = storage::home()?;
    let net = auth::client()?;
    let auth = Auth::new(&root, &cli.account, net.clone())?;
    match cli.command {
        Some(Command::Vscode {
            port,
            action: Some(VscodeCommand::Setup),
        }) => {
            ensure!(port.is_none(), "原生 Copilot 不需要端口，请去掉 --port");
            vscode::setup(
                &root,
                &cli.account,
                auth,
                &cli.options.pool,
                cli.options.limit,
            )
            .await?;
        }
        Some(Command::Vscode {
            port,
            action: Some(VscodeCommand::FusionProxy { action }),
        }) => {
            ensure!(port.is_none(), "Fusion 分流不使用 Host 的 --port 参数");
            vscode::configure_fusion_proxy(&root, action)?;
        }
        Some(Command::Vscode {
            port,
            action: Some(VscodeCommand::Identity { action }),
        }) => {
            ensure!(port.is_none(), "执行身份不使用 Host 的 --port 参数");
            vscode::configure_identity(&root, action)?;
        }
        Some(Command::Vscode { port, action: None }) => {
            let mut services = hydra_fusion_copilot::engine::Services::new(
                &root,
                &env::current_dir()?,
                Some(auth),
                cli.options.limit,
            );
            services.filter = cli.options.pool.clone();
            hydra_fusion_copilot::host::serve(
                std::sync::Arc::new(services),
                cli.options.integration()?,
                port.unwrap_or(49821),
            )
            .await?;
        }
        Some(Command::Status) => println!("{}", auth.status()?),
        Some(Command::Logout) => {
            if auth.logout().await? {
                println!("本地已退出。")
            } else {
                println!("本地已退出，未能确认远程撤销。请在 ChatGPT 的已连接应用中检查授权。")
            }
        }
        Some(Command::Models) => {
            let models = Plan::new(auth, net)?.models().await?;
            chat::show_models(&models);
        }
        Some(Command::Sessions) => chat::show_sessions(&root, &auth.account()?)?,
        Some(Command::Usage { id }) => chat::show_usage(&root, &auth.account()?, id.as_deref())?,
        Some(Command::Doctor { network }) => {
            upstream::versions();
            let home = tempfile::tempdir()?;
            let started = std::time::Instant::now();
            let client = runtime::tools(home.path(), home.path()).await?;
            println!(
                "✓ Runtime SHA-256、版本和协议握手通过 · {} ms",
                started.elapsed().as_millis()
            );
            let _ = client.stop().await;
            println!(
                "原版 Copilot · {}",
                if native::resolve().is_ok() {
                    "可用"
                } else {
                    "未找到，订阅模式不依赖它"
                }
            );
            println!("{}", auth.status()?);
            if network {
                auth.check_discovery().await?;
                println!("✓ OpenAI 身份验证配置与签名密钥可用");
            }
            println!("本次检查没有发起推理。");
        }
        None => {
            cli.options.validate()?;
            chat::run(cli.options, &root, auth).await?;
        }
        Some(Command::Upstream { .. }) => unreachable!(),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_sdk_stdio_launches_bypass_the_cli() {
        let args = [
            "--headless",
            "--no-auto-update",
            "--log-level",
            "info",
            "--stdio",
            "--no-auto-login",
        ]
        .map(OsString::from);
        assert!(sdk_stdio(&args));
        assert!(sdk_stdio(&["--server".into(), "--stdio".into()]));
        assert!(!sdk_stdio(&args[..4]));
        assert!(!sdk_stdio(&[
            "-p".into(),
            "--headless".into(),
            "--stdio".into()
        ]));
        assert!(matches!(
            Cli::try_parse_from(["hydra", "vscode", "setup"])
                .unwrap()
                .command,
            Some(Command::Vscode {
                port: None,
                action: Some(VscodeCommand::Setup)
            })
        ));
        assert!(Cli::try_parse_from(["hydra", "vscode", "setup", "--port", "45678"]).is_err());
        assert!(Cli::try_parse_from(["hydra", "vscode", "--port", "45678"]).is_ok());
    }
    #[test]
    fn passthrough_is_explicit_and_lossless() {
        let args: Vec<_> = ["--provider", "copilot", "-p", "a & b", "--model", "fusion"]
            .iter()
            .map(OsString::from)
            .collect();
        assert_eq!(native_arguments(&args), Some(&args[2..]));
        assert!(native_arguments(&args[1..]).is_none());
        let args: Vec<_> = ["-p", "--provider=copilot"]
            .iter()
            .map(OsString::from)
            .collect();
        assert!(native_arguments(&args).is_none());
    }
    #[test]
    fn argument_specs_are_valid() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
