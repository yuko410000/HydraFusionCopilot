use crate::metrics::Report;
use tokio::sync::mpsc;
#[derive(Debug, Clone)]
pub enum Event {
    Text(String),
    /// Only text specifically designated as a public reasoning summary.
    Summary(String),
    Thinking,
    ThinkingDone,
    ToolInput {
        id: String,
        name: String,
        bytes: usize,
        ms: u64,
    },
    ToolStart {
        id: String,
        name: String,
    },
    ToolEnd {
        id: String,
        ok: bool,
        ms: u64,
    },
    Activity(String),
    Usage {
        session: String,
        main: bool,
        report: Box<Report>,
    },
    /// Numeric SDK snapshot for the current root conversation, never an
    /// aggregate of previously billed model calls.
    Context(copilot_sdk::session_events::SessionUsageInfoData),
    Budget(u64),
}
pub fn generating(name: &str, bytes: usize, ms: u64) -> String {
    format!(
        "正在生成 {} 参数 · {:.1} KiB · {} 秒",
        crate::permission::display(name),
        bytes as f64 / 1024.0,
        ms / 1000
    )
}
pub type Events = mpsc::UnboundedSender<Event>;
pub fn channel() -> (Events, mpsc::UnboundedReceiver<Event>) {
    mpsc::unbounded_channel()
}
