//! 仅在订阅请求中标注本次执行身份，不修改 Runtime 保存的会话。
use crate::{
    fusion::{Claim, valid_id},
    storage,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

#[derive(clap::Subcommand)]
pub enum IdentityCommand {
    /// 查看当前模式和配置位置
    Show,
    /// 不添加执行身份（默认）
    Off,
    /// 仅标注本次请求的 GPT 型号
    Model,
    /// 标注 GPT 型号，Fusion 另带提供商、编排档位和角色
    Full,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Off,
    Model,
    Full,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    mode: Mode,
}

pub(super) fn path(root: &Path) -> PathBuf {
    root.join("vscode").join("execution-identity.json")
}

fn read(path: &Path) -> Result<Config> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))
            .map_err(|e| anyhow::anyhow!(
                "execution-identity.json 第 {} 行第 {} 列配置无效，mode 应为 off、model 或 full",
                e.line(), e.column()
            )),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Config { mode: Mode::Off }),
        Err(e) => Err(e).context("无法读取执行身份配置 execution-identity.json"),
    }
}

pub fn configure_identity(root: &Path, action: Option<IdentityCommand>) -> Result<()> {
    let path = path(root);
    let mode = match action.unwrap_or(IdentityCommand::Show) {
        IdentityCommand::Show => {
            println!(
                "执行身份 · {}\n{}",
                path.display(),
                serde_json::to_string_pretty(&read(&path)?)?
            );
            return Ok(());
        }
        IdentityCommand::Off => Mode::Off,
        IdentityCommand::Model => Mode::Model,
        IdentityCommand::Full => Mode::Full,
    };
    let data = serde_json::to_string_pretty(&Config { mode })?;
    storage::atomic(&path, data.as_bytes())?;
    println!(
        "已保存执行身份 · {}\n{data}\n下次原生 GPT 推理生效。",
        path.display()
    );
    Ok(())
}

pub(super) fn inject(
    path: &Path,
    raw: &mut Value,
    model: &str,
    claim: Option<&Claim>,
) -> Result<()> {
    let mode = read(path)?.mode;
    if mode == Mode::Off {
        return Ok(());
    }
    ensure!(valid_id(model), "无法标注无效的执行型号");
    let mut block = format!("<execution_identity>\n<model>{model}</model>\n");
    if mode == Mode::Full
        && let Some(claim) = claim
    {
        let tier = match claim.tier {
            "high" => "High",
            "max" => "Max",
            _ => anyhow::bail!("无法标注未知的 Fusion 档位"),
        };
        let role = if claim.fallback && claim.role == "primary" {
            "fallback"
        } else {
            &claim.role
        };
        block.push_str(&format!(
            "<provider>OpenAI</provider>\n<orchestration>Copilot Fusion</orchestration>\n<tier>{tier}</tier>\n<role>{role}</role>\n"
        ));
    }
    block.push_str("</execution_identity>");
    match &mut raw["instructions"] {
        Value::Null => raw["instructions"] = block.into(),
        Value::String(text) => {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&block);
        }
        _ => anyhow::bail!("执行身份要求 instructions 为文本"),
    }
    Ok(())
}
