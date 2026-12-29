//! Native GitHub mode never opens the ChatGPT credential store.
use crate::runtime::PROGRAM;
use anyhow::{Context, Result, ensure};
use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub fn resolve() -> Result<PathBuf> {
    let current = env::current_exe()?.canonicalize()?;
    let configured =
        env::var_os("HYDRA_FUSION_COPILOT_NATIVE").or_else(|| env::var_os("COPILOT_CODEX_NATIVE"));
    resolve_from(configured, &current)
}

fn resolve_from(configured: Option<OsString>, current: &Path) -> Result<PathBuf> {
    let mut paths = Vec::new();
    if let Some(path) = &configured {
        paths.push(PathBuf::from(path));
    } else {
        for dir in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
            if !dir.is_absolute() {
                continue;
            }
            paths.push(dir.join(PROGRAM));
            #[cfg(windows)]
            {
                paths.push(dir.join(
                    "node_modules/@github/copilot/node_modules/@github/copilot-win32-x64/copilot.exe",
                ));
                paths.push(dir.join("node_modules/@github/copilot-win32-x64/copilot.exe"));
            }
        }
    }
    for path in paths {
        if !path.is_absolute() || !path.is_file() {
            continue;
        }
        let resolved = path.canonicalize()?;
        if resolved == current {
            continue;
        }
        #[cfg(windows)]
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
            && resolved
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case(PROGRAM))
        {
            return Ok(resolved);
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            // npm 的 bin/copilot 通常是指向 npm-loader.js 的符号链接。
            if path.file_name().is_some_and(|name| name == PROGRAM)
                && resolved.metadata()?.permissions().mode() & 0o111 != 0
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
    anyhow::bail!("找不到原版 {PROGRAM}。可用 HYDRA_FUSION_COPILOT_NATIVE 指定原版的绝对路径")
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn linux_npm_link_requires_executable_and_rejects_self() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir()?;
    let loader = dir.path().join("npm-loader.js");
    let bin = dir.path().join("copilot");
    std::fs::write(&loader, b"#!/bin/sh\n")?;
    symlink(&loader, &bin)?;
    let current = env::current_exe()?;
    let resolve = |exe: &Path| resolve_from(Some(bin.clone().into()), exe);
    assert!(resolve(&current).is_err());
    std::fs::set_permissions(&loader, PermissionsExt::from_mode(0o700))?;
    assert_eq!(resolve(&current)?, bin);
    assert!(resolve(&loader).is_err());
    Ok(())
}

#[cfg(all(test, windows))]
#[test]
fn configured_executable_is_case_insensitive_but_must_be_copilot() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("copilot.exe");
    std::fs::write(&file, b"not an executable")?;
    let other = dir.path().join("other.exe");
    let wrong_ext = dir.path().join("copilot.cmd");
    std::fs::write(&other, b"fixture")?;
    std::fs::write(&wrong_ext, b"fixture")?;
    let current = env::current_exe()?.canonicalize()?;
    let resolve = |path: &Path| resolve_from(Some(path.as_os_str().to_owned()), &current);
    let canonical = file.canonicalize()?;
    for name in ["copilot.exe", "COPILOT.EXE", "Copilot.Exe"] {
        let path = dir.path().join(name);
        assert!(path.is_file());
        assert_eq!(resolve(&path)?, canonical);
    }
    assert!(resolve(Path::new("copilot.exe")).is_err());
    assert!(resolve(&other).is_err());
    assert!(resolve(&wrong_ext).is_err());
    assert!(resolve_from(Some(file.into_os_string()), &canonical).is_err());
    Ok(())
}

pub(crate) fn command(path: &Path, args: &[OsString]) -> Result<Command> {
    ensure!(
        env::var_os("C3_NATIVE_CHILD").is_none(),
        "检测到重复调用，已停止"
    );
    let mut command = Command::new(path);
    command
        .args(args)
        .env("C3_NATIVE_CHILD", "1")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    Ok(command)
}

pub fn run(path: &Path, args: &[OsString]) -> Result<i32> {
    let status = command(path, args)?
        .status()
        .context("启动原版 Copilot 失败")?;
    Ok(status.code().unwrap_or(130))
}
