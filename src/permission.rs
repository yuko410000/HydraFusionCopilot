use async_trait::async_trait;
use copilot_sdk::{
    PermissionRequestData, PermissionRequestKind, RequestId, SessionId,
    handler::{PermissionHandler, PermissionResult, UserInputHandler, UserInputResponse},
};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    io::{self, IsTerminal, Write},
    path::PathBuf,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

/// Measure overlapping approvals once. A dropped future (cancellation)
/// must close its interval even if the runtime never emits a completion.
#[derive(Default)]
struct Intervals {
    open: usize,
    start: Option<Instant>,
    elapsed: Duration,
}
pub(crate) struct Measured {
    pub inner: Arc<dyn PermissionHandler>,
    spans: parking_lot::Mutex<Intervals>,
}
struct Span<'a>(&'a Measured);
impl Drop for Span<'_> {
    fn drop(&mut self) {
        let mut state = self.0.spans.lock();
        state.open -= 1;
        if state.open == 0
            && let Some(start) = state.start.take()
        {
            state.elapsed += start.elapsed();
        }
    }
}
impl Measured {
    pub fn new(inner: Arc<dyn PermissionHandler>) -> Self {
        Self {
            inner,
            spans: Default::default(),
        }
    }
    pub fn elapsed(&self) -> Duration {
        let state = self.spans.lock();
        state.elapsed + state.start.map(|s| s.elapsed()).unwrap_or_default()
    }
    fn begin(&self) -> Span<'_> {
        let mut state = self.spans.lock();
        state.open += 1;
        state.start.get_or_insert_with(Instant::now);
        Span(self)
    }
}
#[async_trait]
impl PermissionHandler for Measured {
    async fn handle(
        &self,
        sid: SessionId,
        rid: RequestId,
        data: PermissionRequestData,
    ) -> PermissionResult {
        let _span = self.begin();
        self.inner.handle(sid, rid, data).await
    }
}

pub fn display(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .filter(|c| !matches!(*c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        .collect()
}
pub(crate) fn local_disk(path: &std::path::Path) -> bool {
    use std::path::{Component, Prefix};
    if let Some(Component::Prefix(p)) = path.components().next() {
        return matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_));
    }
    !cfg!(windows) || !path.has_root()
}

#[derive(Default)]
pub struct Terminal {
    pub allow_read: Option<PathBuf>,
    pub interactive: bool,
    pub prompt: Mutex<()>,
    denied: AtomicBool,
}
impl Terminal {
    pub fn new(cwd: PathBuf, allow_read: bool) -> Self {
        Self {
            allow_read: allow_read.then_some(cwd),
            interactive: io::stdin().is_terminal() && io::stderr().is_terminal(),
            ..Self::default()
        }
    }
    pub fn take_denied(&self) -> bool {
        self.denied.swap(false, Ordering::SeqCst)
    }
    pub async fn ask(&self, question: String) -> Option<String> {
        if !self.interactive {
            return None;
        }
        let _lock = self.prompt.lock().await;
        tokio::task::spawn_blocking(move || {
            eprint!("\n{}", display(&question));
            io::stderr().flush().ok()?;
            let mut line = String::new();
            if io::stdin().read_line(&mut line).ok()? == 0 {
                return None;
            }
            Some(line.trim().to_string())
        })
        .await
        .ok()
        .flatten()
    }
    pub async fn confirm(&self, message: &str) -> bool {
        self.ask(format!("{message} [y/N] "))
            .await
            .is_some_and(|s| s.eq_ignore_ascii_case("y") || s.eq_ignore_ascii_case("yes"))
    }
}
#[async_trait]
impl PermissionHandler for Terminal {
    async fn handle(
        &self,
        _sid: SessionId,
        _id: RequestId,
        data: PermissionRequestData,
    ) -> PermissionResult {
        let raw = Value::from(&data);
        if data.kind == Some(PermissionRequestKind::Read)
            && data.host_auto_approval_allowed()
            && !data.managed_settings_enabled
            && data.managed_approval_required != Some(true)
            && let Some(base) = &self.allow_read
            && let Some(path) = raw
                .get("path")
                .or_else(|| raw.get("fileName"))
                .and_then(Value::as_str)
            && local_disk(std::path::Path::new(path))
            && let Ok(target) = base.join(path).canonicalize()
            && target.is_file()
            && target.starts_with(base)
        {
            return PermissionResult::approve_once();
        }
        if !self.interactive {
            self.denied.store(true, Ordering::SeqCst);
            return PermissionResult::user_not_available();
        }
        let summary = serde_json::to_string_pretty(&raw).unwrap_or_default();
        // Never approve a command whose complete details cannot be shown.
        if summary.is_empty()
            || summary.len() > 96 * 1024
            || matches!(data.kind, None | Some(PermissionRequestKind::Unknown))
        {
            eprintln!("无法完整确认工具参数，已拒绝。");
            self.denied.store(true, Ordering::SeqCst);
            return PermissionResult::reject(None);
        }
        if self
            .confirm(&format!("Copilot 请求权限\n{summary}\n仅允许这一次？"))
            .await
        {
            PermissionResult::approve_once()
        } else {
            self.denied.store(true, Ordering::SeqCst);
            PermissionResult::reject(None)
        }
    }
}
#[async_trait]
impl UserInputHandler for Terminal {
    async fn handle(
        &self,
        _sid: SessionId,
        _id: Option<RequestId>,
        question: String,
        choices: Option<Vec<String>>,
        allow_freeform: Option<bool>,
    ) -> Option<UserInputResponse> {
        let options = choices.unwrap_or_default();
        let mut prompt = question;
        for (i, option) in options.iter().enumerate() {
            prompt.push_str(&format!("\n  {}. {option}", i + 1));
        }
        if !options.is_empty() {
            prompt.push_str("\n可填写选项编号或原文，数字优先按编号选择。");
        }
        let answer = self.ask(format!("{prompt}\n> ")).await?;
        let result = user_answer(&answer, &options, allow_freeform != Some(false));
        if result.is_none() && !answer.is_empty() {
            eprintln!("选项无效，未提交回答。");
        }
        result
    }
}

pub(crate) fn user_answer(
    answer: &str,
    options: &[String],
    freeform: bool,
) -> Option<UserInputResponse> {
    if answer.is_empty() {
        return None;
    }
    if let Some(choice) = answer
        .trim()
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .and_then(|n| options.get(n))
        .or_else(|| options.iter().find(|option| *option == answer))
    {
        return Some(UserInputResponse {
            answer: choice.clone(),
            was_freeform: false,
        });
    }
    if !freeform {
        return None;
    }
    Some(UserInputResponse {
        answer: answer.to_owned(),
        was_freeform: true,
    })
}

#[test]
fn terminal_choice_text_and_number_are_not_freeform() {
    let choices = ["approved".to_owned(), "declined".to_owned()];
    for free in [false, true] {
        for text in ["1", "approved"] {
            let response = user_answer(text, &choices, free).expect("合法选项不应被静默丢弃");
            assert_eq!(response.answer, "approved");
            assert!(!response.was_freeform);
        }
    }
    assert!(user_answer("other", &choices, false).is_none());
    assert!(user_answer("other", &choices, true).unwrap().was_freeform);
    assert_eq!(
        user_answer("1", &["2".into(), "1".into()], false)
            .unwrap()
            .answer,
        "2"
    );
}
