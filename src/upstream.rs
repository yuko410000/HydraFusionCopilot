//! Manual release review. No authentication, no downloads or writes.
use crate::{permission::display, runtime::CLI_VERSION};
use anyhow::{Context, Result, ensure};
use semver::Version;
use serde::Deserialize;
use std::time::Duration;

struct Upstream {
    name: &'static str,
    repo: &'static str,
    prefix: &'static str,
    pinned: &'static str,
    watch: &'static [&'static str],
    retest: &'static str,
}
const PROJECTS: [Upstream; 3] = [
    Upstream {
        name: "Codex CLI",
        repo: "openai/codex",
        prefix: "rust-v",
        pinned: "0.180.0",
        watch: &[
            "codex-rs/http-client/",
            "codex-rs/core/src/client",
            "codex-rs/codex-api/",
            "codex-rs/codex-client/",
            "codex-rs/model-provider-info/",
            "codex-rs/protocol/src/openai_models",
            "codex-rs/login/",
            "codex-rs/utils/rustls-provider/",
        ],
        retest: "套餐授权、模型目录、SSE、工具参数、用量与中断",
    },
    Upstream {
        name: "Copilot SDK",
        repo: "microsoft/copilot-sdk",
        prefix: "v",
        pinned: "2.0.16",
        watch: &[
            "sdk-protocol-version.json",
            "rust/src/",
            "rust/Cargo.toml",
            "rust/build.rs",
        ],
        retest: "版本配对、双会话、切换、权限、工具、重试与恢复",
    },
    Upstream {
        name: "Copilot CLI",
        repo: "github/copilot-cli",
        prefix: "v",
        pinned: CLI_VERSION,
        watch: &[],
        retest: "对照 SDK 绑定版本，核对安装包、协议、权限和原版透传",
    },
];

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    body: Option<String>,
    draft: bool,
    prerelease: bool,
}
#[derive(Deserialize)]
struct Compare {
    files: Vec<Change>,
}
#[derive(Deserialize)]
struct Change {
    filename: String,
}

pub fn versions() {
    for p in &PROJECTS {
        println!("{} · {}{}", p.name, p.prefix, p.pinned);
    }
    println!("Copilot 协议 · {}", crate::runtime::PROTOCOL);
}

async fn get<T: serde::de::DeserializeOwned>(
    net: &reqwest::Client,
    repo: &str,
    path: &str,
) -> Result<T> {
    let resp = net
        .get(format!("https://api.github.com/repos/{repo}/{path}"))
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(22))
        .send()
        .await?
        .error_for_status()?;
    ensure!(
        resp.content_length().unwrap_or(0) <= 16 * 1024 * 1024,
        "比较结果过大"
    );
    Ok(resp.json().await?)
}
fn parse_tag(p: &Upstream, r: &Release) -> Result<Version> {
    ensure!(!r.draft && !r.prerelease, "上游返回了草稿或预发布版");
    let v = Version::parse(
        r.tag_name
            .strip_prefix(p.prefix)
            .context("发布标签格式变化")?,
    )?;
    ensure!(v.pre.is_empty(), "非稳定版本");
    Ok(v)
}
fn note(body: &str) -> String {
    let text = display(body);
    text.lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#'))
        .take(2)
        .collect::<Vec<_>>()
        .join("  ")
        .chars()
        .take(300)
        .collect()
}
async fn review(net: &reqwest::Client, p: &Upstream) -> Result<String> {
    let r: Release = get(net, p.repo, "releases/latest").await?;
    let version = parse_tag(p, &r)?;
    let original = Version::parse(p.pinned)?;
    let mut msg = format!(
        "{} · {} → {}\n  https://github.com/{}/releases/tag/{}",
        p.name, original, version, p.repo, r.tag_name
    );
    if version <= original {
        msg.push_str("\n  跳过 · 当前基线已覆盖此稳定版");
        return Ok(msg);
    }
    let summary = note(r.body.as_deref().unwrap_or_default());
    if !summary.is_empty() {
        msg.push_str(&format!("\n  发布摘要 · {summary}"));
    }
    let diff = format!("{}{}...{}", p.prefix, p.pinned, r.tag_name);
    msg.push_str(&format!("\n  https://github.com/{}/compare/{diff}", p.repo));
    let action = if p.watch.is_empty() {
        "暂缓 · 需要与 SDK 配对验证"
    } else if let Ok(diff) = get::<Compare>(net, p.repo, &format!("compare/{diff}")).await {
        let touched: Vec<_> = diff
            .files
            .iter()
            .filter(|c| p.watch.iter().any(|s| c.filename.starts_with(s)))
            .collect();
        for file in touched.iter().take(8) {
            msg.push_str(&format!("\n  · {}", display(&file.filename)));
        }
        if diff.files.len() >= 300 {
            "暂缓 · 公开比较可能截断，请在本地复核全部文件"
        } else if !touched.is_empty() {
            "跟进 · 关键接口有变动，需在隔离分支评估迁移"
        } else {
            "暂缓 · 未发现直接相关的代码变化，先核对发布说明"
        }
    } else {
        "暂缓 · 未取得完整比较，请查看上方链接"
    };
    msg.push_str(&format!("\n  {action}\n  回归范围 · {}", p.retest));
    Ok(msg)
}
pub async fn check(net: reqwest::Client) -> Result<()> {
    let results = futures::future::join_all(PROJECTS.iter().map(|p| review(&net, p))).await;
    let mut ok = true;
    for (p, result) in PROJECTS.iter().zip(results) {
        match result {
            Ok(summary) => println!("{summary}\n"),
            Err(e) => {
                ok = false;
                eprintln!("{} · 已锁定 {} · 未能检查上游 · {e}", p.name, p.pinned);
            }
        }
    }
    ensure!(ok, "部分版本检查失败。未变更本地版本");
    println!("只读检查完成，未安装任何更新。");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_only() {
        for (tag, valid) in [
            ("rust-v0.180.0", true),
            ("v0.180.1", false),
            ("rust-v0.181.0-alpha.2", false),
        ] {
            let r = Release {
                tag_name: tag.into(),
                body: None,
                draft: false,
                prerelease: false,
            };
            assert_eq!(parse_tag(&PROJECTS[0], &r).is_ok(), valid);
        }
    }
}
