//! Native GitHub mode never opens the ChatGPT credential store.
use anyhow::{Context, Result, ensure};
use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub fn resolve() -> Result<PathBuf> {
    let current = env::current_exe()?.canonicalize()?;
    let mut paths = Vec::new();
    let configured =
        env::var_os("HYDRA_FUSION_COPILOT_NATIVE").or_else(|| env::var_os("COPILOT_CODEX_NATIVE"));
    if let Some(path) = &configured {
        paths.push(PathBuf::from(path));
    } else {
        for dir in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
            if !dir.is_absolute() {
                continue;
            }
            paths.push(dir.join("copilot.exe"));
            paths.push(dir.join(
                "node_modules/@github/copilot/node_modules/@github/copilot-win32-x64/copilot.exe",
            ));
            paths.push(dir.join("node_modules/@github/copilot-win32-x64/copilot.exe"));
        }
    }
    for path in paths {
        if path.is_absolute()
            && path.is_file()
            && path.extension() == Some(std::ffi::OsStr::new("exe"))
        {
            let path = path.canonicalize()?;
            if path != current
                && path
                    .file_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case("copilot.exe"))
            {
                return Ok(path);
            }
        }
    }
    if configured.is_none()
        && let Ok(path) = crate::runtime::runtime_path()
    {
        crate::runtime::verify_runtime(&path)?;
        return Ok(path.canonicalize()?);
    }
    anyhow::bail!("找不到原版 copilot.exe。可用 HYDRA_FUSION_COPILOT_NATIVE 指定原版的绝对路径")
}

pub fn run(path: &Path, args: &[OsString]) -> Result<i32> {
    ensure!(
        env::var_os("C3_NATIVE_CHILD").is_none(),
        "检测到重复调用，已停止"
    );
    let status = Command::new(path)
        .args(args)
        .env("C3_NATIVE_CHILD", "1")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .context("启动原版 Copilot 失败")?;
    Ok(status.code().unwrap_or(130))
}
