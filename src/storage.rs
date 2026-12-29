//! Small atomic files. Seal transcripts and credentials before persistence.
#[cfg(target_os = "linux")]
pub(crate) mod linux;
use crate::{
    catalog::Selection,
    metrics::{Report, Tokens},
};
use anyhow::{Context, Result, bail, ensure};
#[cfg(target_os = "linux")]
pub(crate) use linux::protect;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;
use uuid::Uuid;

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
pub fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("缺少目标目录")?;
    fs::create_dir_all(dir)?;
    let mut file = NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path).context("无法保存本地状态")?;
    Ok(())
}
pub fn lock(path: &Path) -> Result<File> {
    fs::create_dir_all(path.parent().context("缺少锁目录")?)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.try_lock()
        .context("另一进程正在更新此账号或使用此会话，请稍后重试")?;
    Ok(file)
}
pub fn home() -> Result<PathBuf> {
    if let Some(root) = std::env::var_os("C3_HOME") {
        ensure!(Path::new(&root).is_absolute(), "C3_HOME 需要使用绝对路径");
        return Ok(root.into());
    }
    #[cfg(windows)]
    let root = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("HOME"))
        .context("找不到用户目录")?;
    #[cfg(target_os = "linux")]
    let root = std::env::var_os("XDG_DATA_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/share")))
        .context("找不到 Linux 用户数据目录")?;
    ensure!(Path::new(&root).is_absolute(), "用户目录需要使用绝对路径");
    Ok(Path::new(&root).join(env!("CARGO_PKG_NAME")))
}
#[cfg(windows)]
pub(crate) fn protect(bytes: &[u8], encrypt: bool) -> Result<zeroize::Zeroizing<Vec<u8>>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
    };
    use zeroize::{Zeroize, Zeroizing};
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len().try_into()?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: Windows reads the input during the call. DPAPI allocates the output,
    // which we copy once, erase and release using LocalFree.
    let ok = unsafe {
        if encrypt {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        }
    };
    ensure!(
        ok != 0 && !out.pbData.is_null(),
        "Windows DPAPI 操作失败，请用保存此授权的 Windows 用户重试"
    );
    unsafe {
        let data = std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize);
        let copy = Zeroizing::new(data.to_vec());
        data.zeroize();
        LocalFree(out.pbData.cast());
        Ok(copy)
    }
}
/// Numerical data from Copilot's session.metadata.getContextAttribution.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NativeContext {
    pub used: i64,
    pub limit: i64,
    pub threshold: i64,
    pub compactions: i64,
}
impl std::fmt::Display for NativeContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Copilot 上下文 {}/{} · 自动压缩阈值 {} · 已压缩 {} 次",
            self.used, self.limit, self.threshold, self.compactions
        )
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub provider: String,
    pub account: String,
    pub cwd: PathBuf,
    pub selection: Selection,
    pub updated: u64,
    pub requests: usize,
    pub responses: usize,
    pub total: Option<Tokens>,
    pub last: Option<Report>,
    /// Digests of the most recent completed subscription request. Stored
    /// only inside the encrypted record, never sent across providers.
    #[serde(default)]
    pub last_prefix: Option<crate::wire::Prefix>,
    #[serde(default)]
    pub native_context: Option<NativeContext>,
    /// Exact numeric SDK snapshot for reconnecting after a host restart.
    #[serde(default)]
    pub native_usage: Option<copilot_sdk::session_events::SessionUsageInfoData>,
    pub confirmed_budget: Option<u64>,
    #[serde(default)]
    pub history: crate::history::History,
    #[serde(default)]
    pub github_account: Option<String>,
    #[serde(default)]
    pub plan_account: Option<String>,
    #[serde(default)]
    pub github_model: Option<String>,
    #[serde(default)]
    pub github_effort: Option<String>,
    #[serde(default)]
    pub github_turns: usize,
    #[serde(default)]
    pub github_total: Option<Tokens>,
    #[serde(default)]
    pub github_last: Option<Report>,
    #[serde(default)]
    pub last_tool_ms: u64,
    #[serde(default)]
    pub last_turn_ms: u64,
    #[serde(default)]
    pub last_approval_ms: u64,
    #[serde(default)]
    pub last_model_ms: Option<u64>,
    #[serde(default)]
    pub last_model_count: usize,
    /// Bounded timing/usage samples for the most recent turn. No payloads.
    #[serde(default)]
    pub last_reports: Vec<Report>,
}
impl Record {
    pub fn new(account: String, cwd: PathBuf, selection: Selection) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            provider: "chatgpt".into(),
            account,
            cwd,
            selection,
            updated: now(),
            requests: 0,
            responses: 0,
            total: None,
            last: None,
            last_prefix: None,
            confirmed_budget: None,
            native_context: None,
            native_usage: None,
            history: Default::default(),
            plan_account: None,
            github_account: None,
            github_model: None,
            github_effort: None,
            github_turns: 0,
            github_total: None,
            github_last: None,
            last_tool_ms: 0,
            last_turn_ms: 0,
            last_approval_ms: 0,
            last_model_ms: None,
            last_model_count: 0,
            last_reports: vec![],
        }
    }
    pub fn record(&mut self, submitted: usize, reports: &[Report]) {
        self.requests += submitted;
        for report in reports {
            self.total = Some(
                self.total
                    .as_ref()
                    .map(|s| s.merge(&report.tokens))
                    .unwrap_or_else(|| report.tokens.clone()),
            );
            if !report.incomplete {
                self.last = Some(report.clone());
                self.responses += 1;
            }
        }
        self.updated = now();
    }
    pub fn timing(&self) -> String {
        let models = self
            .last_model_ms
            .map(|ms| format!(" · 模型请求 {} 次合计 {} ms", self.last_model_count, ms))
            .unwrap_or_default();
        format!(
            "整轮 {} ms{models} · 工具合计 {} ms（含审批，可能并行） · 审批等待 {} ms",
            self.last_turn_ms, self.last_tool_ms, self.last_approval_ms
        )
    }
    pub fn save(&self, root: &Path) -> Result<()> {
        let json = zeroize::Zeroizing::new(serde_json::to_vec(self)?);
        atomic(&path(root, &self.id)?, &protect(&json, true)?)
    }
    fn read(root: &Path, id: &str) -> Result<Self> {
        let bytes = fs::read(path(root, id)?).context("找不到会话")?;
        let r: Self = serde_json::from_slice(&protect(&bytes, false)?)?;
        ensure!(
            r.id == id && matches!(r.provider.as_str(), "chatgpt" | "copilot"),
            "会话记录无效"
        );
        Ok(r)
    }
    /// Identify the original sign-in without disclosing history or probing
    /// an unrelated provider when the supplied session ID is invalid.
    pub(crate) fn origin(root: &Path, id: &str) -> Result<&'static str> {
        let r = Self::read(root, id)?;
        if r.plan_account.as_ref() == Some(&r.account) {
            return Ok("chatgpt");
        }
        if r.github_account.as_ref() == Some(&r.account) {
            return Ok("copilot");
        }
        bail!("找不到会话的原始订阅")
    }
    pub fn load(root: &Path, id: &str, account: &str) -> Result<Self> {
        let r = Self::read(root, id)?;
        ensure!(
            r.account == account,
            "会话来源或授权账号不一致，拒绝跨来源恢复"
        );
        Ok(r)
    }
}
fn path(root: &Path, id: &str) -> Result<PathBuf> {
    if Uuid::parse_str(id).is_err() || id.len() != 36 {
        bail!("会话 ID 格式错误")
    }
    Ok(root.join("sessions").join(format!("{id}.bin")))
}
#[cfg(all(test, windows))]
#[test]
fn latest_session_uses_actual_write_order_for_equal_seconds() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let p = crate::support::models()?[0].profile("auto", "auto")?;
    for _ in 0..2 {
        Record::new("test".into(), root.into(), p.selected.clone()).save(root)?;
    }
    let files = fs::read_dir(root.join("sessions"))?.collect::<std::io::Result<Vec<_>>>()?;
    let mut records = files
        .iter()
        .map(|entry| {
            Record::load(
                root,
                entry.path().file_stem().unwrap().to_str().unwrap(),
                "test",
            )
        })
        .collect::<Result<Vec<_>>>()?;
    for _ in 0..3 {
        records[0].record(1, &[]);
        records[0].save(root)?;
        std::thread::sleep(std::time::Duration::from_millis(25));
        records[1].record(2, &[]);
        records[1].save(root)?;
        if records[0].updated == records[1].updated {
            break;
        }
    }
    assert_eq!(records[0].updated, records[1].updated);
    let first = files[0].path().metadata()?.modified()?;
    let last = files[1].path().metadata()?.modified()?;
    assert!(last > first);
    let order = fs::read_dir(root.join("sessions"))?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(order, [files[0].path(), files[1].path()]);
    let newest = list(root, "test")?.remove(0);
    assert_eq!(newest.id, records[1].id, "first={first:?} last={last:?}");
    assert_eq!(latest(root, "test")?.unwrap().id, newest.id);
    assert_eq!(
        list_map(root, "test", |r| r.id)?,
        [records[1].id.clone(), records[0].id.clone()]
    );
    Ok(())
}

