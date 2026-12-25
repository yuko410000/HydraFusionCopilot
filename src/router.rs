//! Shared SIWC admission, streaming measurement and per-process quota guard.
use crate::{
    catalog::Profile,
    events::{Event, Events},
    metrics::{LIMIT, Monitor, Report},
    wire::{Prefix, cache_key, normalize},
};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use serde_json::Value;
use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Instant,
};

pub type StreamBody = Pin<Box<dyn Stream<Item = Result<String>> + Send>>;
#[async_trait]
pub trait Inference: Send + Sync + 'static {
    async fn open(&self, request: Value) -> Result<StreamBody>;
}

#[derive(Default, Debug, Clone)]
pub struct Turn {
    pub reports: Vec<Report>,
    pub submitted: usize,
    pub tool_ms: u64,
    pub answer: String,
}
#[derive(Default, Clone)]
pub struct Branch {
    pub prefix: Option<Prefix>,
    pub name: String,
}
pub(crate) struct Prepared {
    source: Arc<dyn Inference>,
    body: Value,
    start: Instant,
    note: String,
    pub prefix: Prefix,
}
pub(crate) struct Download {
    stream: StreamBody,
    pub monitor: Monitor,
    pub prefix: Prefix,
    prev: Instant,
    clock: tokio::time::Interval,
    last: u64,
    summary: PublicSummary,
    output: crate::wire::CompletedOutput,
}
/// Observe just the public summary events, without reading reasoning text,
/// provider-private blocks or encrypted history. The unmodified frames still
/// go to Copilot. Streaming and done-only providers must render just once.
#[derive(Default)]
struct PublicSummary {
    active: bool,
    part: Option<u64>,
}
impl PublicSummary {
    fn observe(&mut self, e: &Value, events: &Events) {
        let kind = e["type"].as_str().unwrap_or_default();
        let reasoning = e["item"]["type"] == "reasoning";
        let delta = kind == "response.reasoning_summary_text.delta";
        let done = kind == "response.reasoning_summary_text.done";
        if !self.active && (kind == "response.output_item.added" && reasoning || delta || done) {
            self.active = true;
            let _ = events.send(Event::Thinking);
        }
        if delta || done {
            let index = e["summary_index"].as_u64().unwrap_or(0);
            if (delta || self.part != Some(index))
                && let Some(text) = e[if delta { "delta" } else { "text" }]
                    .as_str()
                    .filter(|t| !t.is_empty())
            {
                if self.part.is_some_and(|p| p != index) {
                    let _ = events.send(Event::Summary("\n\n".into()));
                }
                let _ = events.send(Event::Summary(text.into()));
                self.part = Some(index);
            }
        }
        if kind == "response.output_item.done" && reasoning && self.part.is_none() {
            for part in e["item"]["summary"].as_array().into_iter().flatten() {
                if part["type"] == "summary_text"
                    && let Some(t) = part["text"].as_str().filter(|t| !t.is_empty())
                {
                    let _ = events.send(Event::Summary(format!("{t}\n\n")));
                    self.active = true;
                }
            }
        }
        if self.active
            && (kind == "response.output_item.done" && reasoning || kind == "response.completed")
        {
            *self = Self::default();
            let _ = events.send(Event::ThinkingDone);
        }
    }
}
impl Prepared {
    pub(crate) async fn open(self) -> Result<Download> {
        let prepare = self.start.elapsed().as_millis() as u64;
        let stream = self.source.open(self.body).await?;
        let monitor = Monitor::new(self.start, prepare, self.note);
        let second = std::time::Duration::from_secs(1);
        let mut clock = tokio::time::interval_at(tokio::time::Instant::now() + second, second);
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        Ok(Download {
            stream,
            monitor,
            prefix: self.prefix,
            prev: Instant::now(),
            clock,
            last: 0,
            summary: PublicSummary::default(),
            output: Default::default(),
        })
    }
}
impl Download {
    pub(crate) async fn read(&mut self, events: &Events, main: bool) -> Result<Option<Bytes>> {
        if self.monitor.complete() {
            return Ok(None);
        }
        let next = loop {
            tokio::select! {
                biased;
                _=self.clock.tick(),if main=>{
                    let rate=(self.monitor.generated_bytes-self.last) as f64 / self.prev.elapsed().as_secs_f64().max(0.001);
                    let _=events.send(Event::Activity(self.monitor.progress(rate)));
                    self.last=self.monitor.generated_bytes;
                    self.prev=Instant::now();
                }
                item=self.stream.next()=>break item
            }
        };
        let Some(data) = next else {
            self.monitor.finish()?;
            return Ok(None);
        };
        let mut data = data?;
        ensure!(
            data.len() <= 32 * 1024 * 1024
                && self.monitor.report.bytes + data.len() as u64 <= 128 * 1024 * 1024,
            "模型响应过大"
        );
        let mut event: Value = serde_json::from_str(&data)
            .map_err(|_| anyhow::anyhow!("ChatGPT 流事件不是有效的 JSON"))?;
        if self.output.complete_envelope(&mut event) {
            data = serde_json::to_string(&event)?;
            ensure!(
                data.len() <= 32 * 1024 * 1024
                    && self.monitor.report.bytes + data.len() as u64 <= 128 * 1024 * 1024,
                "模型响应过大"
            );
        }
        let kind = event["type"]
            .as_str()
            .filter(|k| {
                !k.is_empty()
                    && k.len() <= 128
                    && k.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
            .context("上游事件类型无效")?;
        self.monitor.observe(&event)?;
        if main {
            self.summary.observe(&event, events);
        }
        // Pass through the original payload on the normal path. Only a
        // compact terminal envelope needs to be re-encoded for the SDK.
        let mut out = String::with_capacity(data.len() + kind.len() + 18);
        out.push_str("event: ");
        out.push_str(kind);
        out.push('\n');
        for line in data.lines() {
            out.push_str("data: ");
            out.push_str(line);
            out.push('\n');
        }
        out.push('\n');
        self.monitor.report.bytes += out.len() as u64;
        let bytes = Bytes::from(out);
        Ok(Some(bytes))
    }
}
pub struct Router {
    account: String,
    source: Option<Arc<dyn Inference>>,
    limit: usize,
    spent: AtomicUsize,
    paused: AtomicBool,
}
impl Router {
    pub fn new(account: &str, source: Option<Arc<dyn Inference>>, limit: usize) -> Self {
        Self {
            account: account.into(),
            source,
            limit,
            spent: AtomicUsize::new(0),
            paused: AtomicBool::new(false),
        }
    }
    pub fn counts(&self) -> (usize, usize) {
        (self.spent.load(Ordering::SeqCst), self.limit)
    }
    pub fn reconnect(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }
    pub fn available(&self) -> Result<()> {
        ensure!(self.source.is_some(), "请先登录 ChatGPT");
        ensure!(
            !self.paused.load(Ordering::SeqCst),
            "套餐共享额度受限，请核对用量后使用 /reconnect"
        );
        ensure!(
            self.counts().0 < self.limit,
            "本进程的 ChatGPT 请求上限 {} 已达到",
            self.limit
        );
        Ok(())
    }
    pub(crate) fn note_failure(&self, message: &str) {
        if message.contains(LIMIT) {
            self.paused.store(true, Ordering::SeqCst);
        }
    }
    pub(crate) fn prepare(
        &self,
        p: &Profile,
        sid: &str,
        raw: Value,
        branch: &Branch,
    ) -> Result<Prepared> {
        self.available()?;
        ensure!(!sid.is_empty() && !branch.name.is_empty(), "缺少会话标识");
        let start = Instant::now();
        let body = normalize(raw, p, &cache_key(&self.account, sid, &branch.name))?;
        let prefix = Prefix::new(&body);
        let note = prefix.explain(branch.prefix.as_ref());
        let source = self.source.as_ref().context("ChatGPT 未登录")?;
        Ok(Prepared {
            body,
            start,
            note,
            prefix,
            source: source.clone(),
        })
    }
    pub(crate) fn reserve(&self) -> Result<()> {
        self.available()?;
        self.spent
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |used| {
                (used < self.limit).then(|| used + 1)
            })
            .map_err(|_| anyhow::anyhow!("本进程 ChatGPT 推理上限已达到"))?;
        Ok(())
    }
}
