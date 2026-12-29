use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::OnceLock,
};
use uuid::Uuid;
use zeroize::Zeroizing;

const MAGIC: &[u8] = b"HydraFusionCopilot\x01";
const POWERSHELL: &str = "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe";
const SECRET_TOOL: &str = "/usr/bin/secret-tool";

pub(crate) fn is_wsl() -> Result<bool> {
    Ok(fs::read_to_string("/proc/sys/kernel/osrelease")
        .context("无法确定 Linux 运行环境")?
        .to_ascii_lowercase()
        .contains("microsoft"))
}

// 只通过私有管道传递密钥或授权 URL，不拼接命令行，也不与 SDK 的 stdio 共用。
fn run(cmd: &mut Command, input: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let written = child.stdin.take().context("缺少输入管道")?.write_all(input);
    let output = child.wait_with_output()?;
    let bytes = Zeroizing::new(output.stdout);
    written?;
    ensure!(output.status.success(), "系统服务返回 {}", output.status);
    Ok(bytes)
}

pub(crate) fn powershell(script: &'static str, input: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    run(
        Command::new(POWERSHELL)
            .current_dir("/mnt/c/Windows/System32")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                script,
            ]),
        input,
    )
    .context("WSL 调用 Windows PowerShell 失败，请检查互操作及 /mnt/c 挂载")
}

fn dpapi(input: &[u8], encrypt: bool) -> Result<Zeroizing<Vec<u8>>> {
    let script = if encrypt {
        r#"$ErrorActionPreference='Stop'; Add-Type -AssemblyName System.Security; [Console]::Write([Convert]::ToBase64String([Security.Cryptography.ProtectedData]::Protect([Convert]::FromBase64String([Console]::ReadLine()),$null,'CurrentUser')))"#
    } else {
        r#"$ErrorActionPreference='Stop'; Add-Type -AssemblyName System.Security; [Console]::Write([Convert]::ToBase64String([Security.Cryptography.ProtectedData]::Unprotect([Convert]::FromBase64String([Console]::ReadLine()),$null,'CurrentUser')))"#
    };
    powershell(script, input).context("WSL 需要保存此密钥的 Windows 用户和 DPAPI")
}

fn secret(id: Uuid, value: Option<&[u8]>) -> Result<Zeroizing<Vec<u8>>> {
    let mut cmd = Command::new(SECRET_TOOL);
    if value.is_some() {
        cmd.args(["store", "--label=HydraFusionCopilot"]);
    } else {
        cmd.arg("lookup");
    }
    cmd.args(["application", "HydraFusionCopilot", "id", &id.to_string()]);
    run(&mut cmd, value.unwrap_or_default())
        .context("无法访问 Linux 密钥环，请安装 libsecret-tools 并在当前会话解锁 Secret Service")
}

fn load_key(root: &Path, create: bool) -> Result<LessSafeKey> {
    let path = root.join("key.v1");
    // 已存在的密钥配置只读，多个 VS Code 窗口可以同时启动。
    let _guard = if !path.try_exists()? && create {
        Some(super::lock(&root.join("key.lock"))?)
    } else {
        None
    };
    let wsl = is_wsl()?;
    let mut raw = Zeroizing::new([0u8; 32]);
    if path.try_exists()? {
        ensure!(fs::metadata(&path)?.len() <= 8192, "本地密钥配置过大");
        let record = fs::read(&path)?;
        let encoded = if wsl {
            dpapi(&record, false)?
        } else {
            secret(
                Uuid::try_parse_ascii(&record).context("无效的密钥环标识")?,
                None,
            )?
        };
        let n = STANDARD
            .decode_slice(encoded.trim_ascii(), raw.as_mut())
            .context("本地密钥格式错误")?;
        ensure!(n == raw.len(), "本地密钥长度错误");
    } else {
        ensure!(create, "缺少 key.v1，请恢复与数据匹配的密钥配置");
        SystemRandom::new()
            .fill(raw.as_mut())
            .map_err(|_| anyhow::anyhow!("无法生成本地密钥"))?;
        let encoded = Zeroizing::new(STANDARD.encode(raw.as_slice()));
        if wsl {
            let wrapped = dpapi(encoded.as_bytes(), true)?;
            ensure!(!wrapped.is_empty(), "DPAPI 没有返回密钥");
            super::atomic(&path, &wrapped)?;
        } else {
            let id = Uuid::new_v4();
            secret(id, Some(encoded.as_bytes()))?;
            super::atomic(&path, id.to_string().as_bytes())?;
        }
    }
    let key =
        UnboundKey::new(&AES_256_GCM, raw.as_ref()).map_err(|_| anyhow::anyhow!("本地密钥无效"))?;
    Ok(LessSafeKey::new(key))
}