#[cfg(all(test, windows))]
#[test]
fn summary_and_latest_skip_foreign_and_unreadable_records_but_explicit_load_fails() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    assert!(latest(root, "local")?.is_none());
    assert!(list_map(root, "local", |r| r.id)?.is_empty());
    let p = crate::support::models()?[0].profile("auto", "auto")?;
    let mut other = Record::new("other".into(), root.into(), p.selected.clone());
    other.updated += 100;
    other.save(root)?;
    let invalid = Uuid::new_v4().to_string();
    fs::write(path(root, &invalid)?, b"corrupt")?;
    assert!(latest(root, "local")?.is_none());
    assert!(crate::chat::show_usage(root, "local", None).is_err());
    let r = Record::new("local".into(), root.into(), p.selected);
    r.save(root)?;
    assert_eq!(latest(root, "local")?.unwrap().id, r.id);
    assert_eq!(list_map(root, "local", |r| r.id)?, [r.id]);
    for id in [&invalid, &other.id] {
        assert!(crate::chat::show_usage(root, "local", Some(id)).is_err());
    }
    Ok(())
}

fn scan(
    root: &Path,
    account: &str,
    mut visit: impl FnMut((u64, SystemTime), Record),
) -> Result<()> {
    let dir = root.join("sessions");
    if !dir.is_dir() {
        return Ok(());
    }
    for file in fs::read_dir(dir)? {
        let file = file?;
        let p = file.path();
        if file.file_type()?.is_file()
            && p.extension().is_some_and(|ext| ext == "bin")
            && let Some(id) = p.file_stem().and_then(|s| s.to_str())
            && let Ok(r) = Record::load(root, id, account)
        {
            visit((r.updated, file.metadata()?.modified()?), r);
        }
    }
    Ok(())
}

pub(crate) fn list_map<T>(
    root: &Path,
    account: &str,
    project: impl Fn(Record) -> T,
) -> Result<Vec<T>> {
    let mut sessions = Vec::new();
    scan(root, account, |key, r| sessions.push((key, project(r))))?;
    sessions.sort_unstable_by_key(|(key, _)| std::cmp::Reverse(*key));
    Ok(sessions.into_iter().map(|(_, row)| row).collect())
}

pub fn list(root: &Path, account: &str) -> Result<Vec<Record>> {
    list_map(root, account, std::convert::identity)
}

pub(crate) fn latest(root: &Path, account: &str) -> Result<Option<Record>> {
    let mut latest = None;
    scan(root, account, |key, r| {
        if latest.as_ref().is_none_or(|(old, _)| key > *old) {
            latest = Some((key, r));
        }
    })?;
    Ok(latest.map(|(_, record)| record))
}
