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
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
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
