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
#[error("{detail}")]
pub(crate) struct StreamInterrupted {
    detail: String,
    pub(crate) only_created: bool,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct UploadInterrupted(pub(crate) String);

#[derive(Debug, thiserror::Error)]
#[error("套餐共享额度受限，请核对用量后使用 /reconnect")]
pub(crate) struct QuotaPaused;

#[derive(Debug, thiserror::Error)]
#[error("本进程的 ChatGPT 请求上限 {0} 已达到")]
pub(crate) struct BudgetExhausted(usize);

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

#[derive(Debug, thiserror::Error)]
#[error("ChatGPT HTTP 429 · rate_limit_exceeded")]
pub(crate) struct OrdinaryRateLimit;

pub(crate) fn explicit_rejection(event: &Value) -> Option<anyhow::Error> {
    let nested = event["type"] == "response.failed";
    let detail = if nested {
        &event["response"]
    } else if event["type"] == "error" {
        event
    } else {
        return None;
    };
    if crate::metrics::failure_code(detail).as_deref() == Some(LIMIT) {
        return Some(upstream_error(
            429,
            crate::metrics::failure(429, &serde_json::json!({"code":LIMIT})),
        ));
    }
    // 只匹配上游明确的失败码，不按错误文案判定限流，也不回传对端参数。
    let failed =
        nested && detail.get("status").is_none_or(|s| s == "failed") && detail["error"].is_object();
    if failed {
        let cause = match detail["error"]["code"].as_str() {
            Some("context_length_exceeded") => Some(codex_api::ApiError::ContextWindowExceeded),
            Some("insufficient_quota") => Some(codex_api::ApiError::QuotaExceeded),
            _ => None,
        };
        if let Some(cause) = cause {
            return Some(upstream_error(
                502,
                crate::plan::translate(cause).to_string(),
            ));
        }
    } else if !nested
        && event["status"] == 429
        && detail["error"]["code"].is_null()
        && detail["error"]["type"] == "usage_limit_reached"
    {
        return Some(upstream_error(
            429,
            "ChatGPT HTTP 429 · usage_limit_reached · 订阅用量受限，请检查套餐额度",
        ));
    }
    if (failed || (!nested && event["status"] == 429))
        && matches!(
            detail["error"]["code"].as_str(),
            Some("rate_limit_exceeded" | "slow_down")
        )
    {
        return Some(OrdinaryRateLimit.into());
    }
    failed.then(|| upstream_error(502, "ChatGPT · response.failed"))
}

pub(crate) fn upstream_status(error: &anyhow::Error) -> Option<u16> {
    if error.is::<OrdinaryRateLimit>() {
        return Some(429);
    }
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
            for t in crate::metrics::summary_parts(&e["item"]) {
                let _ = events.send(Event::Summary(format!("{t}\n\n")));
                self.active = true;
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
    pub(crate) fn confirmed_incomplete(&self) -> bool {
        self.output.confirmed_incomplete
    }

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
                e.context(StreamInterrupted {
                    detail,
                    only_created: self.output.only_created(),
                })
            })?;
        ensure!(
            data.len() <= 32 * 1024 * 1024
                && self.monitor.report.bytes + data.len() as u64 <= 128 * 1024 * 1024,
            "模型响应过大"
        );
        let mut event: Value = serde_json::from_str(&data)
            .map_err(|_| anyhow::anyhow!("ChatGPT 流事件不是有效的 JSON"))?;
        if self.output.complete_envelope(&mut event)? {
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
        if (kind == "response.output_item.done" && self.output.last_tool_has_input())
            || (kind == "response.completed"
                && self.output.terminal_tool_has_input(&event["response"]))
        {
            self.monitor.note_tool_input();
        }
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
#[cfg(test)]
#[tokio::test]
async fn commentary_delta_without_done_does_not_confirm_an_answer() -> Result<()> {
    use crate::support::{Answer, Fake, models};
    use serde_json::json;
    let fake = Arc::new(Fake::default());
    let router = Router::new("test", Some(fake.clone()), 12);
    let p = models()?[0].profile("auto", "auto")?;
    for (phase, id, index, answer) in [
        ("final_answer", Some("M"), 0, true),
        ("", Some("M"), 0, true),
        ("commentary", Some("M"), 0, false),
        ("commentary", None, 0, false),
        ("final_answer", None, 0, true),
        ("commentary", None, 1, true),
    ] {
        for stream in [false, true] {
            let mut item = json!({"id":"M","role":"assistant","type":"message"});
            if !phase.is_empty() {
                item["phase"] = phase.into();
            }
            let mut delta = json!({"type":"response.output_text.delta","output_index":index,"delta":"progress"});
            if let Some(id) = id {
                delta["item_id"] = id.into();
            }
            let mut frames = vec![
                json!({"type":"response.created","response":{"id":"R"}}),
                json!({"type":"response.output_item.added","output_index":0,"item":item}),
            ];
            if index == 1 {
                frames.push(json!({"type":"response.output_item.added","output_index":1,"item":{"id":"N","role":"assistant","type":"message","phase":"final_answer"}}));
            }
            frames.extend([delta,json!({"type":"response.output_text.done","output_index":index,"text":"progress"}),
                if id.is_some(){json!({"type":"response.completed","response":{"id":"R"}})} else {json!({"type":"response.completed","response":{"id":"R","status":"completed","output":[]}})}]);
            fake.next([Answer::Frames(frames)]);
            let mut download = router
                .prepare(
                    &p,
                    "sid",
                    json!({"model":p.selected.model,"input":"hello","stream":true}),
                    &Branch {
                        name: "main".into(),
                        ..Default::default()
                    },
                )?
                .open()
                .await?;
            if stream {
                let tx = crate::events::channel().0;
                while download.read(&tx, true).await?.is_some() {}
            } else {
                assert_eq!(download.read_response().await.is_err(), id.is_some());
            }
            assert_eq!(
                download.monitor.has_answer(),
                answer,
                "{phase} stream={stream} id={id:?} index={index}"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn partial_answer_is_metered_without_completing_the_turn() -> Result<()> {
    use crate::support::{Answer, Fake, models};
    use serde_json::json;
    let fake = Arc::new(Fake::default());
    let router = Router::new("test", Some(fake.clone()), 4);
    let p = models()?[0].profile("auto", "auto")?;
    for (phase, end) in [
        ("partial_answer", false),
        ("final_answer", true),
        ("partial_answer", true),
        ("final_answer", false),
    ] {
        let item = json!({"id":"M","role":"assistant","type":"message","phase":phase,"status":"completed","content":[{"type":"output_text","text":"piece"}]});
        fake.next([Answer::Frames(vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"M","type":"message","phase":phase}}),
            json!({"type":"response.output_text.delta","output_index":0,"delta":"piece"}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"id":phase,"status":"completed","output":[],"end_turn":end,"usage":{"input_tokens":1,"output_tokens":2}}})
        ])]);
        let mut download = router
            .prepare(
                &p,
                "sid",
                json!({"model":p.selected.model,"input":phase,"stream":true}),
                &Branch {
                    name: "main".into(),
                    ..Default::default()
                },
            )?
            .open()
            .await?;
        let response: serde_json::Value = serde_json::from_slice(&download.read_response().await?)?;
        assert_eq!(response["output"][0], item);
        assert_eq!(response["end_turn"], end);
        let report = download.monitor.finish()?;
        assert_eq!(report.tokens.output, Some(2));
        assert!(!report.incomplete);
        assert_eq!(
            download.monitor.has_answer(),
            end && phase == "final_answer"
        );
    }
    assert_eq!(fake.log.lock().len(), 4);
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn completed_output_only_times_confirmed_nonempty_tools() -> Result<()> {
    use crate::support::{Answer, Fake, models};
    use serde_json::json;
    let fake = Arc::new(Fake::default());
    let router = Router::new("test", Some(fake.clone()), 8);
    let p = models()?[0].profile("auto", "auto")?;
    for case in [
        "empty",
        "cancelled",
        "missing-name",
        "missing-call",
        "duplicate",
        "function",
        "custom",
        "delta",
    ] {
        let mut item = json!({"type":"function_call","status":"completed","call_id":"call","name":"view","arguments":"{}"});
        match case {
            "empty" => item["arguments"] = "".into(),
            "cancelled" => item["status"] = "cancelled".into(),
            "missing-name" => item["name"] = Value::Null,
            "missing-call" => item["call_id"] = Value::Null,
            "custom" => {
                item = json!({"type":"custom_tool_call","status":"completed","name":"patch","call_id":"call","input":"data"})
            }
            _ => (),
        }
        let output = if case == "duplicate" {
            json!([item, item])
        } else {
            json!([item])
        };
        let mut frames = vec![];
        if case == "delta" {
            frames.push(json!({"type":"response.function_call_arguments.delta","delta":"{"}));
        }
        frames.push(json!({"type":"response.completed","response":{"id":"r","status":"completed","output":output}}));
        fake.next([Answer::Frames(frames)]);
        let mut download = router
            .prepare(
                &p,
                "sid",
                json!({"model":p.selected.model,"input":case,"stream":true}),
                &Branch {
                    name: "main".into(),
                    ..Default::default()
                },
            )?
            .open()
            .await?;
        if case == "delta" {
            download.read(&crate::events::channel().0, true).await?;
        }
        let first = download.monitor.report.first_tool_ms;
        let reply: Value = serde_json::from_slice(&download.read_response().await?)?;
        assert_eq!(reply["output"], output);
        let time = download.monitor.report.first_tool_ms;
        assert_eq!(
            time.is_some(),
            matches!(case, "function" | "custom" | "delta"),
            "{case}"
        );
        if case == "delta" {
            assert_eq!(first, time);
        }
    }
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn tool_timing_uses_first_confirmed_parameters_when_deltas_are_absent() -> Result<()> {
    use crate::support::{Answer, Fake, models};
    use serde_json::json;
    let fake = Arc::new(Fake::default());
    let router = Router::new("test", Some(fake.clone()), 6);
    let p = models()?[0].profile("auto", "auto")?;
    for case in ["delta", "empty", "cancelled", "conflict", "done", "custom"] {
        let custom = case == "custom";
        let mut tool = json!({"id":"tool","call_id":"call","type":if custom {"custom_tool_call"}else{"function_call"},"name":"view","status":"completed"});
        tool[if custom { "input" } else { "arguments" }] =
            if case == "empty" { "" } else { "{}" }.into();
        if case == "cancelled" {
            tool["status"] = "cancelled".into();
        }
        let mut frames = vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"tool","type":tool["type"],"call_id":if case=="conflict"{"other"}else{"call"},"name":"view"}}),
        ];
        if case == "delta" {
            frames.push(json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"tool","delta":"{}"}));
        }
        frames.extend([json!({"type":"response.output_item.done","output_index":0,"item":tool}),
            json!({"type":"response.completed","response":{"id":"r","usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3}}})]);
        fake.next([Answer::Frames(frames)]);
        let mut download = router
            .prepare(
                &p,
                "sid",
                json!({"model":p.selected.model,"input":case,"stream":true}),
                &Branch {
                    name: "main".into(),
                    ..Default::default()
                },
            )?
            .open()
            .await?;
        let tx = crate::events::channel().0;
        download.read(&tx, true).await?;
        if case == "delta" {
            download.read(&tx, true).await?;
            assert!(download.monitor.report.first_tool_ms.is_some());
        }
        let first = download.monitor.report.first_tool_ms;
        let reply = download.read_response().await;
        if matches!(case, "cancelled" | "conflict") {
            assert!(reply.is_err());
        } else {
            let response: Value = serde_json::from_slice(&reply?)?;
            assert_eq!(response["output"][0], tool);
        }
        let time = download.monitor.report.first_tool_ms;
        if first.is_some() {
            assert_eq!(time, first);
        }
        assert_eq!(
            time.is_some(),
            matches!(case, "delta" | "done" | "custom"),
            "{case}"
        );
    }
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn first_visible_summary_can_arrive_without_a_delta() -> Result<()> {
    use crate::support::{Answer, Fake, models};
    use serde_json::json;
    let fake = Arc::new(Fake::default());
    let router = Router::new("test", Some(fake.clone()), 3);
    let p = models()?[0].profile("128k", "low")?;
    for first in [
        json!({"type":"response.reasoning_summary_text.done","text":"summary"}),
        json!({"type":"response.output_item.done","item":{"type":"reasoning","summary":[{"type":"summary_text","text":"summary"}]}}),
        json!({"type":"response.reasoning_summary_text.delta","delta":"summary"}),
    ] {
        fake.next([Answer::Frames(vec![
            json!({"type":"response.reasoning_summary_text.done","text":""}),
            first,
            json!({"type":"response.reasoning_summary_text.done","text":"again","summary_index":1}),
        ])]);
        let mut download = router
            .prepare(
                &p,
                "sid",
                json!({"model":p.selected.model,"input":"test","stream":true}),
                &Branch {
                    name: "main".into(),
                    ..Default::default()
                },
            )?
            .open()
            .await?;
        let (events, mut rx) = crate::events::channel();
        download.read(&events, true).await?;
        assert_eq!(download.monitor.report.first_summary_ms, None);
        download.read(&events, true).await?;
        assert!(
            std::iter::from_fn(|| rx.try_recv().ok())
                .any(|e| matches!(e, Event::Summary(s) if s.trim() == "summary"))
        );
        let first = download
            .monitor
            .report
            .first_summary_ms
            .context("可见摘要缺少时间")?;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        download.read(&events, true).await?;
        assert_eq!(download.monitor.report.first_summary_ms, Some(first));
    }
    Ok(())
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
        ensure!(!self.paused.load(Ordering::SeqCst), QuotaPaused);
        if let Some(max) = self.limit {
            ensure!(self.counts().0 < max, BudgetExhausted(max));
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
            .map_err(BudgetExhausted)?;
        Ok(())
    }
}