pub(crate) fn protect(bytes: &[u8], encrypt: bool) -> Result<Zeroizing<Vec<u8>>> {
    // CLI 与 Agent Host 各自只解锁一次，不在每次流式事件或会话读写时启动子进程。
    static KEY: OnceLock<LessSafeKey> = OnceLock::new();
    static INIT: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    if KEY.get().is_none() {
        let _guard = INIT.lock();
        if KEY.get().is_none() {
            let key = load_key(&super::home()?, encrypt)?;
            KEY.get_or_init(|| key);
        }
    }
    crypt(KEY.get().context("未解锁本地密钥")?, bytes, encrypt)
}

fn crypt(key: &LessSafeKey, bytes: &[u8], encrypt: bool) -> Result<Zeroizing<Vec<u8>>> {
    if encrypt {
        let mut nonce = [0; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| anyhow::anyhow!("无法生成随机数"))?;
        let mut out = Zeroizing::new(Vec::with_capacity(
            MAGIC.len() + NONCE_LEN + bytes.len() + AES_256_GCM.tag_len(),
        ));
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&nonce);
        let start = out.len();
        out.extend_from_slice(bytes);
        let tag = key
            .seal_in_place_separate_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(MAGIC),
                &mut out[start..],
            )
            .map_err(|_| anyhow::anyhow!("本地加密失败"))?;
        out.extend_from_slice(tag.as_ref());
        Ok(out)
    } else {
        let Some((nonce, payload)) = bytes
            .strip_prefix(MAGIC)
            .and_then(|v| v.split_first_chunk::<NONCE_LEN>())
        else {
            bail!("本地密文格式不兼容，原文件已保留");
        };
        let mut out = Zeroizing::new(payload.to_vec());
        let len = key
            .open_in_place(
                Nonce::assume_unique_for_key(*nonce),
                Aad::from(MAGIC),
                &mut out,
            )
            .map_err(|_| anyhow::anyhow!("本地数据验证失败，请检查密钥和数据目录"))?
            .len();
        out.truncate(len);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_records_reject_tampering_and_truncation() -> Result<()> {
        let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &[7; 32]).unwrap());
        let mut first = crypt(&key, b"fixture", true)?;
        assert_ne!(first, crypt(&key, b"fixture", true)?);
        assert_eq!(&**crypt(&key, &first, false)?, b"fixture");
        assert!(crypt(&key, &first[..MAGIC.len()], false).is_err());
        first[MAGIC.len()] ^= 1;
        assert!(crypt(&key, &first, false).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "需要 WSL 互操作与 Windows DPAPI"]
    fn wsl_reopens_sealed_records() -> Result<()> {
        ensure!(is_wsl()?);
        let dir = tempfile::tempdir()?;
        let key = || load_key(dir.path(), false);
        assert!(key().is_err());
        let sealed = crypt(&load_key(dir.path(), true)?, b"fixture", true)?;
        assert_eq!(&**crypt(&key()?, &sealed, false)?, b"fixture");
        fs::write(dir.path().join("key.v1"), b"broken")?;
        assert!(load_key(dir.path(), true).is_err());
        Ok(())
    }
}
