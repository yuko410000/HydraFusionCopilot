//! Shared SIWC admission, streaming measurement and per-process quota guard.
use crate::{
    catalog::Profile,
    events::{Event, Events},
    metrics::{LIMIT, Monitor, Report},
    plan::{Transport, TurnLink},
    wire::{Prefix, cache_key, normalize},
};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use bytes::Bytes;
use futures::Stream;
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

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct StreamInterrupted(String);

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct UpstreamError {
    status: u16,
    message: String,
}

pub(crate) fn upstream_error(status: u16, message: impl Into<String>) -> anyhow::Error {
    UpstreamError {
        status,
        message: message.into(),
    }
    .into()
}

pub(crate) fn upstream_status(error: &anyhow::Error) -> Option<u16> {
    error.downcast_ref::<UpstreamError>().map(|e| e.status)
}

#[async_trait]
pub trait Inference: Send + Sync + 'static {
    async fn open(&self, request: Value) -> Result<StreamBody>;
    async fn open_main(
        &self,
        request: Value,
        _turn: &TurnLink,
        _prefix: &Prefix,
    ) -> Result<Transport> {
        self.open(request).await.map(Transport::Http)
    }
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
    stream: Transport,
    pub(crate) service_tier: Option<String>,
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
    #[cfg(test)]
    pub(crate) async fn open(self) -> Result<Download> {
        self.open_for(None).await
    }
    pub(crate) async fn open_for(self, turn: Option<&TurnLink>) -> Result<Download> {
        let prepare = self.start.elapsed().as_millis() as u64;
        let stream = match turn {
            Some(turn) => self.source.open_main(self.body, turn, &self.prefix).await?,
            None => Transport::Http(self.source.open(self.body).await?),
        };
        let mut monitor = Monitor::new(self.start, prepare, self.note);
        monitor.report.transfer = stream.transfer();
        let second = std::time::Duration::from_secs(1);
        let mut clock = tokio::time::interval_at(tokio::time::Instant::now() + second, second);
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        Ok(Download {
            stream,
            service_tier: None,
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
        let (_, frame) = self.read_frame(events, main).await?;
        Ok(Some(frame))
    }

    // 原生 Runtime 也会发非流式请求。上游仍用同一条流，只交付经校验的最终响应。
    pub(crate) async fn read_response(&mut self) -> Result<Bytes> {
        let (events, _) = crate::events::channel();
        loop {
            let (event, _) = self.read_frame(&events, false).await?;
            if self.monitor.complete() {
                let response = &event["response"];
                ensure!(
                    response["status"] == "completed"
                        && response["output"].is_array()
                        && response["error"].is_null()
                        && response["incomplete_details"].is_null(),
                    "未收到完整的 Responses 结果"
                );
                return Ok(Bytes::from(serde_json::to_vec(response)?));
            }
        }
    }

    async fn read_frame(&mut self, events: &Events, main: bool) -> Result<(Value, Bytes)> {
        let next = {
            // A UI tick must never cancel and restart Codex's pending
            // websocket read. In particular that would reset its idle timer.
            let read = self.stream.next();
            tokio::pin!(read);
            loop {
                tokio::select! {
                    biased;
                    _ = self.clock.tick(), if main => {
                        let elapsed = self.prev.elapsed().as_secs_f64().max(0.001);
                        let rate = (self.monitor.generated_bytes - self.last) as f64 / elapsed;
                        let _ = events.send(Event::Activity(self.monitor.progress(rate)));
                        self.last = self.monitor.generated_bytes;
                        self.prev = Instant::now();
                    }
                    item = &mut read => break item,
                }
            }
        };
        let mut data = next
            .unwrap_or_else(|| Err(anyhow::anyhow!("流提前结束，未收到 response.completed")))
            .map_err(|e| {
                let detail = format!("{e} · {}", self.monitor.interruption());
                e.context(StreamInterrupted(detail))
            })?;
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
        if self.monitor.complete() {
            self.service_tier = event["response"]["service_tier"]
                .as_str()
                .map(str::to_owned);
            self.stream.complete(&event["response"]);
        }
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
        Ok((event, Bytes::from(out)))
    }
}
pub struct Router {
    account: String,
    source: Option<Arc<dyn Inference>>,
    limit: Option<usize>,
    spent: AtomicUsize,
    paused: AtomicBool,
}
impl Router {
    pub fn new(
        account: &str,
        source: Option<Arc<dyn Inference>>,
        limit: impl Into<Option<usize>>,
    ) -> Self {
        Self {
            account: account.into(),
            source,
            limit: limit.into(),
            spent: AtomicUsize::new(0),
            paused: AtomicBool::new(false),
        }
    }
    pub fn counts(&self) -> (usize, Option<usize>) {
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
        if let Some(max) = self.limit {
            ensure!(
                self.counts().0 < max,
                "本进程的 ChatGPT 请求上限 {max} 已达到"
            );
        }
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
                self.limit
                    .is_none_or(|max| used < max)
                    .then(|| used.saturating_add(1))
            })
            .map_err(|_| anyhow::anyhow!("本进程 ChatGPT 推理上限已达到"))?;
        Ok(())
    }
}
